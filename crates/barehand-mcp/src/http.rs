//! A streamable-HTTP MCP server: one POST per JSON-RPC message, answered as JSON or SSE.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use barehand_core::CancelToken;
use barehand_core::config::McpServerConfig;
use barehand_http::{
    HttpError, HttpErrorKind, HttpRequest, HttpTimeouts, ResponseSink, SseDecoder, Transport as HttpTransport,
    WinHttpTransport,
};
use serde_json::Value;

use crate::auth;
use crate::client::Transport;
use crate::{McpError, oauth, spec::expand};

const MAX_BODY: usize = 32 * 1024 * 1024;
const MAX_INBOX: usize = 64;

/// An HTTP MCP connection.
pub(crate) struct Http {
    name: String,
    spec: McpServerConfig,
    url: String,
    headers: Vec<(String, String)>,
    /// The OAuth sign-in is used when the server has a name and no `Authorization` header of its
    /// own: a header the person set in config.json always wins.
    oauth: bool,
    session: Option<String>,
    version: Option<String>,
    timeout: Duration,
    active: Option<Pending>,
}

impl Http {
    pub(crate) fn new(name: &str, spec: &McpServerConfig, timeout: Duration) -> Self {
        let url = spec.url.as_deref().unwrap_or_default().trim().to_owned();
        let headers: Vec<(String, String)> = spec
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), expand(value)))
            .collect();
        let oauth = !name.is_empty()
            && !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
        Self {
            name: name.to_owned(),
            spec: spec.clone(),
            url,
            headers,
            oauth,
            session: None,
            version: None,
            timeout,
            active: None,
        }
    }

    /// The headers for one POST: the configured ones, the OAuth token when there is one, the
    /// session and protocol version. `token` overrides the saved sign-in (a retry's new token).
    fn post_headers(&self, token: Option<&str>) -> Vec<(String, String)> {
        let mut headers: Vec<(String, String)> = vec![
            ("Content-Type".into(), "application/json".into()),
            ("Accept".into(), "application/json, text/event-stream".into()),
        ];
        headers.extend(self.headers.iter().cloned());
        if let Some(token) = token {
            headers.push(("Authorization".into(), format!("Bearer {token}")));
        }
        if let Some(session) = &self.session {
            headers.push(("Mcp-Session-Id".into(), session.clone()));
        }
        if let Some(version) = &self.version {
            headers.push(("MCP-Protocol-Version".into(), version.clone()));
        }
        headers
    }

    /// The bearer token to send this message with, if a sign-in is in use and one is saved.
    fn current_token(&self) -> Option<String> {
        if !self.oauth {
            return None;
        }
        // A sign-in store that cannot be read is treated as "no sign-in": the server's answer
        // decides whether a 401 needs handling.
        oauth::access_token(&self.name, &self.url, &self.spec).ok().flatten()
    }
}

