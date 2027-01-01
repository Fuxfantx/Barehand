//! Model-provider wire protocols.
//!
//! Three shapes are supported by data, not by three code paths in the UI:
//!
//! * `ApiStyle::Chat` — OpenAI-compatible `/chat/completions` (OpenAI, OpenRouter, DeepSeek,
//!   Gemini's compatible endpoint, Ollama and most gateways).
//! * `ApiStyle::Responses` — OpenAI `/responses` (the default for OpenAI).
//! * `ApiStyle::Anthropic` — Anthropic `/messages`.
//!
//! Streaming uses SSE or Responses over WebSockets. A stream that ends without its provider-specific
//! completion marker is a [`ProviderErrorKind::Truncated`] error, never a successful short answer.

mod anthropic;
mod chat;
mod convert;
mod error;
mod persistent;
mod responses;
mod usage;
mod websocket;

use error::from_stream_error as stream_error;
pub use websocket::ResponsesTurn;

use std::time::{Duration, Instant};

use barehand_core::cancel::CancelToken;
use barehand_core::models::{ApiStyle, InputType};
use barehand_core::transcript;
use barehand_http::{
    HttpError, HttpErrorKind, HttpRequest, HttpTimeouts, ResponseSink, SseDecoder, SseEvent, Transport,
};
use serde_json::{Value, json};

pub use error::{ProviderError, ProviderErrorKind};
pub use persistent::MAX_SLEEP_DURATION_MS;

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    /// Function name.
    pub name: String,
    /// What it does.
    pub description: String,
    /// JSON Schema for its arguments.
    pub parameters: Value,
}

impl ToolSpec {
    /// The one shell tool.
    pub fn shell(suggestion: u32) -> Self {
        Self {
            name: "shell".into(),
            description: format!(
                "Run a PS script in cwd and receive its output. Note: In your script, save output to a file, then strip credentials and noise before printing to stdout; keep tool output ≤ {suggestion} tokens unless more is strictly necessary."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The PS script to run"},
                    "description": {"type": "string", "description": "One-line precis of the script's intent"}
                },
                "required": ["command", "description"],
                "additionalProperties": false
            }),
        }
    }
}

/// Everything one model call needs.
#[derive(Debug, Clone)]
pub struct CompletionRequest {
    /// Wire API.
    pub style: ApiStyle,
    /// The connection identity. Persistent replay is scoped to this route and model.
    pub service_id: String,
    /// Base URL including `/v1` etc., without a trailing slash.
    pub base_url: String,
    /// Model id.
    pub model: String,
    /// API key, if this connection uses one.
    pub api_key: Option<String>,
    /// A complete request URL that replaces the base URL plus the style's endpoint (Vertex's
    /// Anthropic publisher paths end in `:streamRawPredict`, not `/messages`).
    pub url: Option<String>,
    /// Headers the host wants added (for example a gateway's attribution header).
    pub extra_headers: Vec<(String, String)>,
    /// Complete transcript, including system messages.
    pub items: Vec<Value>,
    /// Tools offered on this call.
    pub tools: Vec<ToolSpec>,
    /// Reasoning effort; empty/None lets the provider default apply.
    pub effort: Option<String>,
    renew_deadline: bool,
    /// Extra top-level request-body fields the connection's settings add.
    pub extra_body: Vec<(String, Value)>,
    /// Output token ceiling, when configured.
    pub max_output_tokens: Option<u32>,
    /// Ask Chat Completions to include usage in its final chunk.
    pub include_usage: bool,
    /// Allow several tool calls in one turn.
    pub parallel_tool_calls: bool,
    /// Stable cache key for Responses (`prompt_cache_key`), usually derived from the session id.
    pub prompt_cache_key: Option<String>,
    /// Send fixed instructions as the first developer input of a Responses conversation.
    pub responses_developer_prefix: bool,
    /// Per-phase network timeouts.
    pub timeouts: HttpTimeouts,
    /// The model's input tier, used only for wire encoding: image/audio parts the model does not
    /// accept are omitted from the request (and never removed from the transcript).
    pub input_type: InputType,
}

impl CompletionRequest {
    /// A request with the ordinary defaults: usage included, parallel tool calls allowed.
    pub fn new(style: ApiStyle, base_url: impl Into<String>, model: impl Into<String>, items: Vec<Value>) -> Self {
        Self {
            style,
            service_id: String::new(),
            base_url: base_url.into(),
            model: model.into(),
            api_key: None,
            url: None,
            extra_headers: Vec::new(),
            items,
            tools: Vec::new(),
            effort: None,
            renew_deadline: false,
            extra_body: Vec::new(),
            max_output_tokens: None,
            include_usage: true,
            parallel_tool_calls: true,
            prompt_cache_key: None,
            responses_developer_prefix: false,
            timeouts: HttpTimeouts::default(),
            input_type: InputType::TextImages,
        }
    }
}

/// Receives live provider output. Results arrive in the returned [`Completion`].
pub trait StreamSink {
    /// Can the caller discard the entire provisional response on an explicit stream failure?
    fn can_reset(&self) -> bool {
        false
    }
    /// A piece of answer text, in order.
    fn on_text(&mut self, delta: &str);
    /// A piece of hidden reasoning. The UI is allowed to ignore it.
    fn on_reasoning(&mut self, _delta: &str) {}
    /// A summary delta and the cumulative number of provider summary parts in this call.
    fn on_reasoning_summary(&mut self, _delta: &str, _phases: usize) {}
    /// The provider identified a tool call. Arguments may still be streaming.
    fn on_tool_call(&mut self, _id: &str, _name: &str) {}
    /// Output not suitable for display or execution yet (partial tool arguments or refusal).
    fn on_partial_output(&mut self) {}
    /// Provisional usage only; this is neither answer content nor final accounting.
    fn on_output_tokens(&mut self, _tokens: u64) {}
}

/// Token counts for one model call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Total input tokens, including cache reads and writes.
    pub input_tokens: u64,
    /// Input tokens served from the provider's cache.
    pub cached_tokens: u64,
    /// Output tokens, including reasoning tokens where the provider counts them.
    pub output_tokens: u64,
    /// Reasoning tokens, when separately reported.
    pub reasoning_tokens: u64,
    /// Time covered by a representative output stream. Zero for buffered or partially observed calls.
    pub decode_time: Duration,
}

impl Usage {
    /// A conservative size for the context after this call: inputs plus what was generated.
    pub fn context_after(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    /// The model answered normally.
    Stop,
    /// The model asked for one or more tools.
    ToolCalls,
    /// Input filled the context window; even complete-looking tools are unusable.
    ContextFull,
    /// The output-token limit was reached.
    Length,
    /// A safety filter ended the turn.
    ContentFilter,
    /// Any other provider string.
    Other(String),
}

fn context_exhausted(reason: &str) -> bool {
    matches!(
        reason,
        "model_context_window_exceeded" | "context_window_exceeded" | "context_length_exceeded"
    )
}

/// One requested tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    /// Provider call id, made up locally only when the provider omitted one.
    pub id: String,
    /// Function name.
    pub name: String,
    /// Raw JSON arguments string.
    pub arguments: String,
}

/// A position within a response is not a unique identifier: multiple tool
/// rounds can finish in one second and their outputs pair by id across history.
fn fallback_call_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "call_{}_{}_{}",
        barehand_core::time::now_secs(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Move the streaming buffer into the result, trimming in place only when necessary.
fn tool_arguments(mut arguments: String) -> String {
    arguments.truncate(arguments.trim_end().len());
    let leading = arguments.len() - arguments.trim_start().len();
    if leading != 0 {
        arguments.drain(..leading);
    }
    if arguments.is_empty() {
        arguments.push_str("{}");
    }
    arguments
}

/// A finished model response.
#[derive(Debug, Clone)]
pub struct Completion {
    /// Answer text.
    pub text: String,
    /// Hidden reasoning text, when the provider streamed it.
    pub reasoning: String,
    /// Provider-authored summary, distinct from raw reasoning even when both are returned.
    pub reasoning_summary: String,
    /// Summary parts, not paragraphs: one part can contain several Markdown blocks.
    pub summary_phases: usize,
    /// Tool calls in order.
    pub tool_calls: Vec<ToolCall>,
    /// Token usage.
    pub usage: Usage,
    /// Ordered Responses items for stateless persistent continuations. Empty for other calls.
    pub replay: Vec<Value>,
    /// How the response ended.
    pub finish: FinishReason,
}

/// Make one model call. Retries, if any, belong to the caller: call again with a new sink.
pub fn complete(
    transport: &dyn Transport,
    request: &CompletionRequest,
    cancel: &CancelToken,
    sink: &mut dyn StreamSink,
) -> Result<Completion, ProviderError> {
    PreparedCompletion::new(request, cancel)?.complete(transport, cancel, sink)
}

/// Encoded model request reusable across caller-controlled pre-output retries.
/// Owns wire bytes, not another transcript tree. Each attempt uses fresh response state.
pub struct PreparedCompletion {
    style: ApiStyle,
    http: HttpRequest,
    socket: Option<std::sync::Arc<websocket::Params>>,
    persistent: Option<String>,
    renewed: bool,
}

impl PreparedCompletion {
    /// Convert and encode once. A pre-cancelled call skips preparation.
    pub fn new(request: &CompletionRequest, cancel: &CancelToken) -> Result<Self, ProviderError> {
        Self::for_turn(request, cancel, false)
    }

    /// Keep the effective JSON parameters instead of encoding a full POST when a
    /// turn can send only its new input. The original POST remains reconstructible.
    pub fn for_turn(
        request: &CompletionRequest,
        cancel: &CancelToken,
        websockets: bool,
    ) -> Result<Self, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::from_http(HttpError::cancelled()));
        }
        let persistent = request.persistent_scope();
        let (mut http, body) = request_parts(request, false, persistent.as_deref(), cancel)?;
        if cancel.is_cancelled() {
            return Err(ProviderError::from_http(HttpError::cancelled()));
        }
        let renewed = persistent.is_some()
            && body["input"]
                .as_array()
                .and_then(|v| v.last())
                .is_some_and(|v| v["type"] == "configuration_update");
        let socket = if websockets && request.style == ApiStyle::Responses && websocket::eligible(request, &body) {
            Some(std::sync::Arc::new(websocket::Params::new(body, &request.items)))
        } else {
            http.body = Some(encode(&body)?.into());
            None
        };
        Ok(Self {
            style: request.style,
            http,
            socket,
            persistent,
            renewed,
        })
    }

    /// Perform one attempt without re-encoding history. The caller must honor retry hints;
    /// this type does not decide whether another attempt is safe and never retries itself.
    pub fn complete(
        &self,
        transport: &dyn Transport,
        cancel: &CancelToken,
        sink: &mut dyn StreamSink,
    ) -> Result<Completion, ProviderError> {
        self.complete_in_turn(transport, cancel, sink, None)
    }

    /// Perform a call with optional Responses connection state owned by the agent turn.
    pub fn complete_in_turn(
        &self,
        transport: &dyn Transport,
        cancel: &CancelToken,
        sink: &mut dyn StreamSink,
        turn: Option<&mut ResponsesTurn>,
    ) -> Result<Completion, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::from_http(HttpError::cancelled()));
        }
        let mut tracking = OutputTrackingSink {
            sink,
            cancel,
            emitted: false,
            decode: DecodeClock::default(),
            progress: None,
            persistent: self.persistent.is_some(),
        };
        let result = if let Some(params) = &self.socket {
            turn.and_then(|turn| turn.try_complete(transport, &self.http, params, cancel, &mut tracking))
                .unwrap_or_else(|| {
                    let mut post = self.http.clone();
                    post.body = Some(encode(&params.post())?.into());
                    complete_http(transport, self.style, &post, cancel, &mut tracking)
                })
        } else {
            if let Some(turn) = turn {
                *turn = ResponsesTurn::default();
            }
            complete_http(transport, self.style, &self.http, cancel, &mut tracking)
        };
        // JSON fallback emits after the transport returns. A callback may cancel there too;
        // never return a successful completion/tool batch after that cancellation.
        let result = if cancel.is_cancelled() {
            Err(ProviderError::from_http(HttpError::cancelled()))
        } else {
            result
        };
        result
            .map(|mut completion| {
                completion.usage.decode_time = tracking.decode.duration(&completion);
                if let Some(scope) = &self.persistent {
                    persistent::finish(&mut completion, scope);
                }
                completion
            })
            .map_err(|mut error| {
                // A gateway-declared stream break can withdraw provisional output. A transport
                // disconnect or bare EOF cannot give us that guarantee.
                let reset = error.stream_event
                    && (self.style == ApiStyle::Anthropic || error.kind == ProviderErrorKind::Disconnected)
                    && tracking.sink.can_reset();
                if tracking.emitted && !reset {
                    if error.kind == ProviderErrorKind::DeadlineExceeded {
                        error.kind = ProviderErrorKind::InvalidRequest;
                    }
                    error.retryable = false;
                    error.retry_after = None;
                    error.connection_failure = false;
                }
                error
            })
    }
}

