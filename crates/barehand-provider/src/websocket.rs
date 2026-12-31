//! Serial, default-stream Responses over WebSockets. A turn owns the socket; the
//! transcript (including local tool results) always stays authoritative.
use super::*;
use barehand_http::{Upgrade, WebSocket};
use std::{sync::Arc, time::Duration};

const ROTATE: Duration = Duration::from_secs(55 * 60);
const LIFETIME: Duration = Duration::from_secs(60 * 60);

pub(super) fn eligible(request: &CompletionRequest, body: &Value) -> bool {
    body["stream"] == true
        && body["input"].is_array()
        && ![
            "type",
            "stream_id",
            "previous_response_id",
            "conversation",
            "background",
            "generate",
            "stream_options",
        ]
        .iter()
        .any(|key| body.get(*key).is_some())
        && !request.extra_body.iter().any(|(key, _)| key == "input")
        && !request.extra_headers.iter().any(|(name, _)| {
            let name = name.to_ascii_lowercase();
            name.starts_with("sec-websocket-")
                || matches!(
                    name.as_str(),
                    "connection"
                        | "upgrade"
                        | "host"
                        | "accept"
                        | "content-type"
                        | "content-length"
                        | "transfer-encoding"
                )
        })
}

// Shared, not copied, when the prepared call becomes the acknowledged parent.
pub(super) struct Params {
    options: Value,
    input: Vec<Value>,
    // Ordinary Responses shortens ids; the server and Persistent use original ids.
    calls: Vec<String>,
}

impl Params {
    pub(super) fn new(mut options: Value, items: &[Value]) -> Self {
        let Value::Array(input) = options.as_object_mut().unwrap().remove("input").unwrap() else {
            unreachable!()
        };
        let calls = items
            .iter()
            .filter(|v| v["type"] == "function_call")
            .filter_map(|v| v["call_id"].as_str().map(str::to_owned))
            .collect();
        Self { options, input, calls }
    }

    fn persistent(&self) -> bool {
        self.options["reasoning"]["experimental"]["persistent"].is_object()
    }

    pub(super) fn post(&self) -> Value {
        let mut body = self.options.clone();
        body["input"] = Value::Array(self.input.clone());
        body
    }

    fn create(&self, parent: Option<&Parent>) -> (String, bool) {
        let mut body = self.options.clone();
        body.as_object_mut().unwrap().remove("stream");
        body["type"] = json!("response.create");
        let delta = parent.and_then(|p| p.delta(self).map(|items| (&p.id, items)));
        let incremental = delta.is_some();
        if let Some((id, input)) = delta {
            body["previous_response_id"] = json!(id);
            body["input"] = Value::Array(input);
        } else {
            body["input"] = Value::Array(self.input.clone());
        }
        (body.to_string(), incremental)
    }
}

struct Parent {
    id: String,
    sent: Arc<Params>,
    // Ordered effective projection of the terminal response, not display text
    // or a count of transcript entries. Opaque reasoning stays on the server.
    output: Vec<Value>,
    calls: Vec<String>,
}

impl Parent {
    fn confirmed(sent: &Arc<Params>, response: &Value) -> Option<Self> {
        let id = response["id"].as_str().filter(|id| !id.is_empty())?.to_owned();
        let native = sent.persistent();
        let mut output = Vec::new();
        let mut calls = Vec::new();
        for item in response["output"].as_array()? {
            match item["type"].as_str()? {
                "reasoning" if !native => (),
                "message" if item["role"] == "assistant" => {
                    let [part] = item["content"].as_array()?.as_slice() else {
                        return None;
                    };
                    if part["type"] != "output_text" {
                        return None;
                    }
                    let mut message = transcript::assistant_message(part["text"].as_str()?);
                    if native && matches!(item["phase"].as_str(), Some("commentary" | "final_answer")) {
                        message["phase"] = item["phase"].clone();
                    }
                    output.push(message);
                }
                "function_call" => {
                    let raw = item["call_id"].as_str().filter(|s| !s.is_empty())?.to_owned();
                    if sent.calls.contains(&raw) || calls.contains(&raw) {
                        return None;
                    }
                    let short;
                    let id = if native {
                        raw.as_str()
                    } else {
                        short = format!("c{}", sent.calls.len() + calls.len() + 1);
                        &short
                    };
                    let mut call = transcript::function_call(id, item["name"].as_str()?, item["arguments"].as_str()?);
                    calls.push(raw);
                    if item["namespace"].is_string() {
                        call["namespace"] = item["namespace"].clone();
                    }
                    output.push(call);
                }
                _ if native => output.push(persistent::server_record(item)?),
                _ => return None,
            }
        }
        (!output.is_empty()).then(|| Self {
            id,
            sent: sent.clone(),
            output,
            calls,
        })
    }