impl Transport for Http {
    fn set_send_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    fn send(&mut self, message: &Value) -> Result<(), McpError> {
        let wanted = if message.get("method").is_some() {
            message.get("id").cloned()
        } else {
            None
        };
        if wanted.is_some() {
            self.close();
        }
        let cancel = CancelToken::new();
        let timeout = self.timeout;
        let body = serde_json::to_vec(message)
            .map_err(|error| McpError::new(format!("could not encode the request ({error})")))?;
        // Each POST owns a deadline independent of the idle timer restarted by each SSE chunk.
        // A login between attempts has its own deadline; closing the parent stops both attempts.
        let timeouts = HttpTimeouts {
            idle_ms: u32::try_from(self.timeout.as_millis())
                .unwrap_or(u32::MAX)
                .max(HttpTimeouts::default().idle_ms),
            ..HttpTimeouts::default()
        };
        let token = self.current_token();
        let request = HttpRequest {
            method: "POST".into(),
            url: self.url.clone(),
            headers: self.post_headers(token.as_deref()),
            body: Some(body.into()),
            timeouts,
            follow_redirects: false,
        };
        let oauth = self.oauth.then(|| OAuthContext {
            name: self.name.clone(),
            spec: self.spec.clone(),
            stale: token,
        });
        if wanted.is_some() {
            let (tx, rx) = mpsc::sync_channel(MAX_INBOX + 2);
            let stop = cancel.clone();
            let expected = wanted.clone();
            let worker = std::thread::Builder::new()
                .name("barehand-mcp-http".into())
                .spawn(move || {
                    let mut inbox = VecDeque::new();
                    let mut sink = McpSink::new(&mut inbox, wanted);
                    sink.forward = Some(tx.clone());
                    let result = post_authenticated(request, oauth, &stop, timeout, &mut sink);
                    // Only publish the matching reply after HTTP/sink validation. Session and
                    // completion records have reserved slots beyond the 64-message budget.
                    if result.is_ok() {
                        for message in inbox {
                            let _ = tx.try_send(Incoming::Message(message));
                        }
                    }
                    let _ = tx.try_send(Incoming::Finished(result));
                })
                .map_err(|error| McpError::new(format!("could not start the MCP request ({error})")))?;
            self.active = Some(Pending {
                cancel,
                rx,
                worker: Some(worker),
                wanted: expected,
            });
            return Ok(());
        }
        // Ping replies need their own POST while the original SSE transaction is open.
        let mut inbox = VecDeque::new();
        let mut sink = McpSink::new(&mut inbox, None);
        let result = post_authenticated(request, oauth, &cancel, timeout, &mut sink);
        if result.is_ok()
            && let Some(session) = sink.session.take()
        {
            self.session = Some(session);
        }
        if result.is_err() {
            self.close();
        }
        result
    }

    fn receive(&mut self, timeout: Duration) -> Result<Value, McpError> {
        let started = Instant::now();
        loop {
            let Some(active) = self.active.as_ref() else {
                return Err(McpError::new(
                    "the server's answer did not hold the reply that was asked for",
                ));
            };
            let event = active.rx.recv_timeout(timeout.saturating_sub(started.elapsed()));
            match event {
                Ok(Incoming::Session(session)) => self.session = Some(session),
                Ok(Incoming::Message(message)) => {
                    if active
                        .wanted
                        .as_ref()
                        .is_some_and(|id| message.get("id") == Some(id) && message.get("method").is_none())
                    {
                        self.close();
                    }
                    return Ok(message);
                }
                Ok(Incoming::Finished(result)) => {
                    self.close();
                    result?;
                    return Err(McpError::new(
                        "the server's answer did not hold the reply that was asked for",
                    ));
                }
                Err(error) => {
                    self.close();
                    return Err(McpError::new(format!("could not receive the server's reply ({error})")));
                }
            }
        }
    }

    fn close(&mut self) {
        self.active.take();
    }

    fn set_protocol_version(&mut self, version: &str) {
        self.version = Some(version.to_owned());
    }
}

/// The sign-in state one message is sent with; `stale` is the token the first attempt used.
struct OAuthContext {
    name: String,
    spec: McpServerConfig,
    stale: Option<String>,
}

/// One attempt's result: whether the transport ended cleanly and what the server said.
fn post_once(
    request: &HttpRequest,
    cancel: &CancelToken,
    sink: &mut McpSink<'_>,
) -> Result<(), (McpError, Option<u16>, String)> {
    let result = WinHttpTransport::default().send(request, cancel, sink);
    if let Some(error) = sink.error.take() {
        return Err((McpError::new(error), sink.status, String::new()));
    }
    if sink.found && sink.status.is_some_and(|status| (200..300).contains(&status)) {
        return Ok(());
    }
    if let Some(status) = sink.status
        && !(200..300).contains(&status)
    {
        let detail = String::from_utf8_lossy(&sink.body).trim().to_owned();
        let message = format!(
            "the server answered HTTP {status}{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {}", detail.chars().take(500).collect::<String>())
            }
        );
        let challenge = oauth::bearer_challenge(sink.www_authenticate.iter().map(String::as_str));
        return Err((McpError::new(message), Some(status), challenge));
    }
    if let Err(error) = result {
        return Err((
            McpError::new(format!("could not reach {} ({error})", request.url)),
            None,
            String::new(),
        ));
    }
    Ok(())
}