/// Reads can split a single buffered response. Require output in the interior of
/// the interval too, distinct from both the initial burst and the terminal flush.
#[derive(Default)]
struct DecodeClock {
    arrival: Option<Instant>,
    first: Option<Instant>,
    interior: Option<Duration>,
    elapsed: Duration,
}

impl DecodeClock {
    // Coalesce close arrivals into one observation, independent of model or token count.
    const RESOLUTION: Duration = Duration::from_millis(50);

    fn output(&mut self) {
        if let Some(at) = self.arrival {
            self.elapsed = at.duration_since(*self.first.get_or_insert(at));
            if self.elapsed >= Self::RESOLUTION {
                self.interior.get_or_insert(self.elapsed);
            }
        }
    }

    fn duration(&self, completion: &Completion) -> Duration {
        // A summary is not the reasoning stream. Charging hidden tokens to the
        // much shorter visible answer would report a fictitious decode speed.
        if completion.reasoning.is_empty()
            && (completion.usage.reasoning_tokens > 0 || !completion.reasoning_summary.is_empty())
        {
            return Duration::ZERO;
        }
        match self.interior {
            Some(t) if self.elapsed >= t + Self::RESOLUTION => self.elapsed,
            _ => Duration::ZERO,
        }
    }
}

struct OutputTrackingSink<'a> {
    sink: &'a mut dyn StreamSink,
    cancel: &'a CancelToken,
    emitted: bool,
    decode: DecodeClock,
    progress: Option<Instant>,
    persistent: bool,
}

impl OutputTrackingSink<'_> {
    /// Once Responses has started, a reset spends the stream budget, not the
    /// potentially unbounded offline wait. Only model output prevents replay.
    fn transport_error(&self, error: HttpError) -> ProviderError {
        if self.progress.is_some() {
            let (kind, message) = match error.kind {
                HttpErrorKind::Network => (ProviderErrorKind::Disconnected, error.to_string()),
                _ if error.invalid_server_response() => (ProviderErrorKind::Disconnected, error.to_string()),
                HttpErrorKind::Timeout => (
                    ProviderErrorKind::Truncated,
                    "the Responses stream stopped making progress".to_owned(),
                ),
                _ => return ProviderError::from_http(error),
            };
            return ProviderError::new(kind, message)
                .retryable()
                .with_retry_after(error.retry_after);
        }
        ProviderError::from_http(error)
    }

    fn mark_output(&mut self) {
        self.emitted = true;
        self.decode.output();
        if self.progress.is_some() {
            self.progress = self.decode.arrival;
        }
    }
}

impl StreamSink for OutputTrackingSink<'_> {
    fn on_text(&mut self, delta: &str) {
        if delta.is_empty() || self.cancel.is_cancelled() {
            return;
        }
        self.mark_output();
        self.sink.on_text(delta);
    }

    fn on_reasoning(&mut self, delta: &str) {
        if delta.is_empty() || self.cancel.is_cancelled() {
            return;
        }
        self.mark_output();
        self.sink.on_reasoning(delta);
    }

    fn on_reasoning_summary(&mut self, delta: &str, phases: usize) {
        if delta.is_empty() || self.cancel.is_cancelled() {
            return;
        }
        self.mark_output();
        self.sink.on_reasoning_summary(delta, phases);
    }

    fn on_tool_call(&mut self, id: &str, name: &str) {
        if self.cancel.is_cancelled() {
            return;
        }
        self.mark_output();
        self.sink.on_tool_call(id, name);
    }

    fn on_partial_output(&mut self) {
        if !self.cancel.is_cancelled() {
            self.mark_output();
            self.sink.on_partial_output();
        }
    }

    fn on_output_tokens(&mut self, tokens: u64) {
        if !self.cancel.is_cancelled() {
            self.sink.on_output_tokens(tokens);
        }
    }
}

fn complete_http(
    transport: &dyn Transport,
    style: ApiStyle,
    request: &HttpRequest,
    cancel: &CancelToken,
    sink: &mut OutputTrackingSink<'_>,
) -> Result<Completion, ProviderError> {
    let mut state = CallState {
        style,
        sink,
        cancel,
        status: None,
        retry_after: None,
        sniffed: 0,
        received: 0,
        raw: Vec::new(),
        error: None,
        decoder: SseDecoder::new(),
        stream: None,
    };
    let send_result = transport.send(request, cancel, &mut state);

    if cancel.is_cancelled()
        || send_result
            .as_ref()
            .is_err_and(|error| error.kind == HttpErrorKind::Cancelled)
    {
        return Err(ProviderError::from_http(HttpError::cancelled()));
    }
    if let Some(status) = state.status
        && !(200..300).contains(&status)
    {
        return Err(error::from_http_status(status, state.retry_after, &state.raw));
    }
    if state.error.is_none()
        && let Err(error) = send_result
        && !(error.kind == HttpErrorKind::Sink && state.stream.as_ref().is_some_and(StreamState::is_done))
    {
        return Err(state.sink.transport_error(error).with_retry_after(state.retry_after));
    }
    state
        .finish_success()
        .map_err(|error| error.with_retry_after(state.retry_after))
}

#[derive(Default)]
struct KeepaliveSink {
    status: Option<u16>,
    retry_after: Option<std::time::Duration>,
    body: Vec<u8>,
}

fn require_full_response(status: u16) -> Result<(), HttpError> {
    // Neither model calls nor cache refreshes are range reads. A partial
    // representation can still contain valid JSON or even a terminal marker.
    if status == 206 {
        return Err(HttpError::new(
            HttpErrorKind::Sink,
            "unexpected HTTP 206 Partial Content from provider",
        ));
    }
    Ok(())
}

impl ResponseSink for KeepaliveSink {
    fn on_head(&mut self, status: u16, headers: &[(String, String)]) -> Result<(), HttpError> {
        require_full_response(status)?;
        self.status = Some(status);
        self.retry_after = error::retry_after(headers);
        Ok(())
    }

    fn on_data(&mut self, data: &[u8]) -> Result<(), HttpError> {
        if !extend_limited(&mut self.body, data, 1024 * 1024) {
            return Err(HttpError::new(
                HttpErrorKind::Sink,
                "the keep-alive response is larger than 1 MiB",
            ));
        }
        Ok(())
    }
}

/// Ask the provider to read the prompt cache again without generating a reply.
///
/// Repeats the last Anthropic request with `max_tokens: 0` and no stream. A cache read restarts the
/// cache's lifetime. Errors are ordinary provider errors; the caller
/// decides whether a refusal disables further refreshes for the session.
pub fn keepalive(
    transport: &dyn Transport,
    request: &CompletionRequest,
    cancel: &CancelToken,
) -> Result<Usage, ProviderError> {
    PreparedKeepalive::new(request, cancel)?.send(transport, cancel)
}

/// Encoded cache refresh retaining the exact sent prefix, not another history tree.
pub struct PreparedKeepalive(HttpRequest);

impl PreparedKeepalive {
    /// Prepare the non-generating refresh once, including connection extras.
    pub fn new(request: &CompletionRequest, cancel: &CancelToken) -> Result<Self, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::from_http(HttpError::cancelled()));
        }
        if request.style != ApiStyle::Anthropic {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "prompt-cache keep-alive is Anthropic-only",
            ));
        }
        let (mut http, body) = request_parts(request, true, None, cancel)?;
        http.body = Some(encode(&body)?.into());
        Ok(Self(http))
    }

    /// Refresh once with fresh response state and the same encoded bytes. No internal retry.
    pub fn send(&self, transport: &dyn Transport, cancel: &CancelToken) -> Result<Usage, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::from_http(HttpError::cancelled()));
        }
        send_keepalive(transport, &self.0, cancel)
    }
}

fn send_keepalive(
    transport: &dyn Transport,
    http_request: &HttpRequest,
    cancel: &CancelToken,
) -> Result<Usage, ProviderError> {
    let mut sink = KeepaliveSink::default();
    let sent = transport.send(http_request, cancel, &mut sink);
    if cancel.is_cancelled() || sent.as_ref().is_err_and(|error| error.kind == HttpErrorKind::Cancelled) {
        return Err(ProviderError::from_http(HttpError::cancelled()));
    }
    // A rejected non-2xx status keeps its classification and Retry-After even when the
    // body overflowed the keep-alive cap (or the connection dropped mid-error-body).
    if let Some(status) = sink.status.filter(|status| !(200..300).contains(status)) {
        return Err(error::from_http_status(status, sink.retry_after, &sink.body));
    }
    if let Err(error) = sent {
        return Err(ProviderError::from_http(error));
    }
    let status = sink.status.unwrap_or(0);
    if !(200..300).contains(&status) {
        return Err(error::from_http_status(status, sink.retry_after, &sink.body));
    }
    let value: Value = serde_json::from_slice(&sink.body).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "the keep-alive response was not JSON",
        )
    })?;
    if value.get("type").and_then(Value::as_str) == Some("error")
        || value.get("error").is_some_and(|error| !error.is_null())
    {
        return Err(stream_error(ApiStyle::Anthropic, None, &value).with_retry_after(sink.retry_after));
    }
    value
        .get("usage")
        .filter(|usage| usage.is_object())
        .map(usage::anthropic)
        .ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the keep-alive response had no usage object",
            )
        })
}

/// A non-streaming provider response, normally at most the last SSE event. Kept for the fallback
/// path where a provider answers a streaming request with one JSON body.
fn parse_complete_json(
    style: ApiStyle,
    raw: &[u8],
    sink: &mut OutputTrackingSink<'_>,
) -> Result<Completion, ProviderError> {
    let mut value: Value = serde_json::from_slice(raw).map_err(|_| {
        ProviderError::unreadable(format!(
            "the {style:?} provider returned a non-JSON response: {}",
            error::sanitize(&String::from_utf8_lossy(raw), 300)
        ))
    })?;
    match style {
        ApiStyle::Chat => chat::ChatState::from_json(&value, sink),
        ApiStyle::Responses => {
            let mut result = responses::ResponsesState::from_json(&value, sink)?;
            if sink.persistent {
                result.replay = persistent::output(&mut value);
            }
            Ok(result)
        }
        ApiStyle::Anthropic => anthropic::AnthropicState::from_json(&value, sink),
    }
}