    fn delta(&self, next: &Params) -> Option<Vec<Value>> {
        if next.options != self.sent.options || next.calls.strip_prefix(&self.sent.calls[..])? != self.calls {
            return None;
        }
        // An explicit renewal is a one-shot command. Its acknowledged deadline, not the
        // configuration_update itself, remains in the replayable parent prefix.
        let prefix = match &self.sent.input[..] {
            [prefix @ .., last] if last["type"] == "configuration_update" => prefix,
            items => items,
        };
        let tail = next.input.strip_prefix(prefix)?.strip_prefix(&self.output[..])?;
        if tail.is_empty() {
            return None;
        }
        if next.persistent() {
            if !persistent::complete_tools(&self.output, tail)
                || !tail.iter().all(|item| match item["type"].as_str() {
                    Some("function_call_output" | "configuration_update") => true,
                    Some("message") => item["role"] != "assistant",
                    _ => false,
                })
            {
                return None;
            }
            return Some(tail.to_vec());
        }
        let mut input = tail.to_vec();
        let mut pending: Vec<_> = self.calls.iter().map(Some).collect();
        for item in &mut input {
            match item["type"].as_str()? {
                "function_call_output" => {
                    let index = item["call_id"].as_str()?.strip_prefix('c')?.parse::<usize>().ok()?;
                    let local = index.checked_sub(self.sent.calls.len() + 1)?;
                    item["call_id"] = json!(pending.get_mut(local)?.take()?);
                }
                "message" if item["role"] != "assistant" => (),
                _ => return None,
            }
        }
        pending.iter().all(Option::is_none).then_some(input)
    }
}

/// Ephemeral and exclusive to one agent turn. Never serialized, shared across
/// routes or put back into the HTTP pool. Dropping a turn closes its socket.
#[derive(Default)]
pub struct ResponsesTurn {
    connected: Option<Connection>,
    unsupported: bool,
}

struct Connection {
    handshake: HttpRequest,
    socket: Box<dyn WebSocket>,
    opened: Instant,
    parent: Option<Parent>,
}

impl ResponsesTurn {
    pub(super) fn try_complete(
        &mut self,
        transport: &dyn Transport,
        http: &HttpRequest,
        params: &Arc<Params>,
        cancel: &CancelToken,
        sink: &mut OutputTrackingSink<'_>,
    ) -> Option<Result<Completion, ProviderError>> {
        if self.unsupported {
            return None;
        }
        let mut handshake = HttpRequest::get(&http.url);
        handshake.timeouts = http.timeouts;
        handshake.timeouts.idle_ms = http.timeouts.idle_ms.min(http.timeouts.connect_ms.max(1000));
        handshake.headers = http
            .headers
            .iter()
            .filter(|(name, _)| !name.eq_ignore_ascii_case("Content-Type") && !name.eq_ignore_ascii_case("Accept"))
            .cloned()
            .collect();
        let mut existing = self.connected.take().filter(|c| {
            c.opened.elapsed() < ROTATE && c.handshake.url == handshake.url && c.handshake.headers == handshake.headers
        });
        for attempt in 0..2 {
            let mut connection = if let Some(c) = existing.take() {
                c
            } else {
                let opened = Instant::now();
                match transport.upgrade(&handshake, cancel) {
                    Ok(Upgrade::Connected(socket, _)) => Connection {
                        handshake: handshake.clone(),
                        socket,
                        opened,
                        parent: None,
                    },
                    Ok(Upgrade::Unsupported | Upgrade::Rejected(404 | 405 | 426 | 501, ..)) => {
                        self.unsupported = true;
                        return None;
                    }
                    Ok(Upgrade::Rejected(status, headers, body)) => {
                        return Some(Err(error::from_http_status(
                            status,
                            error::retry_after(&headers),
                            &body,
                        )));
                    }
                    Err(error) => return Some(Err(ProviderError::from_http(error))),
                }
            };
            let (frame, delta) = params.create(connection.parent.as_ref());
            connection.parent = None;
            let result = connection.exchange(frame, params, http.timeouts.idle(), cancel, sink);
            match result {
                Ok(completion) => {
                    if !cancel.is_cancelled() {
                        self.connected = Some(connection);
                    }
                    return Some(Ok(completion));
                }
                Err((_, Some(code)))
                    if attempt == 0
                        && !cancel.is_cancelled()
                        && !sink.emitted
                        && (code == "websocket_connection_limit_reached"
                            || (delta && code == "previous_response_not_found")) =>
                {
                    // Explicit rejection before any event: rebuild locally at most once,
                    // never execute a prior tool again. Rotate only on connection expiry.
                    if code == "previous_response_not_found" {
                        existing = Some(connection);
                    }
                }
                Err((error, _)) => {
                    return Some(Err(error));
                }
            }
        }
        unreachable!()
    }
}