/// Send one message, and when a server that uses OAuth answers 401, try again once with a token
/// another call saved, a renewed token, or a sign-in the person finishes in the browser.
fn post_authenticated(
    request: HttpRequest,
    oauth: Option<OAuthContext>,
    cancel: &CancelToken,
    timeout: Duration,
    sink: &mut McpSink<'_>,
) -> Result<(), McpError> {
    match post_once(&request, &cancel.child_with_timeout(timeout), sink) {
        Ok(()) => Ok(()),
        Err((error, Some(401), challenge)) if !cancel.is_cancelled() => {
            let Some(oauth) = oauth else {
                return Err(error);
            };
            let options = oauth::LoginOptions::default();
            let renewed = auth::renewed_token(&oauth.name, &oauth.spec, oauth.stale.as_deref(), &challenge, &options);
            match renewed {
                Err(oauth_error) => Err(McpError::new(format!("{error}\nSigning in failed: {oauth_error}"))),
                Ok(Some(token)) => {
                    // Keep the original body, protocol version and session; only the token changes.
                    let request = request.header("Authorization", format!("Bearer {token}"));
                    sink.reset_for_retry();
                    post_once(&request, &cancel.child_with_timeout(timeout), sink).map_err(|(error, _, _)| error)
                }
                Ok(None) => Err(McpError::new(format!(
                    "{error}\nThe server asks for a sign-in; run `barehand -u {} bu-login`; the sign-in is kept and renewed.",
                    oauth.name
                ))),
            }
        }
        Err((error, _, _)) => Err(error),
    }
}

// One transaction owns its stream until matching reply, failure, replacement or Drop.
struct Pending {
    cancel: CancelToken,
    rx: Receiver<Incoming>,
    worker: Option<std::thread::JoinHandle<()>>,
    wanted: Option<Value>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

enum Incoming {
    Session(String),
    Message(Value),
    Finished(Result<(), McpError>),
}

struct McpSink<'a> {
    inbox: &'a mut VecDeque<Value>,
    forward: Option<SyncSender<Incoming>>,
    messages: usize,
    wanted: Option<Value>,
    status: Option<u16>,
    /// The server's `WWW-Authenticate` headers, kept for a 401's OAuth challenge.
    www_authenticate: Vec<String>,
    session: Option<String>,
    content_type: String,
    body: Vec<u8>,
    decoder: SseDecoder,
    received: usize,
    found: bool,
    error: Option<String>,
}

impl<'a> McpSink<'a> {
    fn new(inbox: &'a mut VecDeque<Value>, wanted: Option<Value>) -> Self {
        Self {
            inbox,
            forward: None,
            messages: 0,
            wanted,
            status: None,
            www_authenticate: Vec::new(),
            session: None,
            content_type: String::new(),
            body: Vec::new(),
            decoder: SseDecoder::new(),
            received: 0,
            found: false,
            error: None,
        }
    }

    /// Forget everything one HTTP transaction recorded, for the retry a sign-in makes possible.
    /// The session and protocol version belong to the connection, not the transaction; the
    /// forwards already sent to the reader are left alone.
    fn reset_for_retry(&mut self) {
        self.status = None;
        self.www_authenticate.clear();
        self.session = None;
        self.content_type.clear();
        self.body.clear();
        self.decoder = SseDecoder::new();
        self.received = 0;
        self.found = false;
        self.error = None;
    }

    fn take_text(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(items)) => {
                for item in items {
                    self.push_value(item);
                    if self.found || self.error.is_some() {
                        break;
                    }
                }
            }
            Ok(value) => self.push_value(value),
            Err(error) => self.error = Some(format!("the server returned invalid JSON ({error})")),
        }
    }

    fn push_value(&mut self, value: Value) {
        if !value.is_object() || self.error.is_some() {
            return;
        }
        if self.messages >= MAX_INBOX {
            self.error = Some("the server's reply queue exceeds 64 messages".into());
            return;
        }
        if self
            .wanted
            .as_ref()
            .is_some_and(|wanted| value.get("id") == Some(wanted) && value.get("method").is_none())
        {
            self.found = true;
        }
        self.messages += 1;
        if let Some(tx) = &self.forward
            && !self.found
        {
            if tx.try_send(Incoming::Message(value)).is_err() {
                self.error = Some("the server's reply queue exceeds 64 messages or is closed".into());
            }
        } else {
            self.inbox.push_back(value);
        }
    }

    fn complete_error() -> HttpError {
        HttpError::new(HttpErrorKind::Sink, "MCP response complete")
    }
}