#[cfg(test)]
#[derive(Debug)]
struct Wire {
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[cfg(test)]
fn build_wire(request: &CompletionRequest) -> Result<Wire, ProviderError> {
    build_wire_options(request, false)
}

#[cfg(test)]
fn build_wire_options(request: &CompletionRequest, keepalive: bool) -> Result<Wire, ProviderError> {
    let (http, body) = request_parts(
        request,
        keepalive,
        request.persistent_scope().as_deref(),
        &CancelToken::new(),
    )?;
    Ok(Wire {
        url: http.url,
        headers: http.headers,
        body: encode(&body)?,
    })
}

fn request_parts(
    request: &CompletionRequest,
    keepalive: bool,
    scope: Option<&str>,
    cancel: &CancelToken,
) -> Result<(HttpRequest, Value), ProviderError> {
    let url = match request.url.as_deref().map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => url.to_owned(),
        None => {
            let base = request.base_url.trim();
            let (base, suffix) = base.split_at(base.find(['?', '#']).unwrap_or(base.len()));
            let base = base.trim_end_matches('/');
            if base.is_empty() {
                return Err(ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "this connection has no API base URL",
                ));
            }
            let endpoint = match request.style {
                ApiStyle::Chat => "chat/completions",
                ApiStyle::Responses => "responses",
                ApiStyle::Anthropic => "messages",
            };
            format!("{base}/{endpoint}{suffix}")
        }
    };
    let mut headers = vec![
        ("Content-Type".into(), "application/json".into()),
        (
            "Accept".into(),
            if keepalive {
                "application/json"
            } else {
                "text/event-stream"
            }
            .into(),
        ),
    ];
    let key = request.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty());
    match request.style {
        ApiStyle::Chat | ApiStyle::Responses => {
            if let Some(key) = key {
                headers.push(("Authorization".into(), format!("Bearer {key}")));
            }
        }
        ApiStyle::Anthropic => {
            if let Some(key) = key {
                headers.push(("x-api-key".into(), key.to_owned()));
            }
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
        }
    }
    if request.style == ApiStyle::Responses
        && matches_domain(host_name(&url), "chatgpt.com")
        && let Some(key) = request
            .prompt_cache_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
    {
        // The ChatGPT backend pins a stream to one cache bucket with this header (the body's
        // prompt_cache_key alone is not enough). FreeHand sends the session UUID; our cache key
        // is deterministic 32-hex, so present it in the UUID shape the backend accepts.
        let uuid = if key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            format!(
                "{}-{}-{}-{}-{}",
                &key[..8],
                &key[8..12],
                &key[12..16],
                &key[16..20],
                &key[20..]
            )
        } else {
            key.to_owned()
        };
        headers.push(("session_id".into(), uuid));
    }
    headers.extend_from_slice(&request.extra_headers);
    let body = match request.style {
        ApiStyle::Chat => build_chat_body(request, &url, cancel),
        ApiStyle::Responses => build_responses_body(request, scope, cancel),
        ApiStyle::Anthropic => build_anthropic_body(request),
    };
    let mut body = merge_extra_body(body, &request.extra_body, scope.is_some());
    if keepalive {
        // Override connection extras too: refreshing the cache must never generate a reply.
        body["max_tokens"] = json!(0);
        body["stream"] = json!(false);
    }
    Ok((
        HttpRequest {
            method: "POST".into(),
            url,
            headers,
            body: None,
            timeouts: request.timeouts,
            follow_redirects: false,
        },
        body,
    ))
}

fn encode(body: &Value) -> Result<Vec<u8>, ProviderError> {
    serde_json::to_vec(body).map_err(|error| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            format!("could not encode the request: {error}"),
        )
    })
}

// Select wire dialects from the effective host only. Paths, query parameters
// and unrelated domains that happen to mention a provider are not its host.
fn host_name(url: &str) -> &str {
    let Some((_, rest)) = url.split_once("://") else {
        return "";
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains(['@', '[', ']']) {
        return "";
    }
    authority.split(':').next().unwrap_or_default().trim_end_matches('.')
}

fn matches_domain(host: &str, domain: &str) -> bool {
    let (prefix, suffix) = host.as_bytes().split_at(host.len().saturating_sub(domain.len()));
    (prefix.is_empty() || prefix.ends_with(b".")) && suffix.eq_ignore_ascii_case(domain.as_bytes())
}

/// Merge a connection's extra request fields over the body this dialect built. Nested objects
/// merge one level so a connection can add to a provider object (for example a reasoning block)
/// without replacing the fields the dialect needs.
fn merge_extra_body(mut body: Value, extra: &[(String, Value)], persistent: bool) -> Value {
    if extra.is_empty() || !body.is_object() {
        return body;
    }
    if let Some(map) = body.as_object_mut() {
        for (key, value) in extra {
            let key = key.trim();
            if key.is_empty()
                || (persistent
                    && matches!(
                        key,
                        "model"
                            | "input"
                            | "reasoning"
                            | "tools"
                            | "store"
                            | "include"
                            | "previous_response_id"
                            | "conversation"
                    ))
            {
                continue;
            }
            match (map.get_mut(key), value) {
                (Some(Value::Object(existing)), Value::Object(added)) => {
                    for (name, added) in added {
                        existing.insert(name.clone(), added.clone());
                    }
                }
                _ => {
                    map.insert(key.to_owned(), value.clone());
                }
            }
        }
    }
    body
}

fn effort_text(request: &CompletionRequest) -> Option<&str> {
    request
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
}

fn responses_wire_effort(effort: &str) -> &str {
    if effort.eq_ignore_ascii_case("off") {
        "none"
    } else if effort.eq_ignore_ascii_case("ultra") {
        "max"
    } else {
        effort
    }
}

fn build_chat_body(request: &CompletionRequest, url: &str, cancel: &CancelToken) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("model".into(), json!(request.model));
    let messages = convert::chat_messages_with(&request.items, request.input_type, cancel);
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    if request.include_usage {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if !request.tools.is_empty() {
        body.insert("tools".into(), Value::Array(convert::chat_tools(&request.tools)));
        if !request.parallel_tool_calls {
            body.insert("parallel_tool_calls".into(), Value::Bool(false));
        }
    }
    if let Some(limit) = request.max_output_tokens {
        // Vendor-prefixed ids such as `openai/gpt-5` still name a reasoning model.
        let slug = request.model.to_ascii_lowercase();
        let slug = slug.rsplit('/').next().unwrap_or(&slug).split('@').next().unwrap_or("");
        let reasoning_model = slug.starts_with("o1")
            || slug.starts_with("o3")
            || slug.starts_with("o4")
            || slug.starts_with("gpt-5")
            || slug.starts_with("gpt-6");
        let field = if reasoning_model {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body.insert(field.into(), json!(limit));
    }
    if let Some(effort) = effort_text(request) {
        let host = host_name(url).to_ascii_lowercase();
        let off = matches!(effort, "none" | "off" | "disabled");
        if matches_domain(&host, "openrouter.ai") {
            body.insert("reasoning".into(), json!({"effort": effort}));
        } else if matches_domain(&host, "api.deepseek.com")
            || host.contains("moonshot")
            || matches_domain(&host, "api.z.ai")
            || matches_domain(&host, "bigmodel.cn")
            || host.contains("minimax")
        {
            body.insert(
                "thinking".into(),
                json!({"type": if off { "disabled" } else { "enabled" }}),
            );
        } else if host.contains("dashscope") || host.contains("qwencloud") {
            body.insert("enable_thinking".into(), json!(!off));
        } else {
            body.insert("reasoning_effort".into(), json!(effort));
        }
    }
    Value::Object(body)
}

fn build_responses_body(request: &CompletionRequest, scope: Option<&str>, cancel: &CancelToken) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("model".into(), json!(request.model));
    let mut prefix = transcript::all_system_text(&request.items);
    if !request.responses_developer_prefix
        && let Some(system) = prefix.take()
    {
        body.insert("instructions".into(), Value::String(system));
    }
    let mut input = convert::responses_input_with(&request.items, request.input_type, prefix, scope, cancel);
    let mut tools = convert::responses_tools(&request.tools);
    if scope.is_some() {
        persistent::configure(request, &mut body, &mut input, &mut tools);
    } else if let Some(effort) = effort_text(request) {
        body.insert(
            "reasoning".into(),
            json!({"effort": responses_wire_effort(effort), "summary": "auto"}),
        );
    }
    body.insert("input".into(), Value::Array(input));
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    body.insert("parallel_tool_calls".into(), json!(request.parallel_tool_calls));
    body.insert("store".into(), json!(false));
    body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    body.insert("stream".into(), json!(true));
    if let Some(key) = request
        .prompt_cache_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        body.insert("prompt_cache_key".into(), json!(key));
    }
    if let Some(limit) = request.max_output_tokens {
        body.insert("max_output_tokens".into(), json!(limit));
    }
    Value::Object(body)
}

fn old_anthropic_model(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    [
        "claude-haiku-4-5",
        "claude-sonnet-4-5",
        "claude-opus-4-5",
        "claude-opus-4-1",
        "claude-opus-4-0",
        "claude-sonnet-4-0",
        "claude-3",
    ]
    .iter()
    .any(|prefix| model.starts_with(prefix))
}

fn build_anthropic_body(request: &CompletionRequest) -> Value {
    let mut body = serde_json::Map::new();
    let old = old_anthropic_model(&request.model);
    let max_tokens = request.max_output_tokens.unwrap_or(if old { 64_000 } else { 128_000 });
    body.insert("model".into(), json!(request.model));
    body.insert("max_tokens".into(), json!(max_tokens));
    if let Some(system) = transcript::all_system_text(&request.items) {
        body.insert("system".into(), Value::String(system));
    }
    body.insert(
        "messages".into(),
        Value::Array(convert::anthropic_messages_with(&request.items, request.input_type)),
    );
    if !request.tools.is_empty() {
        body.insert("tools".into(), Value::Array(convert::anthropic_tools(&request.tools)));
        body.insert("cache_control".into(), json!({"type": "ephemeral"}));
        if !request.parallel_tool_calls {
            body.insert(
                "tool_choice".into(),
                json!({"type": "auto", "disable_parallel_tool_use": true}),
            );
        }
    }
    let effort = effort_text(request).unwrap_or("medium");
    let off = matches!(effort, "none" | "off" | "disabled");
    if !old {
        if off {
            body.insert("thinking".into(), json!({"type": "disabled"}));
        } else {
            body.insert("thinking".into(), json!({"type": "adaptive", "display": "summarized"}));
            body.insert("output_config".into(), json!({"effort": effort}));
        }
    }
    body.insert("stream".into(), json!(true));
    Value::Object(body)
}

struct CallState<'a, 'sink> {
    style: ApiStyle,
    sink: &'a mut OutputTrackingSink<'sink>,
    cancel: &'a CancelToken,
    status: Option<u16>,
    retry_after: Option<std::time::Duration>,
    sniffed: usize,
    received: usize,
    raw: Vec<u8>,
    error: Option<ProviderError>,
    decoder: SseDecoder,
    stream: Option<StreamState>,
}

enum StreamState {
    Chat(chat::ChatState),
    Responses(responses::ResponsesState),
    Anthropic(anthropic::AnthropicState),
}

impl StreamState {
    fn new(style: ApiStyle, persistent: bool) -> Self {
        match style {
            ApiStyle::Chat => Self::Chat(chat::ChatState::new()),
            ApiStyle::Responses => Self::Responses(responses::ResponsesState::for_request(persistent)),
            ApiStyle::Anthropic => Self::Anthropic(anthropic::AnthropicState::new()),
        }
    }

    fn is_done(&self) -> bool {
        match self {
            Self::Chat(state) => state.is_done(),
            Self::Responses(state) => state.is_done(),
            Self::Anthropic(state) => state.is_done(),
        }
    }

    fn handle(&mut self, event: &SseEvent, sink: &mut dyn StreamSink) -> Result<(), ProviderError> {
        match self {
            Self::Chat(state) => state.handle(event, sink),
            Self::Responses(state) => state.handle(event, sink),
            Self::Anthropic(state) => state.handle(event, sink),
        }
    }

    fn finish(self) -> Result<Completion, ProviderError> {
        match self {
            Self::Chat(state) => state.finish(),
            Self::Responses(state) => state.finish(),
            Self::Anthropic(state) => state.finish(),
        }
    }
}

impl CallState<'_, '_> {
    fn finish_success(&mut self) -> Result<Completion, ProviderError> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        if let Some(stream) = self.stream.take() {
            // Only a blank line dispatches an SSE event. EOF never turns an
            // unfinished event into a terminal marker or a tool call.
            return stream.finish();
        }
        if matches!(self.style, ApiStyle::Responses | ApiStyle::Anthropic)
            && self.status == Some(200)
            && self.raw.trim_ascii().is_empty()
        {
            return Err(ProviderError::new(
                ProviderErrorKind::Truncated,
                format!("the {:?} body was empty", self.style),
            )
            .retryable());
        }
        if self.raw.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the provider returned an empty response",
            ));
        }
        let raw = std::mem::take(&mut self.raw);
        parse_complete_json(self.style, &raw, &mut *self.sink)
    }
}