impl Connection {
    fn exchange(
        &mut self,
        frame: String,
        params: &Arc<Params>,
        idle: Duration,
        cancel: &CancelToken,
        sink: &mut OutputTrackingSink<'_>,
    ) -> Result<Completion, (ProviderError, Option<String>)> {
        let mut rejection = None;
        let result = (|| {
            self.socket.send_text(frame, cancel).map_err(ProviderError::from_http)?;
            let mut state = responses::ResponsesState::for_request(sink.persistent);
            let mut first = true;
            let mut response_id = None;
            sink.progress = Some(Instant::now());
            let mut deadline = Instant::now() + idle;
            loop {
                if cancel.is_cancelled() {
                    return Err(ProviderError::from_http(HttpError::cancelled()));
                }
                let data = self
                    .socket
                    .receive_text(deadline.min(self.opened + LIFETIME), cancel)
                    .map_err(|error| sink.transport_error(error))?;
                sink.decode.arrival = Some(Instant::now());
                let value = decode_event(ApiStyle::Responses, &data)?;
                if !value.is_object() {
                    continue;
                }
                let kind = value["type"].as_str().unwrap_or("");
                if value["stream_id"].as_str().is_some_and(|s| !s.is_empty()) {
                    return Err(malformed("unexpected named Responses stream"));
                }
                if first && kind == "error" {
                    rejection = value["error"]["code"]
                        .as_str()
                        .or_else(|| value["code"].as_str())
                        .map(str::to_owned);
                }
                check_event_error(ApiStyle::Responses, None, &value)?;
                if kind.is_empty() {
                    return Err(malformed("missing Responses event type"));
                }
                if let Some(id) = value["response"]["id"]
                    .as_str()
                    .or_else(|| value["response_id"].as_str())
                {
                    if response_id.as_deref().is_some_and(|expected| id != expected) {
                        return Err(malformed("mismatched response id"));
                    }
                    response_id.get_or_insert_with(|| id.to_owned());
                }
                if kind == "response.completed" && !matches!(value["response"]["status"].as_str(), Some("incomplete")) {
                    self.parent = Parent::confirmed(params, &value["response"]);
                }
                if matches!(kind, "response.completed" | "response.incomplete" | "response.done")
                    && !value["response"].is_object()
                {
                    return Err(malformed("missing terminal response object"));
                }
                first = false;
                state.handle_value(value, None, sink)?;
                if state.is_done() {
                    return state.finish();
                }
                if let Some(progress) = sink.progress {
                    deadline = progress + idle;
                }
            }
        })();
        result.map_err(|e| (e, rejection))
    }
}