impl ResponseSink for McpSink<'_> {
    fn on_head(&mut self, status: u16, headers: &[(String, String)]) -> Result<(), HttpError> {
        // No MCP request here is a range request. Even a valid object with the
        // expected id must not be accepted from an incomplete representation.
        if status == 206 {
            return Err(HttpError::new(
                HttpErrorKind::Protocol,
                "unexpected HTTP 206 Partial Content from MCP server",
            ));
        }
        self.status = Some(status);
        self.www_authenticate.clear();
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("content-type") {
                self.content_type = value.split(';').next().unwrap_or(value).trim().to_ascii_lowercase();
            } else if (200..300).contains(&status) && name.eq_ignore_ascii_case("mcp-session-id") {
                self.session = Some(value.trim().to_owned());
            } else if name.eq_ignore_ascii_case("www-authenticate") {
                self.www_authenticate.push(value.clone());
            }
        }
        if let (Some(tx), Some(session)) = (&self.forward, &self.session) {
            let _ = tx.try_send(Incoming::Session(session.clone()));
        }
        Ok(())
    }

    fn on_data(&mut self, data: &[u8]) -> Result<(), HttpError> {
        self.received = self.received.saturating_add(data.len());
        if self.received > MAX_BODY {
            self.error = Some("the server's answer is larger than 32 MiB".into());
            return Err(Self::complete_error());
        }
        if !self.status.is_some_and(|status| (200..300).contains(&status)) {
            // Never treat an HTTP error body as a successful JSON-RPC reply, even if its id matches.
            let room = 4096usize.saturating_sub(self.body.len());
            self.body.extend_from_slice(&data[..data.len().min(room)]);
            return Err(Self::complete_error());
        }
        if self.content_type == "text/event-stream" {
            let mut decoder = std::mem::take(&mut self.decoder);
            let result = decoder.push_with(data, |event| {
                self.take_text(&event.data);
                !self.found && self.error.is_none()
            });
            self.decoder = decoder;
            result.map_err(|error| {
                let message = format!("the event stream could not be read ({error})");
                self.error = Some(message.clone());
                HttpError::new(HttpErrorKind::Sink, message)
            })?;
            return if self.found || self.error.is_some() {
                Err(Self::complete_error())
            } else {
                Ok(())
            };
        }
        self.body.extend_from_slice(data);
        Ok(())
    }

    fn on_end(&mut self) -> Result<(), HttpError> {
        if !self.status.is_some_and(|status| (200..300).contains(&status)) {
            return Ok(());
        }
        if self.content_type == "text/event-stream" {
            match self.decoder.finish() {
                Ok(events) => {
                    for event in events {
                        self.take_text(&event.data);
                    }
                }
                Err(error) => self.error = Some(format!("the event stream could not be read ({error})")),
            }
        } else if !self.body.is_empty() {
            let body = std::mem::take(&mut self.body);
            match std::str::from_utf8(&body) {
                Ok(text) => self.take_text(text),
                Err(_) => self.error = Some("the server returned invalid UTF-8".into()),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn inbox() -> VecDeque<Value> {
        VecDeque::new()
    }

    #[test]
    fn unsolicited_partial_content_is_rejected_before_publishing_any_message() {
        let mut inbox = inbox();
        let mut sink = McpSink::new(&mut inbox, Some(json!(3)));
        let error = sink
            .on_head(206, &[("Content-Type".into(), "text/event-stream".into())])
            .unwrap_err();
        assert_eq!(error.kind, HttpErrorKind::Protocol);
        assert!(sink.status.is_none() && !sink.found && sink.inbox.is_empty());
    }

    #[test]
    fn a_batch_stops_at_the_wanted_reply_like_individual_events_do() {
        let mut items = vec![json!({"id":5,"method":"ping"}), json!({"id":5,"result":"ok"})];
        items.extend(vec![json!({"method":"notifications/progress"}); MAX_INBOX]);
        let body = serde_json::to_string(&items).unwrap();
        for stream in [true, false] {
            let mut inbox = inbox();
            let mut sink = McpSink::new(&mut inbox, Some(json!(5)));
            if stream {
                sink.on_head(200, &[("Content-Type".into(), "text/event-stream".into())])
                    .unwrap();
                assert!(sink.on_data(format!("data: {body}\n\n").as_bytes()).is_err());
            } else {
                sink.on_head(200, &[]).unwrap();
                sink.on_data(body.as_bytes()).unwrap();
                sink.on_end().unwrap();
            }
            assert!(sink.found && sink.error.is_none());
            assert_eq!(sink.inbox.len(), 2);
            assert_eq!(sink.inbox[1]["result"], "ok");
        }
    }

    #[test]
    fn a_json_reply_is_collected_and_marks_the_wanted_id_found() {
        let mut inbox = inbox();
        let mut sink = McpSink::new(&mut inbox, Some(json!(7)));
        sink.on_head(200, &[("Content-Type".into(), "application/json".into())])
            .unwrap();
        sink.on_data(br#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#)
            .unwrap();
        sink.on_end().unwrap();
        assert!(sink.found);
        let message = inbox.pop_front().unwrap();
        assert_eq!(message["result"]["ok"], true);
    }

    #[test]
    fn an_event_stream_reply_stops_at_the_wanted_id() {
        let mut inbox = inbox();
        let mut sink = McpSink::new(&mut inbox, Some(json!(3)));
        sink.on_head(
            200,
            &[("Content-Type".into(), "text/event-stream; charset=utf-8".into())],
        )
        .unwrap();
        let error = sink
            .on_data(b"data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n\n")
            .unwrap_err();
        assert_eq!(error.message, "MCP response complete");
        assert!(sink.found);
        assert_eq!(inbox.len(), 1);
    }

    #[test]
    fn session_headers_are_remembered() {
        let mut inbox = inbox();
        let mut sink = McpSink::new(&mut inbox, None);
        sink.on_head(
            200,
            &[
                ("Content-Type".into(), "application/json".into()),
                ("Mcp-Session-Id".into(), "abc".into()),
            ],
        )
        .unwrap();
        assert_eq!(sink.session.as_deref(), Some("abc"));
    }
    #[test]
    fn an_http_error_never_marks_a_matching_json_rpc_reply_successful() {
        let mut inbox = inbox();
        let mut sink = McpSink::new(&mut inbox, Some(json!(7)));
        sink.on_head(503, &[("content-type".into(), "text/event-stream".into())])
            .unwrap();
        assert!(sink.on_data(b"data: {\"id\":7,\"result\":{}}\n\n").is_err());
        sink.on_end().unwrap();
        assert!(!sink.found);
        assert!(inbox.is_empty());
    }

    #[test]
    fn malformed_events_abort_instead_of_waiting_for_the_server_to_close() {
        let mut inbox = inbox();
        let mut sink = McpSink::new(&mut inbox, Some(json!(7)));
        sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])
            .unwrap();
        assert!(sink.on_data(b"data: not JSON\n\n").is_err());
        assert!(sink.error.as_deref().unwrap().contains("invalid JSON"));
    }

    #[test]
    fn sse_reply_queue_and_total_transaction_bytes_are_bounded() {
        let mut inbox = inbox();
        let mut sink = McpSink::new(&mut inbox, Some(json!(7)));
        sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])
            .unwrap();
        let notification = b"data: {\"method\":\"notifications/progress\"}\n\n";
        for _ in 0..MAX_INBOX {
            sink.on_data(notification).unwrap();
        }
        assert!(sink.on_data(notification).is_err());
        assert!(sink.error.as_deref().unwrap().contains("64 messages"));
        assert_eq!(sink.inbox.len(), MAX_INBOX);

        let mut inbox = VecDeque::new();
        let mut sink = McpSink::new(&mut inbox, None);
        sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])
            .unwrap();
        sink.received = MAX_BODY;
        assert!(sink.on_data(b": ping\n\n").is_err());
        assert!(sink.error.as_deref().unwrap().contains("32 MiB"));
    }

    #[test]
    fn an_error_response_cannot_replace_the_session_before_retry() {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut inbox = inbox();
        let mut sink = McpSink::new(&mut inbox, Some(json!(7)));
        sink.forward = Some(tx);
        sink.on_head(401, &[("Mcp-Session-Id".into(), "invalid".into())])
            .unwrap();
        assert!(sink.session.is_none());
        assert!(rx.try_recv().is_err());
        sink.reset_for_retry();
        sink.on_head(200, &[("Mcp-Session-Id".into(), "valid".into())]).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Incoming::Session(id)) if id == "valid"));
    }

    #[test]
    fn invalid_utf8_json_is_not_repaired_into_a_successful_reply() {
        let mut inbox = inbox();
        let mut sink = McpSink::new(&mut inbox, Some(json!(7)));
        sink.on_head(200, &[]).unwrap();
        sink.on_data(b"{\"id\":7,\"result\":\"\xff\"}").unwrap();
        sink.on_end().unwrap();
        assert!(sink.error.as_deref().unwrap().contains("invalid UTF-8"));
        assert!(!sink.found);
    }

    #[test]
    fn a_matching_reply_finishes_before_malformed_trailing_framing() {
        let input = b"data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\ndata: \xff\n\n";
        for split in 0..=input.len() {
            let mut inbox = inbox();
            let mut sink = McpSink::new(&mut inbox, Some(json!(7)));
            sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])
                .unwrap();
            for bytes in [&input[..split], &input[split..]] {
                if sink.on_data(bytes).is_err() {
                    break;
                }
            }
            assert!(sink.found, "split {split}");
            assert!(sink.error.is_none(), "split {split}: {:?}", sink.error);
            assert_eq!(sink.inbox.len(), 1);
            assert_eq!(sink.inbox[0]["result"]["ok"], true);
        }
    }

    #[test]
    fn loopback_ping_precedes_final_reply() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let spec = McpServerConfig {
            url: Some(format!("http://{}", listener.local_addr().unwrap())),
            ..Default::default()
        };
        let server = std::thread::spawn(move || {
            let (mut original, _) = listener.accept().unwrap();
            let request = read_post(&mut original).1;
            original.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: fixture\r\nContent-Length: 100000\r\nConnection: close\r\n\r\ndata: {\"id\":\"ping\",\"method\":\"ping\"}\n\n").unwrap();
            listener.set_nonblocking(true).unwrap();
            let started = std::time::Instant::now();
            let mut ping = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if started.elapsed() > Duration::from_secs(3) {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            let (head, reply) = read_post(&mut ping);
            assert!(head.to_ascii_lowercase().contains("mcp-session-id: fixture\r\n"));
            assert_eq!(reply, json!({"jsonrpc":"2.0", "id":"ping", "result":{}}));
            ping.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            let reply = json!({"id":request["id"], "result":{"ok":true}});
            original.write_all(format!("data: {reply}\n\n").as_bytes()).unwrap();
            let mut byte = [0];
            match original.read(&mut byte) {
                Ok(0) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                    ) => {}
                other => panic!("transaction did not close: {other:?}"),
            }
            true
        });
        let mut client = crate::client::Client::with_transport(
            Box::new(Http::new("", &spec, Duration::from_secs(2))),
            Duration::from_secs(2),
        );
        let result = client.request("tools/list", None);
        let answered = server.join().unwrap();
        assert!(answered, "ping was not answered while the original response was open");
        assert_eq!(result.unwrap()["ok"], true);
    }

    fn read_post(stream: &mut std::net::TcpStream) -> (String, Value) {
        use std::io::Read;
        // Accepted sockets can inherit the listener's nonblocking mode on Windows.
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
            assert!(head.len() < 65536);
        }
        let head = String::from_utf8(head).unwrap();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        let mut body = vec![0; length];
        stream.read_exact(&mut body).unwrap();
        (head, serde_json::from_slice(&body).unwrap())
    }

    fn held_response(body: Vec<u8>, timeout: Duration) -> (Http, Receiver<()>, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let spec = McpServerConfig {
            url: Some(format!("http://{}", listener.local_addr().unwrap())),
            ..Default::default()
        };
        let (sent, ready) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_post(&mut stream);
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: fixture\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n").unwrap();
            stream.write_all(&body).unwrap();
            sent.send(()).unwrap();
            let mut byte = [0];
            match stream.read(&mut byte) {
                Ok(0) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                    ) => {}
                other => panic!("transaction did not close: {other:?}"),
            }
        });
        (Http::new("", &spec, timeout), ready, worker)
    }

    #[test]
    fn dropping_an_active_http_transaction_cancels_and_joins_its_worker() {
        let (mut http, ready, server) = held_response(b": waiting\n\n".to_vec(), Duration::from_secs(60));
        http.send(&json!({"id":1,"method":"tools/list"})).unwrap();
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        let started = Instant::now();
        drop(http);
        server.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn full_http_queue_preserves_its_failure_and_closes_without_a_receiver() {
        let body = "data: {\"method\":\"notifications/progress\"}\n\n"
            .repeat(MAX_INBOX + 1)
            .into_bytes();
        let (mut http, ready, server) = held_response(body, Duration::from_secs(3));
        http.send(&json!({"id":1,"method":"tools/list"})).unwrap();
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        server.join().unwrap();
        http.active.as_mut().unwrap().worker.take().unwrap().join().unwrap();
        for _ in 0..MAX_INBOX {
            assert_eq!(
                http.receive(Duration::from_secs(1)).unwrap()["method"],
                "notifications/progress"
            );
        }
        assert!(
            http.receive(Duration::from_secs(1))
                .unwrap_err()
                .0
                .contains("64 messages")
        );
        assert!(http.active.is_none());
    }

    #[test]
    fn http_stream_deadline_closes_the_owned_transaction() {
        let (mut http, ready, server) = held_response(b": waiting\n\n".to_vec(), Duration::from_secs(1));
        http.send(&json!({"id":1,"method":"tools/list"})).unwrap();
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(http.receive(Duration::from_secs(3)).unwrap_err().0.contains("cancel"));
        assert!(http.active.is_none());
        server.join().unwrap();
    }

    #[test]
    fn short_json_http_body_never_publishes_a_matching_reply() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let spec = McpServerConfig {
            url: Some(format!("http://{}", listener.local_addr().unwrap())),
            ..Default::default()
        };
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_post(&mut stream);
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n{\"id\":1,\"result\":{\"ok\":true}}").unwrap();
        });
        let mut http = Http::new("", &spec, Duration::from_secs(3));
        http.send(&json!({"id":1,"method":"tools/list"})).unwrap();
        assert!(http.receive(Duration::from_secs(3)).is_err());
        assert!(http.active.is_none());
        server.join().unwrap();
    }

    #[test]
    fn loopback_initialization_preserves_session_and_protocol() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let spec = McpServerConfig {
            url: Some(format!("http://{}", listener.local_addr().unwrap())),
            ..Default::default()
        };
        let server = std::thread::spawn(move || {
            for method in ["initialize", "notifications/initialized", "tools/list"] {
                let (mut stream, _) = listener.accept().unwrap();
                let (head, request) = read_post(&mut stream);
                assert_eq!(request["method"], method);
                if method != "initialize" {
                    assert!(head.to_ascii_lowercase().contains("mcp-session-id: fixture\r\n"));
                    assert!(head.contains("2025-06-18"));
                }
                if method == "notifications/initialized" {
                    stream
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .unwrap();
                } else {
                    let body = json!({"id":request["id"],"result":{"protocolVersion":"2025-06-18","tools":[{"name":"fixture"}]}}).to_string();
                    stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).unwrap();
                }
            }
        });
        let mut client = crate::client::Client::open(&spec, Duration::from_secs(3)).unwrap();
        assert_eq!(client.tools().unwrap()[0]["name"], "fixture");
        server.join().unwrap();
    }

    #[test]
    fn a_new_http_request_joins_the_previous_stream_before_replacement() {
        let (mut http, ready, server) = held_response(b": waiting\n\n".to_vec(), Duration::from_secs(60));
        http.send(&json!({"id":1,"method":"tools/list"})).unwrap();
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        http.send(&json!({"id":2,"method":"tools/list"})).unwrap();
        server.join().unwrap();
        assert_eq!(http.active.as_ref().unwrap().wanted, Some(json!(2)));
        drop(http);
    }
}