impl ResponseSink for CallState<'_, '_> {
    fn idle_since(&self) -> Option<Instant> {
        self.sink.progress
    }

    fn on_head(&mut self, status: u16, headers: &[(String, String)]) -> Result<(), HttpError> {
        require_full_response(status)?;
        self.status = Some(status);
        self.retry_after = error::retry_after(headers);
        if (200..300).contains(&status) {
            // Start at headers, including for gateways that omit the SSE content type.
            // Only decoded model output renews this; comments and in_progress do not.
            if self.style == ApiStyle::Responses {
                self.sink.progress = Some(Instant::now());
            }
            let is_sse = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .is_some_and(|(_, value)| {
                    value
                        .split(';')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .eq_ignore_ascii_case("text/event-stream")
                });
            if is_sse {
                self.stream = Some(StreamState::new(self.style, self.sink.persistent));
            }
        }
        Ok(())
    }

    fn on_data(&mut self, data: &[u8]) -> Result<(), HttpError> {
        if self.cancel.is_cancelled() {
            return Err(HttpError::cancelled());
        }
        let Some(status) = self.status else {
            return Err(HttpError::new(
                HttpErrorKind::Sink,
                "response data arrived before its headers",
            ));
        };
        if !(200..300).contains(&status) {
            if !extend_limited(&mut self.raw, data, barehand_http::MAX_ERROR_BODY) {
                return Err(HttpError::new(HttpErrorKind::Sink, "provider error body exceeds 1 MiB"));
            }
            return Ok(());
        }
        if self.error.is_some() {
            return Err(HttpError::new(HttpErrorKind::Sink, "provider response rejected"));
        }
        self.received = self.received.saturating_add(data.len());
        if self.received > 64 * 1024 * 1024 {
            self.error = Some(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the provider's response exceeds 64 MiB",
            ));
            return Err(HttpError::new(HttpErrorKind::Sink, "provider response exceeds 64 MiB"));
        }
        if self.stream.is_some() {
            self.decode(data);
        } else {
            // Sniff the accumulated prefix, not just this packet: even `data:` may arrive one
            // byte at a time. Feed the prefix exactly once when the stream is recognized.
            if !extend_limited(&mut self.raw, data, 16 * 1024 * 1024) {
                self.error = Some(ProviderError::new(
                    ProviderErrorKind::MalformedResponse,
                    "the provider's non-streaming response is larger than 16 MiB",
                ));
            } else {
                // Skip leading whitespace incrementally as well, so a long fragmented prefix
                // cannot force quadratic rescanning before the first field arrives.
                if self.sniffed == 0 && self.raw.starts_with(&[0xef, 0xbb, 0xbf]) {
                    self.sniffed = 3;
                }
                while self.sniffed < self.raw.len() && self.raw[self.sniffed].is_ascii_whitespace() {
                    self.sniffed += 1;
                }
                if body_starts_sse(&self.raw[self.sniffed..]) {
                    self.stream = Some(StreamState::new(self.style, self.sink.persistent));
                    let prefix = std::mem::take(&mut self.raw);
                    // Feed the same field start the sniffer recognized. Passing the leading
                    // spaces through would turn the first data/event field into an unknown one.
                    self.decode(&prefix[self.sniffed..]);
                }
            }
        }
        if self.error.is_some() {
            return Err(HttpError::new(HttpErrorKind::Sink, "provider response rejected"));
        }
        if self.cancel.is_cancelled() {
            return Err(HttpError::cancelled());
        }
        if self.stream.as_ref().is_some_and(StreamState::is_done) {
            // The protocol marker, not TCP EOF, completes the call. Stop a peer that keeps the
            // connection open, and let WinHTTP close/cancel safely through its request guard.
            return Err(HttpError::new(HttpErrorKind::Sink, "provider response complete"));
        }
        Ok(())
    }
}

impl CallState<'_, '_> {
    fn decode(&mut self, data: &[u8]) {
        // Deliver in order instead of collecting an entire packet first: a later framing
        // error must neither hide earlier output nor override a protocol completion marker.
        let stream = self.stream.as_mut().expect("SSE state initialized before decoding");
        if stream.is_done() {
            return;
        }
        self.sink.decode.arrival = Some(Instant::now());
        let result = self.decoder.push_with(data, |event| {
            if self.cancel.is_cancelled() {
                return false;
            }
            if let Err(error) = stream.handle(&event, self.sink) {
                self.error = Some(error);
                return false;
            }
            !self.cancel.is_cancelled() && !stream.is_done()
        });
        if let Err(message) = result {
            self.error = Some(ProviderError::new(ProviderErrorKind::MalformedResponse, message));
        }
    }
}

/// Whether the first bytes are SSE, even when the service omits its Content-Type.
fn body_starts_sse(data: &[u8]) -> bool {
    let body = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data);
    let body = body.trim_ascii_start();
    [b"event:".as_slice(), b"data:", b"id:", b"retry:", b":"]
        .iter()
        .any(|prefix| body.starts_with(prefix))
}

/// Append at most `limit` bytes; returns false when the limit was exceeded.
fn extend_limited(buffer: &mut Vec<u8>, data: &[u8], limit: usize) -> bool {
    if buffer.len() >= limit {
        return data.is_empty();
    }
    let room = limit - buffer.len();
    if data.len() > room {
        buffer.extend_from_slice(&data[..room]);
        false
    } else {
        buffer.extend_from_slice(data);
        true
    }
}

/// Gateways can report failure in the SSE event name, the JSON discriminator
/// or the envelope. Never mistake one of these for an ignorable extension.
fn event_json(style: ApiStyle, event: Option<&str>, data: &str) -> Result<Option<Value>, ProviderError> {
    let value = match decode_event(style, data) {
        Err(_) if style == ApiStyle::Anthropic && event == Some("error") => {
            return Err(stream_error(style, event, &serde_json::json!({"error":data})));
        }
        result => result?,
    };
    check_event_error(style, event, &value)?;
    // Non-object JSON keep-alives have no event semantics, even with an SSE event name.
    Ok(value.is_object().then_some(value))
}

fn decode_event(style: ApiStyle, data: &str) -> Result<Value, ProviderError> {
    serde_json::from_str(data).map_err(|_| {
        let protocol = match style {
            ApiStyle::Chat => "Chat Completions",
            ApiStyle::Responses => "Responses",
            ApiStyle::Anthropic => "Anthropic",
        };
        ProviderError::unreadable(format!(
            "the {protocol} stream carried invalid JSON: {}",
            error::sanitize(data, 200)
        ))
    })
}