fn malformed(message: &str) -> ProviderError {
    ProviderError::new(ProviderErrorKind::MalformedResponse, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_http::{HttpErrorKind, ResponseSink};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Log {
        frames: Vec<Value>,
        connections: usize,
        posts: Vec<Value>,
        replies: std::collections::VecDeque<Value>,
        send_error: Option<HttpErrorKind>,
    }
    #[derive(Clone, Default)]
    struct Peer(Arc<Mutex<Log>>, Option<u16>);
    impl Peer {
        fn reply(&self, v: Value) {
            self.0.lock().unwrap().replies.push_back(v);
        }
    }
    impl Transport for Peer {
        fn upgrade(&self, req: &HttpRequest, _: &CancelToken) -> Result<Upgrade, HttpError> {
            assert_eq!(req.method, "GET");
            assert!(!req.follow_redirects && req.body.is_none());
            assert_eq!(req.url, "https://provider.test/v1/responses");
            assert_eq!(req.headers, [("Authorization".into(), "Bearer test-key".into())]);
            self.0.lock().unwrap().connections += 1;
            Ok(if let Some(s) = self.1 {
                Upgrade::Rejected(s, vec![], vec![])
            } else {
                Upgrade::Connected(Box::new(self.clone()), vec![])
            })
        }
        fn send(&self, req: &HttpRequest, _: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
            self.0
                .lock()
                .unwrap()
                .posts
                .push(serde_json::from_slice(req.body.as_ref().unwrap()).unwrap());
            sink.on_head(200, &[("Content-Type".into(), "application/json".into())])?;
            sink.on_data(br#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}]}"#)?;
            sink.on_end()
        }
    }
    impl WebSocket for Peer {
        fn send_text(&mut self, text: String, _: &CancelToken) -> Result<(), HttpError> {
            let mut log = self.0.lock().unwrap();
            if let Some(kind) = log.send_error.take() {
                return Err(HttpError::new(kind, "send failed"));
            }
            log.frames.push(serde_json::from_str(&text).unwrap());
            Ok(())
        }
        fn receive_text(&mut self, _: Instant, _: &CancelToken) -> Result<String, HttpError> {
            self.0
                .lock()
                .unwrap()
                .replies
                .pop_front()
                .map(|v| v.to_string())
                .ok_or_else(|| HttpError::new(HttpErrorKind::Network, "lost"))
        }
    }
    struct Quiet;
    impl StreamSink for Quiet {
        fn on_text(&mut self, _: &str) {}
    }
    fn request() -> CompletionRequest {
        let mut req = CompletionRequest::new(
            ApiStyle::Responses,
            "https://provider.test/v1",
            "m",
            vec![transcript::developer_note("context")],
        );
        req.api_key = Some("test-key".into());
        req
    }
    fn run(req: &CompletionRequest, peer: &Peer, turn: &mut ResponsesTurn) -> Result<Completion, ProviderError> {
        let c = CancelToken::new();
        PreparedCompletion::for_turn(req, &c, true)?.complete_in_turn(peer, &c, &mut Quiet, Some(turn))
    }
    fn done(output: Value) -> Value {
        json!({"type":"response.completed","response":{"id":"resp_a","status":"completed","output":output}})
    }
    fn prime(req: &mut CompletionRequest, peer: &Peer, turn: &mut ResponsesTurn) {
        let call = transcript::function_call("call_real", "shell", "{}");
        peer.reply(done(json!([call])));
        assert_eq!(run(req, peer, turn).unwrap().tool_calls.len(), 1);
        req.items
            .extend([call, transcript::function_call_output("call_real", "result")]);
    }
    #[test]
    fn non_object_keepalives_do_not_advance_websocket_state() {
        let peer = Peer::default();
        peer.reply(Value::Null);
        peer.reply(json!([]));
        peer.reply(done(json!([transcript::assistant_message("ok")])));
        let answer = run(&request(), &peer, &mut ResponsesTurn::default()).unwrap();
        assert_eq!(answer.text, "ok");
        assert_eq!(peer.0.lock().unwrap().frames.len(), 1);
    }

    #[test]
    fn native_continuation_uses_real_ids_and_drops_acknowledged_update_on_reconnect() {
        let (mut req, peer, mut turn) = (request(), Peer::default(), ResponsesTurn::default());
        req.effort = Some("persistent".into());
        let old = json!({"id":"t0","type":"reasoning_deadline","deadline":"2023-01-01T00:00:00Z","reason":"activated"});
        let updated =
            json!({"id":"t1","type":"reasoning_deadline","deadline":"2099-01-01T00:00:00Z","reason":"updated"});
        let mut note = transcript::assistant_message("working");
        note["phase"] = json!("commentary");
        let tool = |id| transcript::function_call(id, "sleep", r#"{"duration_ms":1}"#);
        let result = |id| transcript::function_call_output(id, "awake");
        peer.reply(done(
            json!([old,tool("call_a"),note,{"type":"clock_call","id":"c","call_id":"time"},
            {"type":"clock_call_output","id":"o","call_id":"time","output":"12:00"},tool("call_b")]),
        ));
        let answer = run(&req, &peer, &mut turn).unwrap();
        req.items.extend(answer.replay);
        req.items.extend([result("call_a"), result("call_b")]);
        peer.reply(done(json!([updated, tool("call_c")])));
        let answer = run(&req, &peer, &mut turn).unwrap();
        req.items.extend(answer.replay);
        req.items.push(result("call_c"));
        peer.reply(json!({"type":"error","error":{"code":"previous_response_not_found","message":"gone"}}));
        peer.reply(done(json!([transcript::assistant_message("OK")])));
        run(&req, &peer, &mut turn).unwrap();
        let log = peer.0.lock().unwrap();
        assert_eq!(log.frames.len(), 4);
        let renewed = &log.frames[1];
        assert_eq!(renewed["previous_response_id"], "resp_a");
        assert_eq!(renewed["input"][0], result("call_a"));
        assert_eq!(renewed["input"][1], result("call_b"));
        assert_eq!(renewed["input"][2]["type"], "configuration_update");
        assert_eq!(log.frames[2]["input"], json!([result("call_c")]));
        let full = log.frames[3]["input"].as_array().unwrap();
        assert!(full.contains(&updated));
        assert!(full.contains(&note));
        assert!(full.contains(&result("call_a")));
        assert!(!full.iter().any(|item| item["type"] == "configuration_update"));
    }

    #[test]
    fn continued_calls_restore_real_ids_and_rebuild_once_on_expired_parent() {
        let (mut req, peer, mut turn) = (request(), Peer::default(), ResponsesTurn::default());
        prime(&mut req, &peer, &mut turn);
        peer.reply(json!({"type":"error","error":{"code":"previous_response_not_found","message":"gone"}}));
        peer.reply(json!({"type":"response.output_text.delta","delta":"好"}));
        peer.reply(done(json!([])));
        assert_eq!(run(&req, &peer, &mut turn).unwrap().text, "好");
        let log = peer.0.lock().unwrap();
        assert_eq!((log.connections, log.frames.len(), log.posts.len()), (1, 3, 0));
        assert_eq!(log.frames[0]["type"], "response.create");
        assert!(log.frames[0].get("stream").is_none());
        assert_eq!(log.frames[1]["previous_response_id"], "resp_a");
        assert_eq!(
            log.frames[1]["input"],
            json!([transcript::function_call_output("call_real", "result")])
        );
        assert!(log.frames[2].get("previous_response_id").is_none());
        assert_eq!(log.frames[2]["input"][2]["call_id"], "c1");
    }
    #[test]
    fn stale_prefix_model_or_tool_identity_forces_full_input() {
        for n in 0..3 {
            let (mut req, peer, mut turn) = (request(), Peer::default(), ResponsesTurn::default());
            prime(&mut req, &peer, &mut turn);
            match n {
                0 => req.items[0] = transcript::developer_note("edited"),
                1 => req.model = "other".into(),
                _ => {
                    req.items[1]["call_id"] = json!("new");
                    req.items[2]["call_id"] = json!("new");
                }
            }
            peer.reply(done(json!([])));
            run(&req, &peer, &mut turn).unwrap();
            assert!(peer.0.lock().unwrap().frames[1].get("previous_response_id").is_none());
        }
    }
    #[test]
    fn explicit_responses_errors_follow_http_policy_until_output() {
        let req = request();
        for (status, code, retry) in [
            (429, "rate_limit_exceeded", true),
            (503, "server_error", true),
            (503, "context_length_exceeded", false),
            (429, "insufficient_quota", false),
            (401, "invalid_api_key", false),
        ] {
            let body = json!({"error":{"code":code,"message":"diagnostic"}});
            let http = error::from_http_status(status, Some(Duration::from_secs(9)), body.to_string().as_bytes());
            assert_eq!(http.is_retryable(), retry, "{code}");
            for value in [
                json!({"type":"error", "status":status,"headers":{"Retry-After":"9"},"error":body["error"]}),
                json!({"type":"response.failed", "status_code":status,"headers":{"retry-after":"9"},"response":body}),
            ] {
                let peer = Peer::default();
                peer.reply(value);
                let failure = run(&req, &peer, &mut ResponsesTurn::default()).unwrap_err();
                assert_eq!(failure.kind, http.kind);
                assert_eq!(failure.status, http.status);
                assert_eq!(failure.message, http.message);
                assert_eq!(failure.retry_after, http.retry_after);
                assert_eq!(failure.is_retryable(), retry);
            }
        }
    }

    #[test]
    fn failed_sends_obey_the_http_connection_policy_and_drop_the_socket() {
        for kind in [
            HttpErrorKind::Network,
            HttpErrorKind::Timeout,
            HttpErrorKind::Cancelled,
            HttpErrorKind::Protocol,
        ] {
            let (peer, mut turn) = (Peer::default(), ResponsesTurn::default());
            peer.0.lock().unwrap().send_error = Some(kind.clone());
            let expected = ProviderError::from_http(HttpError::new(kind, "send failed"));
            let actual = run(&request(), &peer, &mut turn).unwrap_err();
            assert_eq!(actual.to_string(), expected.to_string());
            assert_eq!(actual.retryable, expected.retryable);
            assert_eq!(actual.connection_failure, expected.connection_failure);
            assert!(turn.connected.is_none());
        }
    }

    #[test]
    fn dropped_stream_retries_with_full_context_on_a_fresh_socket() {
        let (mut req, peer, mut turn) = (request(), Peer::default(), ResponsesTurn::default());
        prime(&mut req, &peer, &mut turn);
        peer.reply(json!({"type":"response.created", "response":{"id":"r2"}}));
        let error = run(&req, &peer, &mut turn).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Disconnected);
        assert!(error.retryable && !error.connection_failure);
        peer.reply(done(json!([])));
        run(&req, &peer, &mut turn).unwrap();
        let log = peer.0.lock().unwrap();
        assert_eq!((log.connections, log.frames.len(), log.posts.len()), (2, 3, 0));
        assert_eq!(log.frames[1]["previous_response_id"], "resp_a");
        assert!(log.frames[2].get("previous_response_id").is_none());
        assert_eq!(log.frames[2]["input"][2]["call_id"], "c1");
    }

    #[test]
    fn no_replay_after_partial_output_or_credit_error() {
        for event in [
            json!({"type":"response.output_text.delta","delta":"a"}),
            json!({"type":"response.reasoning_summary_text.delta","delta":"a"}),
            json!({"type":"error","error":{"code":"credit_balance_exhausted"}}),
        ] {
            let peer = Peer::default();
            peer.reply(event);
            let err = run(&request(), &peer, &mut ResponsesTurn::default()).unwrap_err();
            assert!(!err.retryable && !err.connection_failure);
            let log = peer.0.lock().unwrap();
            assert_eq!((log.frames.len(), log.posts.len()), (1, 0));
        }
    }
    #[test]
    fn explicit_upgrade_rejection_or_ineligible_body_uses_intact_http_never_on_auth_error() {
        let mut req = request();
        let mut peer = Peer::default();
        let mut turn = ResponsesTurn::default();
        peer.1 = Some(401);
        assert!(run(&req, &peer, &mut turn).is_err());
        peer.1 = Some(426);
        run(&req, &peer, &mut turn).unwrap();
        run(&req, &peer, &mut turn).unwrap();
        req.extra_body.push(("stream".into(), json!(false)));
        run(&req, &peer, &mut ResponsesTurn::default()).unwrap();
        let log = peer.0.lock().unwrap();
        assert_eq!((log.connections, log.posts.len()), (2, 3));
        assert_eq!(log.posts[0]["stream"], true);
        assert_eq!(log.posts[2]["stream"], false);
        assert!(log.posts[0].get("type").is_none());
    }
}