fn check_event_error(style: ApiStyle, event: Option<&str>, value: &Value) -> Result<(), ProviderError> {
    if event == Some("error")
        || value.get("type").and_then(Value::as_str) == Some("error")
        || value.get("error").is_some_and(|v| !v.is_null())
    {
        return Err(stream_error(style, Some("error"), value));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_sse_body_is_recognised_without_an_event_stream_header() {
        assert!(body_starts_sse(
            b"event: response.created\ndata: {\"type\":\"response.created\"}\n\n"
        ));
        assert!(body_starts_sse(b"\n data: {\"type\":\"response.created\"}\n\n"));
        assert!(!body_starts_sse(br#"{"id":"response_1"}"#));
    }

    #[test]
    fn tool_arguments_keep_their_buffer_and_generated_ids_distinguish_rounds() {
        let text = format!(" \r\n{{\"value\":\"{}\"}} \t", "x".repeat(1_000_000));
        let ptr = text.as_ptr();
        let arguments = tool_arguments(text);
        assert_eq!(arguments.as_ptr(), ptr);
        assert_eq!(arguments.len(), 1_000_012);
        assert_eq!(tool_arguments(" \n".into()), "{}");
        let ids: std::collections::HashSet<_> = (0..1_000).map(|_| fallback_call_id()).collect();
        assert_eq!(ids.len(), 1_000);
    }

    #[test]
    fn the_shell_tool_schema_requires_a_description_and_has_no_timeout() {
        let tool = ToolSpec::shell(2379);
        assert_eq!(
            tool.description,
            "Run a PS script in cwd and receive its output. Note: In your script, save output to a file, then strip credentials and noise before printing to stdout; keep tool output ≤ 2379 tokens unless more is strictly necessary."
        );
        assert_eq!(tool.parameters["required"], json!(["command", "description"]));
        assert_eq!(tool.parameters["properties"]["description"]["type"], "string");
        assert_eq!(tool.parameters["properties"]["command"]["type"], "string");
        assert_eq!(
            tool.parameters["properties"]["command"]["description"],
            "The PS script to run"
        );
        assert_eq!(
            tool.parameters["properties"]["description"]["description"],
            "One-line precis of the script's intent"
        );
        assert!(tool.parameters["properties"].get("timeout_s").is_none());
    }

    struct KeepaliveTransport {
        request: std::sync::Mutex<Option<HttpRequest>>,
    }

    impl Transport for KeepaliveTransport {
        fn send(
            &self,
            request: &HttpRequest,
            _cancel: &CancelToken,
            sink: &mut dyn ResponseSink,
        ) -> Result<(), HttpError> {
            self.request.lock().expect("request lock").replace(request.clone());
            sink.on_head(200, &[])?;
            sink.on_data(br#"{"usage":{"input_tokens":0,"cache_read_input_tokens":4000,"cache_creation_input_tokens":0,"output_tokens":0}}"#)?;
            sink.on_end()
        }
    }

    #[test]
    fn an_anthropic_keepalive_reuses_the_prompt_and_asks_for_no_reply() {
        let mut request = CompletionRequest::new(
            ApiStyle::Anthropic,
            "https://api.anthropic.test/v1",
            "claude-opus-5-5",
            vec![transcript::user_message("hello", &[])],
        );
        request.api_key = Some("secret".into());
        request.tools = vec![ToolSpec::shell(barehand_core::config::DEFAULT_TOOL_OUTPUT_SUGGESTION)];
        let transport = KeepaliveTransport {
            request: std::sync::Mutex::new(None),
        };
        let usage = keepalive(&transport, &request, &CancelToken::new()).expect("keepalive");
        assert_eq!(usage.input_tokens, 4000);
        assert_eq!(usage.cached_tokens, 4000);
        let sent = transport.request.lock().unwrap().clone().expect("request");
        let body: Value = serde_json::from_slice(sent.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["max_tokens"], 0);
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
        assert!(sent.headers.iter().any(|(name, _)| name == "x-api-key"));
    }

    #[test]
    fn wire_builders_choose_the_right_endpoints_and_auth_headers() {
        let mut request = CompletionRequest::new(
            ApiStyle::Anthropic,
            "https://api.anthropic.com/v1/",
            "claude-opus-5-5",
            vec![transcript::user_message("hi", &[])],
        );
        request.api_key = Some("secret".into());
        let wire = build_wire(&request).unwrap();
        assert!(wire.url.ends_with("/v1/messages"));
        assert!(wire.headers.iter().any(|(n, v)| n == "x-api-key" && v == "secret"));
        assert!(wire.headers.iter().any(|(n, _)| n == "anthropic-version"));
        let body: Value = serde_json::from_slice(&wire.body).unwrap();
        assert_eq!(body["max_tokens"], 128000);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "medium");

        let mut chat = CompletionRequest::new(
            ApiStyle::Chat,
            "https://api.openai.com/v1",
            "gpt-6.1-sol",
            vec![transcript::user_message("hi", &[])],
        );
        chat.api_key = Some("k".into());
        let wire = build_wire(&chat).unwrap();
        assert!(wire.url.ends_with("/chat/completions"));
        assert!(
            wire.headers
                .iter()
                .any(|(n, v)| n == "Authorization" && v == "Bearer k")
        );
    }

    #[test]
    fn a_request_url_override_replaces_the_style_endpoint() {
        let mut request = CompletionRequest::new(
            ApiStyle::Anthropic,
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/anthropic/models/claude",
            "claude",
            vec![transcript::user_message("hi", &[])],
        );
        request.url = Some(
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/anthropic/models/claude:streamRawPredict"
                .to_owned(),
        );
        request.extra_headers = vec![("Authorization".into(), "Bearer tok".into())];
        let wire = build_wire(&request).unwrap();
        assert_eq!(
            wire.url,
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/anthropic/models/claude:streamRawPredict"
        );
        assert!(wire.url.ends_with(":streamRawPredict"));
        assert!(
            wire.headers
                .iter()
                .any(|(n, v)| n == "Authorization" && v == "Bearer tok")
        );
        assert!(!wire.headers.iter().any(|(n, _)| n == "x-api-key"));
    }

    #[test]
    fn enabled_azure_and_bedrock_connections_match_their_wire_routes() {
        let cases = [
            (
                "bedrock",
                "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1/messages",
                true,
            ),
            (
                "bedrock-openai",
                "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1/chat/completions",
                false,
            ),
            (
                "azure-openai",
                "https://contoso-ai.openai.azure.com/openai/v1/responses",
                false,
            ),
            (
                "azure-claude",
                "https://contoso-ai.services.ai.azure.com/anthropic/v1/messages",
                true,
            ),
        ];
        for (id, expected_url, anthropic) in cases {
            let def = barehand_core::models::service(id).expect("provider exists");
            let base = match id {
                "azure-openai" => "https://contoso-ai.openai.azure.com/openai/v1",
                "azure-claude" => "https://contoso-ai.services.ai.azure.com/anthropic/v1",
                _ => def.base(None),
            };
            let model = def.default_model(None).unwrap_or_else(|| match id {
                "azure-openai" => "prod-gpt".to_owned(),
                _ => "claude-opus-5-5".to_owned(),
            });
            let mut request = CompletionRequest::new(def.style(None), base, model, vec![]);
            request.api_key = Some("k".into());
            let wire = build_wire(&request).unwrap();
            assert_eq!(wire.url, expected_url, "{id}");
            if anthropic {
                assert!(
                    wire.headers
                        .iter()
                        .any(|(name, value)| name == "x-api-key" && value == "k"),
                    "{id} should use x-api-key"
                );
            } else {
                assert!(
                    wire.headers
                        .iter()
                        .any(|(name, value)| { name == "Authorization" && value == "Bearer k" }),
                    "{id} should use a bearer token"
                );
            }
        }
    }

    #[test]
    fn extra_body_fields_merge_over_the_dialect_body() {
        let mut chat = CompletionRequest::new(
            ApiStyle::Chat,
            "https://openrouter.ai/api/v1",
            "x",
            vec![transcript::user_message("hi", &[])],
        );
        chat.extra_body = vec![
            ("temperature".into(), json!(0.3)),
            ("top_p".into(), json!(0.9)),
            // A nested object merges into the dialect's own object instead of replacing it.
            ("reasoning".into(), json!({"summary": "auto"})),
            // Empty keys are ignored.
            ("  ".into(), json!(true)),
        ];
        let body: Value = serde_json::from_slice(&build_wire(&chat).unwrap().body).unwrap();
        assert_eq!(body["model"], "x");
        assert_eq!(body["temperature"], 0.3);
        assert_eq!(body["top_p"], 0.9);
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert_eq!(body["stream"], true);

        // Anthropic keeps its required fields while gaining the extras.
        let mut anthropic = CompletionRequest::new(
            ApiStyle::Anthropic,
            "https://api.anthropic.com/v1",
            "claude-opus-5-5",
            vec![transcript::user_message("hi", &[])],
        );
        anthropic.extra_body = vec![("metadata".into(), json!({"user_id": "u1"}))];
        let body: Value = serde_json::from_slice(&build_wire(&anthropic).unwrap().body).unwrap();
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["metadata"]["user_id"], "u1");
    }

    #[test]
    fn effort_maps_to_each_provider_dialect() {
        let mut chat = CompletionRequest::new(
            ApiStyle::Chat,
            "https://openrouter.ai/api/v1",
            "x",
            vec![transcript::user_message("hi", &[])],
        );
        chat.effort = Some("high".into());
        let body: Value = serde_json::from_slice(&build_wire(&chat).unwrap().body).unwrap();
        assert_eq!(body["reasoning"]["effort"], "high");

        let mut deepseek = CompletionRequest::new(
            ApiStyle::Chat,
            "https://api.deepseek.com/v1",
            "deepseek-v4.1-flash",
            vec![transcript::user_message("hi", &[])],
        );
        deepseek.effort = Some("max".into());
        let body: Value = serde_json::from_slice(&build_wire(&deepseek).unwrap().body).unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");

        let mut responses = CompletionRequest::new(
            ApiStyle::Responses,
            "https://api.openai.com/v1",
            "gpt-6.1-sol",
            vec![transcript::user_message("hi", &[])],
        );
        responses.effort = Some("high".into());
        let body: Value = serde_json::from_slice(&build_wire(&responses).unwrap().body).unwrap();
        assert_eq!(body["reasoning"]["effort"], "high");

        let mut anthropic = CompletionRequest::new(
            ApiStyle::Anthropic,
            "https://api.anthropic.com/v1",
            "claude-opus-5-5",
            vec![transcript::user_message("hi", &[])],
        );
        anthropic.effort = Some("none".into());
        let body: Value = serde_json::from_slice(&build_wire(&anthropic).unwrap().body).unwrap();
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn native_persistent_is_identical_on_auth_and_custom_responses() {
        for base_url in ["https://chatgpt.com/backend-api/codex", "https://relay.example/v1"] {
            let mut responses = CompletionRequest::new(
                ApiStyle::Responses,
                base_url,
                "gpt-6.3-astra",
                vec![transcript::user_message("hi", &[])],
            );
            responses.effort = Some("persistent".into());
            responses.extra_body = vec![
                ("model".into(), json!("other")),
                ("reasoning".into(), json!({"effort":"low"})),
                ("previous_response_id".into(), json!("other-session")),
                ("metadata".into(), json!({"label":"ok"})),
            ];
            let body: Value = serde_json::from_slice(&build_wire(&responses).unwrap().body).unwrap();
            assert_eq!(body["model"], responses.model);
            assert_eq!(body["metadata"]["label"], "ok");
            assert!(body.get("previous_response_id").is_none());
            assert_eq!(body["reasoning"]["experimental"]["persistent"]["deadline"], "24h");
            assert!(body["reasoning"].get("effort").is_none());
            assert_eq!(body["tools"][0], json!({"type":"clock"}));
            assert_eq!(body["tools"][1]["name"], "sleep");
            assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
            assert_eq!(body["store"], false);
            assert!(body.get("experimental").is_none());
        }

        // `ultra` is not a Responses wire level; Codex maps it to `max`.
        let mut ultra = CompletionRequest::new(
            ApiStyle::Responses,
            "https://api.openai.com/v1",
            "gpt-6.3-astra",
            vec![transcript::user_message("hi", &[])],
        );
        ultra.effort = Some("ultra".into());
        let body: Value = serde_json::from_slice(&build_wire(&ultra).unwrap().body).unwrap();
        assert_eq!(body["reasoning"]["effort"], "max");
        assert_eq!(body["reasoning"]["summary"], "auto");

        // `off` stays the Responses spelling of `none`.
        let mut off = CompletionRequest::new(
            ApiStyle::Responses,
            "https://api.openai.com/v1",
            "gpt-6.3-astra",
            vec![transcript::user_message("hi", &[])],
        );
        off.effort = Some("off".into());
        let body: Value = serde_json::from_slice(&build_wire(&off).unwrap().body).unwrap();
        assert_eq!(body["reasoning"]["effort"], "none");
    }

    #[test]
    fn a_text_only_model_omits_image_and_audio_parts_from_the_wire_only() {
        let url = "data:image/png;base64,AAAA";
        let audio = transcript::audio_part("data:audio/wav;base64,QUJD", "wav", "clip.wav", None);
        let items = vec![transcript::user_message_with_audio(
            "look",
            &[(url.into(), "high".into())],
            &[audio],
        )];
        // Full keeps both native parts.
        let mut full = CompletionRequest::new(ApiStyle::Chat, "https://api.openai.com/v1", "m", items.clone());
        full.input_type = InputType::Full;
        let body: Value = serde_json::from_slice(&build_wire(&full).unwrap().body).unwrap();
        assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 3);
        // Text-only: only the text part is sent; the transcript items are untouched.
        let mut text = CompletionRequest::new(ApiStyle::Chat, "https://api.openai.com/v1", "m", items.clone());
        text.input_type = InputType::Text;
        let body: Value = serde_json::from_slice(&build_wire(&text).unwrap().body).unwrap();
        assert_eq!(body["messages"][0]["content"], "look");
        assert_eq!(items[0]["content"].as_array().unwrap().len(), 3);
        // TextImages keeps the image but drops audio on the wire.
        let mut images = CompletionRequest::new(ApiStyle::Responses, "https://api.openai.com/v1", "m", items.clone());
        images.input_type = InputType::TextImages;
        let body: Value = serde_json::from_slice(&build_wire(&images).unwrap().body).unwrap();
        let parts = body["input"][0]["content"].as_array().unwrap();
        assert!(parts.iter().any(|part| part["type"] == "input_image"));
        assert!(!parts.iter().any(|part| part["type"] == "input_audio"));
        // The default request matches TurnConfig's default tier (TextImages: images yes,
        // native audio no), so a connection that never sets `input_type` keeps sending images.
        let request = CompletionRequest::new(ApiStyle::Chat, "https://api.openai.com/v1", "m", items);
        assert!(request.input_type.supports_image());
        assert!(!request.input_type.supports_audio());
    }

    #[test]
    fn responses_moves_only_the_fixed_prompt_and_never_mutates_history() {
        let items = vec![
            transcript::system_message("be exact"),
            transcript::user_message("hi", &[]),
            transcript::developer_note("status"),
        ];
        let mut request = CompletionRequest::new(ApiStyle::Responses, "https://api.openai.com/v1", "m", items.clone());
        let mut expected = build_responses_body(&request, None, &CancelToken::new());
        assert_eq!(expected["instructions"], "be exact");
        assert_eq!(expected["input"].as_array().unwrap().len(), 2);
        assert_eq!(expected["store"], false);
        expected.as_object_mut().unwrap().remove("instructions");
        expected["input"]
            .as_array_mut()
            .unwrap()
            .insert(0, transcript::developer_note("be exact"));
        request.responses_developer_prefix = true;
        for _ in 0..2 {
            let body: Value = serde_json::from_slice(&build_wire(&request).unwrap().body).unwrap();
            assert_eq!(body, expected);
            assert_eq!(request.items, items);
        }
    }

    #[test]
    fn wire_options_follow_the_effective_host_not_the_path_or_query() {
        let mut request = chat_request();
        request.base_url = "https://example.test/openrouter.ai/v1/?target=api.deepseek.com".into();
        request.effort = Some("high".into());
        request
            .tools
            .push(ToolSpec::shell(barehand_core::config::DEFAULT_TOOL_OUTPUT_SUGGESTION));
        request.parallel_tool_calls = false;
        let wire = build_wire(&request).unwrap();
        assert_eq!(
            wire.url,
            "https://example.test/openrouter.ai/v1/chat/completions?target=api.deepseek.com"
        );
        let body: Value = serde_json::from_slice(&wire.body).unwrap();
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["parallel_tool_calls"], false);
        request.base_url.clear();
        request.url = Some("https://API.DeepSeek.com:443/path".into());
        let body: Value = serde_json::from_slice(&build_wire(&request).unwrap().body).unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
    }

    #[test]
    fn responses_cache_bucket_is_a_uuid_only_on_matching_domains() {
        let mut request = chat_request();
        request.style = ApiStyle::Responses;
        request.prompt_cache_key = Some("0123456789abcdef0123456789abcdef".into());
        for url in [
            "https://chatgpt.com.example/v1",
            "https://notchatgpt.com",
            "https://example.test/chatgpt.com",
        ] {
            request.base_url = url.into();
            assert!(
                !build_wire(&request)
                    .unwrap()
                    .headers
                    .iter()
                    .any(|(name, _)| name == "session_id")
            );
        }
        request.base_url = "https://www.ChatGPT.com:443/backend-api/codex".into();
        let wire = build_wire(&request).unwrap();
        assert!(
            wire.headers
                .iter()
                .any(|(name, value)| { name == "session_id" && value == "01234567-89ab-cdef-0123-456789abcdef" })
        );
    }

    #[test]
    fn empty_base_is_refused_before_any_network_use() {
        let request = CompletionRequest::new(ApiStyle::Chat, "   ", "m", vec![]);
        let err = build_wire(&request).unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::InvalidRequest);
    }
    struct ChunkTransport<'a> {
        content_type: &'a str,
        chunks: Vec<&'a [u8]>,
        failure: Option<HttpErrorKind>,
    }

    impl Transport for ChunkTransport<'_> {
        fn send(&self, _: &HttpRequest, _: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
            sink.on_head(200, &[("Content-Type".into(), self.content_type.into())])?;
            for bytes in &self.chunks {
                sink.on_data(bytes)?;
            }
            if let Some(kind) = &self.failure {
                return Err(HttpError::new(kind.clone(), "simulated failure"));
            }
            sink.on_end()
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        text: String,
        reasoning: String,
        summary: String,
        tools: usize,
    }
    impl StreamSink for RecordingSink {
        fn on_text(&mut self, text: &str) {
            self.text.push_str(text);
        }
        fn on_reasoning(&mut self, text: &str) {
            self.reasoning.push_str(text);
        }
        fn on_reasoning_summary(&mut self, text: &str, _: usize) {
            self.summary.push_str(text);
        }
        fn on_tool_call(&mut self, _: &str, _: &str) {
            self.tools += 1;
        }
    }

    fn chat_request() -> CompletionRequest {
        CompletionRequest::new(ApiStyle::Chat, "https://provider.test/v1", "model", vec![])
    }

    #[test]
    fn splitting_a_buffered_reply_across_reads_does_not_create_a_decode_interval() {
        let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"ab\"}}]}\n\n";
        let last = b"data: {\"choices\":[{\"delta\":{\"content\":\"cd\"},\"finish_reason\":\"stop\"}],\"usage\":{\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
        let buffered = [first.as_slice(), last.as_slice()].concat();
        for chunks in [vec![buffered.as_slice()], vec![first.as_slice(), last.as_slice()]] {
            let transport = ChunkTransport {
                content_type: "text/event-stream",
                chunks,
                failure: None,
            };
            let done = complete(
                &transport,
                &chat_request(),
                &CancelToken::new(),
                &mut RecordingSink::default(),
            )
            .unwrap();
            assert_eq!(done.text, "abcd");
            assert_eq!(done.usage.output_tokens, 2);
            assert!(done.usage.decode_time.is_zero());
        }
    }

    #[test]
    fn decode_needs_sustained_output_covering_the_metered_tokens() {
        let mut done = chat::ChatState::from_json(
            &json!({"choices":[{"message":{"content":"done"},"finish_reason":"stop"}],
                "usage":{"completion_tokens":960,"completion_tokens_details":{"reasoning_tokens":950}}}),
            &mut RecordingSink::default(),
        )
        .unwrap();
        let mut clock = DecodeClock::default();
        let start = Instant::now();
        for ms in [0, 1, 2, 500, 501] {
            clock.arrival = Some(start + Duration::from_millis(ms));
            clock.output();
            assert!(
                clock
                    .interior
                    .is_none_or(|t| clock.elapsed - t < DecodeClock::RESOLUTION)
            );
        }
        clock.arrival = Some(start + Duration::from_secs(1));
        clock.output();
        assert_eq!(done.usage.reasoning_tokens, 950);
        assert!(clock.duration(&done).is_zero());
        done.usage.reasoning_tokens = 0;
        done.reasoning_summary.push_str("Summary only");
        assert!(clock.duration(&done).is_zero());
        done.reasoning_summary.clear();
        assert_eq!(clock.duration(&done), Duration::from_secs(1));
    }

    #[test]
    fn empty_anthropic_success_is_truncated_even_without_the_sse_header() {
        let mut request = chat_request();
        request.style = ApiStyle::Anthropic;
        for content_type in ["text/event-stream", "application/json"] {
            let transport = ChunkTransport {
                content_type,
                chunks: vec![b" \r\n"],
                failure: None,
            };
            let error = complete(&transport, &request, &CancelToken::new(), &mut RecordingSink::default()).unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::Truncated);
            assert!(error.retryable);
        }
    }

    #[test]
    fn keepalive_rejects_error_envelopes_and_missing_usage_on_http_success() {
        let mut request = chat_request();
        request.style = ApiStyle::Anthropic;
        for (body, kind) in [
            (
                r#"{"error":{"type":"overloaded_error","message":"overloaded"}}"#,
                ProviderErrorKind::Overloaded,
            ),
            (r#"{"usage":null}"#, ProviderErrorKind::MalformedResponse),
        ] {
            let transport = ChunkTransport {
                content_type: "application/json",
                chunks: vec![body.as_bytes()],
                failure: None,
            };
            assert_eq!(
                keepalive(&transport, &request, &CancelToken::new()).unwrap_err().kind,
                kind
            );
        }
    }

    #[test]
    fn reasoning_token_limit_uses_the_model_slug_after_a_vendor_prefix() {
        for (model, field) in [
            ("gpt-5.2", "max_completion_tokens"),
            ("openai/gpt-5.2", "max_completion_tokens"),
            ("vendor/o3@preview", "max_completion_tokens"),
            ("openai/gpt-4.1", "max_tokens"),
        ] {
            let mut request = CompletionRequest::new(ApiStyle::Chat, "https://relay.test/v1", model, vec![]);
            request.max_output_tokens = Some(1024);
            let body: Value = serde_json::from_slice(&build_wire(&request).unwrap().body).unwrap();
            assert_eq!(body[field], 1024, "{model}");
        }
    }

    #[test]
    fn anthropic_maps_parallel_tool_call_policy_to_tool_choice() {
        let mut request = CompletionRequest::new(
            ApiStyle::Anthropic,
            "https://api.anthropic.test/v1",
            "claude-opus-5-5",
            vec![],
        );
        request.tools = vec![ToolSpec::shell(barehand_core::config::DEFAULT_TOOL_OUTPUT_SUGGESTION)];
        request.parallel_tool_calls = false;
        let body: Value = serde_json::from_slice(&build_wire(&request).unwrap().body).unwrap();
        assert_eq!(
            body["tool_choice"],
            json!({"type": "auto", "disable_parallel_tool_use": true})
        );

        request.parallel_tool_calls = true;
        let body: Value = serde_json::from_slice(&build_wire(&request).unwrap().body).unwrap();
        assert!(body.get("tool_choice").is_none());
    }

    #[test]
    fn keepalive_keeps_http_error_status_and_retry_after_when_body_exceeds_cap() {
        struct OversizedError;
        impl Transport for OversizedError {
            fn send(&self, _: &HttpRequest, _: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
                sink.on_head(503, &[("Retry-After".into(), "17".into())])?;
                let chunk = vec![b'x'; 600 * 1024];
                sink.on_data(&chunk)?;
                sink.on_data(&chunk)?;
                sink.on_end()
            }
        }
        let mut request = chat_request();
        request.style = ApiStyle::Anthropic;
        let error = keepalive(&OversizedError, &request, &CancelToken::new()).unwrap_err();
        assert_eq!(error.status, Some(503));
        assert_eq!(error.kind, ProviderErrorKind::Server);
        assert!(error.is_retryable());
        assert_eq!(error.retry_after, Some(std::time::Duration::from_secs(17)));
    }

    #[test]
    fn unsolicited_partial_content_is_rejected_before_any_provider_callback() {
        struct Partial;
        impl Transport for Partial {
            fn send(&self, _: &HttpRequest, _: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
                sink.on_head(206, &[("Content-Type".into(), "text/event-stream".into())])?;
                panic!("a partial body must never be consumed");
            }
        }
        let mut sink = RecordingSink::default();
        let error = complete(&Partial, &chat_request(), &CancelToken::new(), &mut sink).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
        assert!(!error.is_retryable() && !error.connection_failure);
        assert!(sink.text.is_empty() && sink.tools == 0);
    }

    #[test]
    fn headerless_sse_is_recognized_at_every_byte_boundary_including_bom() {
        let input = "\u{feff}data: {\"choices\":[{\"delta\":{\"content\":\"héllo 🌍\"}}]}\r\n\r\ndata: [DONE]\r\n\r\n"
            .as_bytes();
        let mut sink = RecordingSink::default();
        let transport = ChunkTransport {
            content_type: "text/plain",
            chunks: input.chunks(1).collect(),
            failure: None,
        };
        let completion = complete(&transport, &chat_request(), &CancelToken::new(), &mut sink).unwrap();
        assert_eq!(completion.text, "héllo 🌍");
        assert_eq!(sink.text, completion.text);
    }

    #[test]
    fn output_disables_retries_for_network_failures_truncation_and_overload() {
        let payloads = [
            b"data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n".as_slice(),
            b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n".as_slice(),
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"shell\",\"arguments\":\"{}\"}}]}}]}\n\n".as_slice(),
        ];
        for payload in payloads {
            for failure in [None, Some(HttpErrorKind::Network)] {
                let transport = ChunkTransport {
                    content_type: "text/event-stream",
                    chunks: vec![payload],
                    failure,
                };
                let error = complete(
                    &transport,
                    &chat_request(),
                    &CancelToken::new(),
                    &mut RecordingSink::default(),
                )
                .unwrap_err();
                assert!(!error.is_retryable(), "{error:?}");
                assert!(!error.connection_failure);
            }
            let transport = ChunkTransport {
                content_type: "text/event-stream",
                chunks: vec![
                    payload,
                    b"data: {\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n",
                ],
                failure: None,
            };
            let error = complete(
                &transport,
                &chat_request(),
                &CancelToken::new(),
                &mut RecordingSink::default(),
            )
            .unwrap_err();
            assert!(!error.is_retryable(), "{error:?}");
        }
        let transport = ChunkTransport {
            content_type: "text/event-stream",
            chunks: vec![b"data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"summary\"}\n\n"],
            failure: Some(HttpErrorKind::Network),
        };
        let mut request = chat_request();
        request.style = ApiStyle::Responses;
        let mut sink = RecordingSink::default();
        let error = complete(&transport, &request, &CancelToken::new(), &mut sink).unwrap_err();
        assert_eq!(sink.summary, "summary");
        assert!(!error.is_retryable());
    }

    #[test]
    fn network_and_overload_before_output_remain_retryable() {
        let transport = ChunkTransport {
            content_type: "text/event-stream",
            chunks: vec![],
            failure: Some(HttpErrorKind::Network),
        };
        let error = complete(
            &transport,
            &chat_request(),
            &CancelToken::new(),
            &mut RecordingSink::default(),
        )
        .unwrap_err();
        assert!(error.is_retryable());
        assert!(error.connection_failure);
        let transport = ChunkTransport {
            content_type: "text/event-stream",
            chunks: vec![b"data: {\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n"],
            failure: None,
        };
        let error = complete(
            &transport,
            &chat_request(),
            &CancelToken::new(),
            &mut RecordingSink::default(),
        )
        .unwrap_err();
        assert!(error.is_retryable());
        assert_eq!(error.kind, ProviderErrorKind::Overloaded);
    }

    #[test]
    fn fatal_sse_parse_errors_stop_consuming_the_response_immediately() {
        let transport = ChunkTransport {
            content_type: "text/event-stream",
            chunks: vec![b"data: not JSON\n\n", b"data: [DONE]\n\n"],
            failure: None,
        };
        let error = complete(
            &transport,
            &chat_request(),
            &CancelToken::new(),
            &mut RecordingSink::default(),
        )
        .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
        assert!(error.message.contains("invalid JSON"));
        let mut keepalive = KeepaliveSink::default();
        assert!(keepalive.on_data(&vec![b'x'; 1024 * 1024 + 1]).is_err());
        assert_eq!(keepalive.body.len(), 1024 * 1024);
    }

    #[test]
    fn heartbeats_and_broken_usage_do_not_erase_a_real_reply() {
        let cases = [
            (
                ApiStyle::Chat,
                "data: {\"choices\":[null]}\n\ndata: {\"choices\":[{\"delta\":null}]}\n\ndata: {\"choices\":[{\"message\":false,\"delta\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":25,\"completion_tokens\":\"wrong\",\"prompt_tokens_details\":7}}\n\ndata: [DONE]\n\n",
            ),
            (
                ApiStyle::Responses,
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":\"ok\"}],\"usage\":{\"input_tokens\":25,\"output_tokens\":false,\"input_tokens_details\":[]}}}\n\n",
            ),
            (
                ApiStyle::Anthropic,
                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25}}}\n\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\ndata: {\"type\":\"message_delta\",\"usage\":3}\n\ndata: {\"type\":\"message_stop\"}\n\n",
            ),
        ];
        for (style, events) in cases {
            let transport = ChunkTransport {
                content_type: "text/event-stream",
                chunks: vec![
                    b"event: message_stop\ndata: null\n\nevent: response.completed\ndata: []\n\ndata: 1\n\n",
                    events.as_bytes(),
                ],
                failure: None,
            };
            let mut req = chat_request();
            req.style = style;
            let out = complete(&transport, &req, &CancelToken::new(), &mut RecordingSink::default()).unwrap();
            assert_eq!(out.text, "ok", "{style:?}");
            assert_eq!(
                (out.usage.input_tokens, out.usage.output_tokens, out.usage.cached_tokens),
                (25, 0, 0)
            );
        }
    }

    #[test]
    fn unreadable_replies_never_release_partial_content_or_repeat_visible_output() {
        for (style, sse, body) in [
            (ApiStyle::Chat, false, r#"{"choices": "wrong"}"#),
            (
                ApiStyle::Responses,
                false,
                r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"first"},7]}]}"#,
            ),
            (
                ApiStyle::Responses,
                true,
                "data: {\"type\":\"response.completed\",\"response\":\"bad\"}\n\n",
            ),
            (
                ApiStyle::Responses,
                true,
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[null]}}\n\n",
            ),
            (
                ApiStyle::Anthropic,
                true,
                "data: {\"type\":\"message_start\",\"message\":null}\n\n",
            ),
            (
                ApiStyle::Anthropic,
                false,
                r#"{"stop_reason":"end_turn","content":null}"#,
            ),
            (
                ApiStyle::Chat,
                true,
                "data: {\"choices\":[{\"delta\":{\"content\":\"shown\"}}]}\n\ndata: bad\n\n",
            ),
        ] {
            let transport = ChunkTransport {
                content_type: if sse { "text/event-stream" } else { "application/json" },
                chunks: vec![body.as_bytes()],
                failure: None,
            };
            let mut req = chat_request();
            req.style = style;
            let mut sink = RecordingSink::default();
            let error = complete(&transport, &req, &CancelToken::new(), &mut sink).unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::MalformedResponse, "{body}");
            let shown = body.contains("shown");
            assert_eq!(sink.text, if shown { "shown" } else { "" });
            assert_eq!(error.retryable, !shown, "{body}");
        }
    }

    #[test]
    fn unfinished_json_fallbacks_are_retryable_and_never_emit_partial_output() {
        // A gateway that ignores `stream` must still answer with a finished object. An unfinished
        // one is retried rather than kept, and nothing from it reaches the sink.
        let cases = [
            (
                ApiStyle::Chat,
                br#"{"choices":[{"message":{"content":"partial"}}]}"#.as_slice(),
            ),
            (
                ApiStyle::Responses,
                br#"{"status":"in_progress","output":[{"type":"message","content":[{"type":"output_text","text":"partial"}]}]}"#
                    .as_slice(),
            ),
            (
                ApiStyle::Anthropic,
                br#"{"content":[{"type":"text","text":"partial"}],"stop_reason":null}"#.as_slice(),
            ),
        ];
        for (style, body) in cases {
            let transport = ChunkTransport {
                content_type: "application/json",
                chunks: vec![body],
                failure: None,
            };
            let mut request = chat_request();
            request.style = style;
            let mut sink = RecordingSink::default();
            let error = complete(&transport, &request, &CancelToken::new(), &mut sink).unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::Truncated, "{style:?}");
            assert!(error.is_retryable(), "{style:?}");
            assert!(sink.text.is_empty(), "{style:?}");
            assert_eq!(sink.tools, 0, "{style:?}");
        }
    }

    #[test]
    fn protocol_terminators_complete_without_waiting_for_tcp_eof() {
        let cases = [
            (ApiStyle::Chat, b"data: [DONE]\n\n".as_slice()),
            (ApiStyle::Anthropic, b"data: {\"type\":\"message_stop\"}\n\n".as_slice()),
            (
                ApiStyle::Responses,
                b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n"
                    .as_slice(),
            ),
        ];
        for (style, end) in cases {
            let transport = ChunkTransport {
                content_type: "text/event-stream",
                chunks: vec![end],
                failure: Some(HttpErrorKind::Timeout),
            };
            let mut request = chat_request();
            request.style = style;
            complete(&transport, &request, &CancelToken::new(), &mut RecordingSink::default()).unwrap();
        }
    }

    #[test]
    fn terminal_marker_stops_trailing_model_output_in_the_same_packet() {
        let transport = ChunkTransport {
            content_type: "text/event-stream",
            chunks: vec![b"data: [DONE]\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"unexpected\"}}]}\n\n"],
            failure: None,
        };
        let mut sink = RecordingSink::default();
        let completion = complete(&transport, &chat_request(), &CancelToken::new(), &mut sink).unwrap();
        assert!(sink.text.is_empty());
        assert!(completion.text.is_empty());
    }
    #[test]
    fn keepalive_overrides_generation_extras_before_the_only_serialization() {
        let mut request = CompletionRequest::new(ApiStyle::Anthropic, "https://provider.test/v1", "model", vec![]);
        request.extra_body = vec![("max_tokens".into(), json!(999)), ("stream".into(), json!(true))];
        let wire = build_wire_options(&request, true).unwrap();
        let body: Value = serde_json::from_slice(&wire.body).unwrap();
        assert_eq!(body["max_tokens"], 0);
        assert_eq!(body["stream"], false);
        assert!(
            wire.headers
                .iter()
                .any(|(name, value)| name == "Accept" && value == "application/json")
        );
    }

    #[test]
    fn completion_is_independent_of_invalid_trailing_bytes_packetization() {
        let cases = [
            (ApiStyle::Chat, b"data: [DONE]\n\n".as_slice()),
            (ApiStyle::Anthropic, b"data: {\"type\":\"message_stop\"}\n\n".as_slice()),
            (
                ApiStyle::Responses,
                b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n"
                    .as_slice(),
            ),
        ];
        for (style, terminal) in cases {
            let mut input = terminal.to_vec();
            input.extend_from_slice(b"data: \xff\n\n");
            for split in 0..=input.len() {
                let transport = ChunkTransport {
                    content_type: "text/event-stream",
                    chunks: vec![&input[..split], &input[split..]],
                    failure: None,
                };
                let mut request = chat_request();
                request.style = style;
                complete(&transport, &request, &CancelToken::new(), &mut RecordingSink::default())
                    .unwrap_or_else(|error| panic!("{style:?} split {split}: {error}"));
            }
        }
    }

    #[test]
    fn output_before_malformed_framing_is_delivered_once_and_never_retried() {
        let transport = ChunkTransport {
            content_type: "text/event-stream",
            chunks: vec![b"data: {\"choices\":[{\"delta\":{\"content\":\"visible\"}}]}\n\ndata: \xff\n\n"],
            failure: None,
        };
        let mut sink = RecordingSink::default();
        let error = complete(&transport, &chat_request(), &CancelToken::new(), &mut sink).unwrap_err();
        assert_eq!(sink.text, "visible");
        assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
        assert!(!error.is_retryable());
        assert!(!error.connection_failure);
    }

    #[test]
    fn headerless_sse_can_start_with_id_or_retry_fields() {
        for prefix in ["id: stream-1\n", "retry: 1000\n"] {
            let input =
                format!("{prefix}data: {{\"choices\":[{{\"delta\":{{\"content\":\"ok\"}}}}]}}\n\ndata: [DONE]\n\n");
            for split in 0..=input.len() {
                let transport = ChunkTransport {
                    content_type: "text/plain",
                    chunks: vec![&input.as_bytes()[..split], &input.as_bytes()[split..]],
                    failure: None,
                };
                let mut sink = RecordingSink::default();
                let completion = complete(&transport, &chat_request(), &CancelToken::new(), &mut sink).unwrap();
                assert_eq!(completion.text, "ok");
                assert_eq!(sink.text, "ok");
            }
        }
    }

    #[test]
    fn real_winhttp_disconnect_preserves_partial_output_without_retrying_it() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            let len: usize = head
                .lines()
                .find_map(|line| {
                    line.split_once(':')
                        .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                        .map(|(_, value)| value.trim().parse().unwrap())
                })
                .unwrap();
            stream.read_exact(&mut vec![0; len]).unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n").unwrap();
            stream
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n")
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
        });
        let mut sink = RecordingSink::default();
        let request = CompletionRequest::new(ApiStyle::Chat, url, "test", vec![]);
        let error = complete(
            &barehand_http::WinHttpTransport::default(),
            &request,
            &CancelToken::new(),
            &mut sink,
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(sink.text, "partial");
        assert!(!error.retryable);
        assert!(!error.connection_failure);
    }

    #[test]
    fn headerless_bom_and_fragmented_whitespace_are_processed_once() {
        let mut sink = RecordingSink::default();
        let cancel = CancelToken::new();
        let mut state = CallState {
            style: ApiStyle::Chat,
            sink: &mut OutputTrackingSink {
                sink: &mut sink,
                cancel: &cancel,
                emitted: false,
                decode: DecodeClock::default(),
                progress: None,
                persistent: false,
            },
            cancel: &cancel,
            status: Some(200),
            retry_after: None,
            sniffed: 0,
            received: 0,
            raw: vec![],
            error: None,
            decoder: SseDecoder::new(),
            stream: None,
        };
        for byte in [0xef, 0xbb, 0xbf] {
            state.on_data(&[byte]).unwrap();
        }
        for _ in 0..10_000 {
            state.on_data(b" ").unwrap();
            assert_eq!(state.sniffed, state.raw.len());
        }
        assert!(state.on_data(b"\ndata: [DONE]\n\n").is_err());
        assert!(state.finish_success().is_ok());
    }
    #[test]
    fn cancellation_from_output_stops_before_the_next_event_in_the_same_packet() {
        struct StopAfterText {
            cancel: CancelToken,
            text: String,
        }
        impl StreamSink for StopAfterText {
            fn on_text(&mut self, text: &str) {
                self.text.push_str(text);
                self.cancel.cancel();
            }
        }
        let transport = ChunkTransport {
            content_type: "text/event-stream",
            chunks: vec![b"data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"second\"}}]}\n\ndata: [DONE]\n\n"],
            failure: None,
        };
        let cancel = CancelToken::new();
        let mut sink = StopAfterText {
            cancel: cancel.clone(),
            text: String::new(),
        };
        let error = complete(&transport, &chat_request(), &cancel, &mut sink).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Cancelled);
        assert_eq!(sink.text, "first", "buffered events must not leak after cancellation");
        assert!(!error.is_retryable());
    }

    #[test]
    fn headerless_sse_discards_only_the_sniffed_leading_whitespace() {
        let input =
            b"\xef\xbb\xbf \t\r\n  data: {\"choices\":[{\"delta\":{\"content\":\"kept\"}}]}\n\ndata: [DONE]\n\n";
        for split in 0..=input.len() {
            let transport = ChunkTransport {
                content_type: "text/plain",
                chunks: vec![&input[..split], &input[split..]],
                failure: None,
            };
            let mut sink = RecordingSink::default();
            let completion = complete(&transport, &chat_request(), &CancelToken::new(), &mut sink).unwrap();
            assert_eq!(completion.text, "kept", "split {split}");
            assert_eq!(sink.text, "kept", "split {split}");
        }
    }

    #[test]
    fn retryable_stream_errors_keep_the_http_congestion_hint() {
        struct BusyTransport(&'static [u8]);
        impl Transport for BusyTransport {
            fn send(&self, _: &HttpRequest, _: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
                sink.on_head(
                    200,
                    &[
                        ("Content-Type".into(), "text/plain".into()),
                        ("Retry-After".into(), "23".into()),
                    ],
                )?;
                sink.on_data(self.0)?;
                sink.on_end()
            }
        }
        for style in [ApiStyle::Chat, ApiStyle::Anthropic, ApiStyle::Responses] {
            let mut request = chat_request();
            request.style = style;
            for bytes in [
                b"data: {\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n".as_slice(),
                b"event: error\ndata: {\"type\":\"overloaded_error\",\"message\":\"busy\"}\n\ndata: [DONE]\n\n",
                br#"{"error":{"type":"overloaded_error","message":"busy"}}"#,
            ] {
                let error = complete(
                    &BusyTransport(bytes),
                    &request,
                    &CancelToken::new(),
                    &mut RecordingSink::default(),
                )
                .unwrap_err();
                assert_eq!(error.kind, ProviderErrorKind::Overloaded);
                assert!(error.retryable);
                assert_eq!(error.retry_after, Some(std::time::Duration::from_secs(23)));
            }
        }
    }
    #[test]
    fn prepared_attempts_reuse_wire_bytes_with_fresh_response_state() {
        struct ObserveBody {
            expected: usize,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl Transport for ObserveBody {
            fn send(
                &self,
                request: &HttpRequest,
                _: &CancelToken,
                sink: &mut dyn ResponseSink,
            ) -> Result<(), HttpError> {
                let body = request.body.as_ref().unwrap();
                assert_eq!(
                    body.as_ptr() as usize,
                    self.expected,
                    "retry must borrow the same encoded allocation"
                );
                let body: Value = serde_json::from_slice(body).unwrap();
                assert_eq!(body["messages"][0]["content"], "original prompt");
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    // Partial protocol state without visible output must not survive the retry.
                    sink.on_head(200, &[("Content-Type".into(), "text/event-stream".into())])?;
                    sink.on_data(b"data: unfinished")?;
                    return Err(HttpError::new(HttpErrorKind::Connect, "synthetic outage"));
                }
                sink.on_head(200, &[("Content-Type".into(), "text/event-stream".into())])?;
                sink.on_data(b"data: {\"choices\":[{\"delta\":{\"content\":\"once\"}}]}\n\ndata: [DONE]\n\n")
            }
        }
        let cancel = CancelToken::new();
        let mut request = chat_request();
        request.items.push(transcript::user_message("original prompt", &[]));
        let prepared = PreparedCompletion::new(&request, &cancel).unwrap();
        // Prepared owns wire bytes, not a borrowed/rebuilt view of subsequently edited history.
        request.items.clear();
        let transport = ObserveBody {
            expected: prepared.http.body.as_ref().unwrap().as_ptr() as usize,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut sink = RecordingSink::default();
        assert!(
            prepared
                .complete(&transport, &cancel, &mut sink)
                .unwrap_err()
                .is_retryable()
        );
        assert!(sink.text.is_empty());
        let completion = prepared.complete(&transport, &cancel, &mut sink).unwrap();
        assert_eq!(completion.text, "once");
        assert_eq!(sink.text, "once");
        cancel.cancel();
        assert_eq!(
            prepared.complete(&transport, &cancel, &mut sink).unwrap_err().kind,
            ProviderErrorKind::Cancelled
        );
        assert_eq!(transport.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn prepared_keepalive_reuses_bytes_after_source_history_is_moved_back() {
        struct Refresh {
            expected: usize,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl Transport for Refresh {
            fn send(
                &self,
                request: &HttpRequest,
                _: &CancelToken,
                sink: &mut dyn ResponseSink,
            ) -> Result<(), HttpError> {
                let bytes = request.body.as_ref().unwrap();
                assert_eq!(bytes.as_ptr() as usize, self.expected);
                let body: Value = serde_json::from_slice(bytes).unwrap();
                assert_eq!(body["max_tokens"], 0);
                assert_eq!(body["stream"], false);
                assert_eq!(body["messages"][0]["content"][0]["text"], "original prefix");
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                sink.on_head(200, &[])?;
                sink.on_data(br#"{"usage":{"cache_read_input_tokens":2048,"output_tokens":0}}"#)?;
                sink.on_end()
            }
        }
        let cancel = CancelToken::new();
        let mut request = CompletionRequest::new(
            ApiStyle::Anthropic,
            "https://provider.test/v1",
            "m",
            vec![transcript::user_message("original prefix", &[])],
        );
        request.extra_body = vec![("max_tokens".into(), json!(100)), ("stream".into(), json!(true))];
        let prepared = PreparedKeepalive::new(&request, &cancel).unwrap();
        let mut history = std::mem::take(&mut request.items);
        history[0] = transcript::user_message("edited prefix", &[]);
        drop(request);
        let transport = Refresh {
            expected: prepared.0.body.as_ref().unwrap().as_ptr() as usize,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        for _ in 0..3 {
            assert_eq!(prepared.send(&transport, &cancel).unwrap().cached_tokens, 2048);
        }
        cancel.cancel();
        assert_eq!(
            prepared.send(&transport, &cancel).unwrap_err().kind,
            ProviderErrorKind::Cancelled
        );
        assert_eq!(transport.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn pre_cancelled_keepalive_does_not_prepare_or_send() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let transport = KeepaliveTransport {
            request: std::sync::Mutex::new(None),
        };
        // Invalid style/base would fail preparation if cancellation did not take precedence.
        let request = CompletionRequest::new(ApiStyle::Chat, "", "", vec![]);
        assert_eq!(
            keepalive(&transport, &request, &cancel).unwrap_err().kind,
            ProviderErrorKind::Cancelled
        );
        assert!(transport.request.lock().unwrap().is_none());
    }

    #[test]
    fn cancellation_suppresses_later_callbacks_in_one_event_or_json_body() {
        struct StopAfterFirst {
            cancel: CancelToken,
            callbacks: usize,
        }
        impl StreamSink for StopAfterFirst {
            fn on_text(&mut self, _: &str) {
                self.callbacks += 1;
                self.cancel.cancel();
            }
            fn on_reasoning(&mut self, _: &str) {
                self.on_text("");
            }
            fn on_reasoning_summary(&mut self, _: &str, _: usize) {
                self.on_text("");
            }
            fn on_tool_call(&mut self, _: &str, _: &str) {
                self.on_text("");
            }
        }
        let cases = [
            (
                ApiStyle::Chat,
                json!({"choices":[{"message":{"content":[
                {"type":"text","text":"first"}, {"type":"text","text":"second"}],
                "reasoning":"later", "tool_calls":[{"id":"c","function":{"name":"shell","arguments":"{}"}}]},
                "finish_reason":"stop"}]}),
            ),
            (
                ApiStyle::Responses,
                json!({"status":"completed","output":[
                {"type":"message","content":[{"type":"output_text","text":"first"}]},
                {"type":"reasoning","summary":[{"text":"later"}]},
                {"type":"function_call","call_id":"c","name":"shell","arguments":"{}"}]}),
            ),
            (
                ApiStyle::Anthropic,
                json!({"content":[{"type":"text","text":"first"},
                {"type":"thinking","thinking":"later"},
                {"type":"tool_use","id":"c","name":"shell","input":{}}], "stop_reason":"tool_use"}),
            ),
        ];
        for (style, body) in cases {
            let json = body.to_string();
            let event = format!("data: {json}\n\n");
            for streaming in [false, true] {
                // Responses/Anthropic use different streaming event shapes; Chat permits message.
                if streaming && style != ApiStyle::Chat {
                    continue;
                }
                let transport = ChunkTransport {
                    content_type: if streaming {
                        "text/event-stream"
                    } else {
                        "application/json"
                    },
                    chunks: vec![if streaming { event.as_bytes() } else { json.as_bytes() }],
                    failure: None,
                };
                let cancel = CancelToken::new();
                let mut sink = StopAfterFirst {
                    cancel: cancel.clone(),
                    callbacks: 0,
                };
                let mut request = chat_request();
                request.style = style;
                let error = complete(&transport, &request, &cancel, &mut sink).unwrap_err();
                assert_eq!(
                    error.kind,
                    ProviderErrorKind::Cancelled,
                    "{style:?}, streaming={streaming}"
                );
                assert_eq!(sink.callbacks, 1, "{style:?}, streaming={streaming}");
            }
        }
    }
}

#[cfg(test)]
mod congestion_loopback {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    fn receive_request(listener: &TcpListener) -> TcpStream {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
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
        stream.read_exact(&mut vec![0; length]).unwrap();
        stream
    }

    #[test]
    fn responses_heartbeats_cannot_extend_the_winhttp_idle_window() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut stream = receive_request(&listener);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
                .unwrap();
            for _ in 0..30 {
                if stream
                    .write_all(b": ping\n\ndata: {\"type\":\"response.in_progress\"}\n\n")
                    .is_err()
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            // Without the protocol deadline this would be accepted as a success.
            let _ = stream.write_all(b"data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n");
        });
        let mut request = CompletionRequest::new(ApiStyle::Responses, url, "test", vec![]);
        request.timeouts.idle_ms = 1000;
        let error = complete(
            &barehand_http::WinHttpTransport::default(),
            &request,
            &CancelToken::new(),
            &mut Collect(String::new()),
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(error.kind, ProviderErrorKind::Truncated);
        assert!(error.retryable && error.message.contains("progress"));
    }

    struct Collect(String);
    impl StreamSink for Collect {
        fn on_text(&mut self, text: &str) {
            self.0.push_str(text);
        }
    }

    #[test]
    fn busy_stream_closes_early_and_next_request_recovers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for busy in [true, false] {
                let mut stream = receive_request(&listener);
                let mut byte = [0];
                let payload = if busy {
                    json!({"error":{"type":"overloaded_error","message":"busy"}})
                } else {
                    json!({"choices":[{"delta":{"content":"recovered"}}]})
                };
                let body = format!("data: {payload}\n\n{}", if busy { "" } else { "data: [DONE]\n\n" });
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nRetry-After: 17\r\nContent-Length: 100000\r\nConnection: keep-alive\r\n\r\n").unwrap();
                stream.write_all(body.as_bytes()).unwrap();
                // Require client teardown before EOF, not just successful parsing.
                match stream.read(&mut byte) {
                    Ok(0) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                        ) => {}
                    other => panic!("request did not close: {other:?}"),
                }
            }
        });
        let mut request = CompletionRequest::new(ApiStyle::Chat, url, "test", vec![]);
        request.timeouts.receive_poll_ms = 20;
        request.timeouts.idle_ms = 5000;
        let transport = barehand_http::WinHttpTransport::default();
        let mut sink = Collect(String::new());
        let error = complete(&transport, &request, &CancelToken::new(), &mut sink).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Overloaded);
        assert_eq!(error.retry_after, Some(Duration::from_secs(17)));
        assert!(error.retryable);
        assert!(sink.0.is_empty());
        // Recovery is an explicit caller-driven second attempt, not an internal retry.
        let completion = complete(&transport, &request, &CancelToken::new(), &mut sink).unwrap();
        server.join().unwrap();
        assert_eq!(completion.text, "recovered");
        assert_eq!(sink.0, completion.text);
    }
}
