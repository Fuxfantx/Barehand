//! Provider failures with a retry hint that does not guess.

use std::time::Duration;

use barehand_core::time::now_secs;
use barehand_http::{HttpError, HttpErrorKind, is_retryable_status, parse_retry_after};

/// The broad reason a provider call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderErrorKind {
    /// The person stopped the turn.
    Cancelled,
    /// Network or TLS transport failure.
    Transport,
    /// The provider rejected the credential.
    Auth,
    /// 429 or the provider's rate-limit error.
    RateLimit,
    /// 529, overloaded_error, capacity exhaustion.
    Overloaded,
    /// 5xx and server-side errors.
    Server,
    /// The conversation is larger than the model's window.
    ContextLength,
    /// The serialized request exceeds the provider's byte limit, not its token window.
    PayloadTooLarge,
    /// The safety system refused the turn.
    Refusal,
    /// The server rejected a continuation before inference. An identical retry cannot work.
    DeadlineExceeded,
    /// A malformed request (wrong field, unsupported parameter, ...).
    InvalidRequest,
    /// No such endpoint or model.
    NotFound,
    /// A 2xx body that could not be understood.
    MalformedResponse,
    /// The connection broke after the response started, independent of request layout.
    Disconnected,
    /// The stream ended before its provider-specific completion marker.
    Truncated,
    /// A feature this build does not implement.
    Unsupported,
}

/// A provider error with a message safe to show a person.
#[derive(Debug, Clone)]
pub struct ProviderError {
    /// Classification.
    pub kind: ProviderErrorKind,
    /// Human-readable detail.
    pub message: String,
    /// HTTP status, when the failure was an HTTP response.
    pub status: Option<u16>,
    /// Whether another attempt could succeed.
    pub retryable: bool,
    /// Failure signalled by an error event, not by the HTTP response or EOF.
    pub stream_event: bool,
    /// Whether the transport could not reach the service (DNS, connect or network failure).
    pub connection_failure: bool,
    /// Wait suggested by the provider.
    pub retry_after: Option<Duration>,
}

impl ProviderError {
    /// Build a non-retryable error.
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status: None,
            retryable: false,
            stream_event: false,
            connection_failure: false,
            retry_after: None,
        }
    }

    /// An unreadable gateway reply, not a protocol or tool-integrity violation.
    /// The turn grants one request retry, and only before any model output.
    pub(crate) fn unreadable(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::MalformedResponse, message).retryable()
    }

    /// Mark it retryable.
    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }

    /// Attach an HTTP status.
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    /// Attach a server hint.
    pub fn with_retry_after(mut self, retry_after: Option<Duration>) -> Self {
        if self.retryable {
            self.retry_after = self.retry_after.or(retry_after);
        }
        self
    }

    /// Whether the caller should try again.
    pub fn is_retryable(&self) -> bool {
        self.retryable
    }

    /// A gateway may reject the layout over HTTP or inside a successful stream.
    /// The caller must also check that the request has not produced output.
    pub fn rejects_developer_prefix(&self) -> bool {
        self.kind == ProviderErrorKind::InvalidRequest
            && matches!(self.status, None | Some(400 | 422))
            && Self::layout_rejection(&self.message.to_ascii_lowercase())
    }

    fn layout_rejection(lower: &str) -> bool {
        let detail = lower.replace(['\'', '"', '`'], "");
        [
            "instructions are required",
            "instructions is required",
            "instructions required",
            "instructions must be provided",
            "instructions cannot be empty",
            "instructions must not be empty",
            "instructions must be a non-empty",
            "required parameter: instructions",
            "required field: instructions",
            "missing instructions",
            "missing required instructions",
            "instructions field is required",
            "instructions: field required",
            "unsupported role: developer",
            "invalid role: developer",
            "role does not support developer",
            "does not support developer messages",
            "does not support developer role",
            "developer role not supported",
            "developer role is not supported",
            "role developer is not supported",
            "role developer is not allowed",
        ]
        .iter()
        .any(|s| detail.contains(s))
            || ((detail.contains("input[0].role") || detail.contains("input.0.role"))
                && [
                    "invalid value: developer",
                    "unsupported value: developer",
                    "unknown variant developer",
                ]
                .iter()
                .any(|s| detail.contains(s)))
    }

    /// Convert a transport error.
    pub fn from_http(error: HttpError) -> Self {
        let kind = match error.kind {
            HttpErrorKind::Cancelled => ProviderErrorKind::Cancelled,
            HttpErrorKind::Sink => ProviderErrorKind::MalformedResponse,
            // A stream that failed after bytes arrived is a truncation, not an outage: the
            // provider stopped mid-answer and the caller decides whether replaying is safe.
            _ if error.partial => ProviderErrorKind::Truncated,
            _ => ProviderErrorKind::Transport,
        };
        // Only a failure that never reached the service can be retried by connecting again.
        let connection_failure = !error.partial
            && matches!(
                error.kind,
                HttpErrorKind::Dns | HttpErrorKind::Connect | HttpErrorKind::Network
            );
        Self {
            kind,
            message: error.to_string(),
            status: None,
            retryable: error.retryable() && error.kind != HttpErrorKind::Cancelled,
            stream_event: false,
            connection_failure,
            retry_after: error.retry_after,
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(status) = self.status {
            write!(f, "HTTP {status}: {}", self.message)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for ProviderError {}

pub(crate) fn retry_after(headers: &[(String, String)]) -> Option<Duration> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, value)| parse_retry_after(value, now_secs()))
}

/// Error codes a retry cannot fix. The list follows the reference's non-retryable codes: a
/// ChatGPT-plan quota/auth failure or a rejected prompt must stop instead of paying for the
/// same failure repeatedly.
const TERMINAL_ERROR_CODES: &[&str] = &[
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "chatpass_v2_scope_not_authorized",
    "chatpass_v2_invalid_authorization_context",
    "quota_exceeded",
    "usage_limit_reached",
    "billing_hard_limit_reached",
    "invalid_api_key",
    "authentication_error",
    "permission_error",
    "invalid_request_error",
    "context_length_exceeded",
    "model_not_found",
    "content_policy_violation",
    "invalid_prompt",
    "reasoning_deadline_exceeded",
];

fn no_credit(code: &str) -> bool {
    ["insufficient_quota", "credit_balance_exhausted"]
        .iter()
        .any(|quota| code.trim().eq_ignore_ascii_case(quota))
}

fn is_terminal_code(code: &str) -> bool {
    let code = code.trim().to_ascii_lowercase();
    TERMINAL_ERROR_CODES.contains(&code.as_str())
}

fn error_detail(code: &str, message: String, quota: bool, fallback: impl FnOnce() -> String) -> String {
    let mut detail = if message.trim().is_empty() { fallback() } else { message };
    if !code.trim().is_empty() && !detail.to_ascii_lowercase().contains(&code.to_ascii_lowercase()) {
        detail = format!("{code}: {detail}");
    }
    if quota {
        detail.insert_str(0, "The account has no credit or quota left: ");
    }
    sanitize(&detail, 2000)
}

/// The message for an API response that is a redirect instead of the final endpoint.
pub(crate) const REDIRECT_ERROR: &str = "The API returned a redirect. Configure the final API address instead.";

pub(crate) fn from_http_status(status: u16, retry_after: Option<Duration>, body: &[u8]) -> ProviderError {
    classify_error(Some(status), retry_after, extract_error(body), false, None)
}

pub(crate) fn from_stream_error(
    style: ApiStyle,
    event_name: Option<&str>,
    payload: &serde_json::Value,
) -> ProviderError {
    let data = payload
        .get("response")
        .filter(|r| r["error"].is_object() || r["error"].is_string())
        .unwrap_or(payload);
    let status = [payload, data, &data["error"]].into_iter().find_map(|v| {
        ["status", "status_code"].into_iter().find_map(|key| {
            let value = &v[key];
            let n = value.as_u64().or_else(|| value.as_str()?.parse().ok())?;
            (300..600).contains(&n).then_some(n as u16)
        })
    });
    let retry = [payload, data, &data["error"]].into_iter().find_map(|item| {
        let (_, value) = item["headers"]
            .as_object()?
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("retry-after"))?;
        if let Some(seconds) = value.as_u64() {
            return Some(Duration::from_secs(seconds));
        }
        parse_retry_after(value.as_str()?, now_secs())
    });
    classify_error(
        status,
        retry,
        error_fields_from_value(data),
        style == ApiStyle::Responses,
        event_name,
    )
}

fn classify_error(
    status: Option<u16>,
    retry_after: Option<Duration>,
    (code, message): (String, String),
    responses: bool,
    event_name: Option<&str>,
) -> ProviderError {
    let combined = format!("{code} {message}").to_ascii_lowercase();
    let quota = status == Some(402) || no_credit(&code);
    let redirect = matches!(status, Some(300..400));
    let kind = if code.eq_ignore_ascii_case("reasoning_deadline_exceeded")
        && (status == Some(400) || (responses && status.is_none()))
    {
        ProviderErrorKind::DeadlineExceeded
    } else if redirect {
        ProviderErrorKind::InvalidRequest
    } else if quota {
        ProviderErrorKind::RateLimit
    } else if matches!(status, Some(401 | 403)) {
        ProviderErrorKind::Auth
    } else if let Some(kind) = request_size_error(&combined, status == Some(413)) {
        kind
    } else if status == Some(429) {
        ProviderErrorKind::RateLimit
    } else if status == Some(529) {
        ProviderErrorKind::Overloaded
    } else if status == Some(404) {
        ProviderErrorKind::NotFound
    } else if combined.contains("overloaded") {
        ProviderErrorKind::Overloaded
    } else if combined.contains("rate_limit")
        || combined.contains("rate limit")
        || combined.contains("too many requests")
    {
        ProviderErrorKind::RateLimit
    } else if combined.contains("authentication")
        || combined.contains("api key")
        || combined.contains("api_key")
        || combined.contains("permission")
    {
        ProviderErrorKind::Auth
    } else if refusal_text(&combined) || combined.contains("content_policy") {
        ProviderErrorKind::Refusal
    } else if combined.contains("not_found") || combined.contains("not found") {
        ProviderErrorKind::NotFound
    } else if (responses && ProviderError::layout_rejection(&combined))
        || combined.contains("invalid_parameter")
        || combined.contains("invalid_request")
        || combined.contains("invalid request")
        || combined.contains("bad_request")
        || combined.contains("invalid_prompt")
        || combined.contains("invalid_api_key")
        || image_input_error(&combined)
        || status.is_some_and(|s| s < 500 && !is_retryable_status(s))
    {
        ProviderErrorKind::InvalidRequest
    } else if event_name.is_some() && code.eq_ignore_ascii_case("upstream_stream_break") {
        ProviderErrorKind::Disconnected
    } else {
        ProviderErrorKind::Server
    };
    let retryable = !quota
        && !is_terminal_code(&code)
        && matches!(
            kind,
            ProviderErrorKind::RateLimit
                | ProviderErrorKind::Overloaded
                | ProviderErrorKind::Server
                | ProviderErrorKind::Disconnected
        )
        && status.is_none_or(is_retryable_status);
    let fallback = || match status {
        Some(s) => format!("the provider returned HTTP {s}"),
        None => format!(
            "the provider reported an error during the stream{}",
            event_name.map(|n| format!(" ({n})")).unwrap_or_default()
        ),
    };
    ProviderError {
        kind,
        message: if redirect {
            REDIRECT_ERROR.to_owned()
        } else {
            error_detail(&code, message, quota, fallback)
        },
        status,
        retryable,
        stream_event: event_name.is_some(),
        connection_failure: false,
        retry_after: retry_after.filter(|_| retryable),
    }
}

use barehand_core::models::ApiStyle;

/// A gateway may mention the context window merely to distinguish it from a byte cap.
/// Only explicit token errors take precedence over HTTP 413 or a request-size code.
fn request_size_error(detail: &str, http_413: bool) -> Option<ProviderErrorKind> {
    let mentions = |terms: &[&str]| terms.iter().any(|term| detail.contains(term));
    let payload = http_413 || mentions(&["request_too_large", "payload too large", "request entity too large"]);
    let token_limit = mentions(&[
        "context_length_exceeded",
        "context_window_exceeded",
        "maximum context",
        "too many tokens",
        "prompt is too long",
        "prompt too long",
        "maximum prompt length",
        "prompt token limit exceeded",
        "exceeded model token limit",
        "reduce the length of the messages",
        "exceeds the available context size",
        "exceeded the model's context size",
    ]) || detail
        .split_once("input token count")
        .is_some_and(|(_, tail)| tail.contains("exceeds"))
        || ["context length", "context window"].iter().any(|term| {
            detail.split_once(term).is_some_and(|(before, after)| {
                !payload
                    || after.contains("exceed")
                    || before.ends_with("exceeds the ")
                    || before.ends_with("exceeds the model's ")
            })
        })
        || (!payload && mentions(&["input is too long", "exceeds the model's maximum"]));
    if token_limit && !mentions(&["rate limit", "rate_limit", "too many requests", "throttl"]) {
        return Some(ProviderErrorKind::ContextLength);
    }
    payload.then_some(ProviderErrorKind::PayloadTooLarge)
}

pub(crate) fn refusal_text(combined_lowercase: &str) -> bool {
    [
        "content_filter",
        "content filter",
        "content policy",
        "content_policy_violation",
        "safety system",
        "safety policy",
        "refusal",
    ]
    .iter()
    .any(|pattern| combined_lowercase.contains(pattern))
}

/// Some gateways report an explicit image validation failure as a successful stream. A
/// generic processing outage can be transient, so only an explicit input-image rejection stops
/// retries.
pub(crate) fn image_input_error(combined_lowercase: &str) -> bool {
    combined_lowercase.contains("input_image image_url normalization error")
        || combined_lowercase.contains("could not process image")
        || combined_lowercase.contains("invalid_image")
        || combined_lowercase.contains("invalid image")
        || (combined_lowercase.contains("image data")
            && (combined_lowercase.contains("invalid") || combined_lowercase.contains("decode")))
}

fn extract_error(body: &[u8]) -> (String, String) {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
        let (code, message) = error_fields_from_value(&value);
        if !message.trim().is_empty() || !code.trim().is_empty() {
            return (code, message);
        }
    }
    let text = String::from_utf8_lossy(body);
    let text = sanitize(text.trim(), 700);
    (String::new(), text)
}

fn error_fields_from_value(value: &serde_json::Value) -> (String, String) {
    let inner = &value["error"];
    let field = |keys: &[&str]| {
        [inner, value].into_iter().find_map(|obj| {
            keys.iter()
                .find_map(|key| obj[*key].as_str().filter(|text| !text.trim().is_empty()))
        })
    };
    // `type: error` is the envelope, not a provider error code.
    let code = field(&["code"])
        .or_else(|| field(&["type"]).filter(|t| !matches!(*t, "error" | "response.failed")))
        .unwrap_or_default();
    let mut message = inner
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| field(&["message", "detail", "error_description"]))
        .unwrap_or_default()
        .to_owned();
    if code == "missing_required_parameter"
        && field(&["param"]) == Some("instructions")
        && !message.to_ascii_lowercase().contains("instructions")
    {
        message = format!("Missing required parameter: instructions. {message}");
    }
    (sanitize(code, 200), sanitize(&message, 2000))
}

/// Remove control characters and collapse whitespace so a provider cannot inject terminal escapes
/// into a log or a card, and cap the length.
pub(crate) fn sanitize(text: &str, max_chars: usize) -> String {
    // Count while copying: recounting the whole output per character made this quadratic in a
    // provider's error body, which can be a megabyte of HTML.
    let mut out = String::new();
    let mut last_space = false;
    let mut count = 0usize;
    for ch in text.chars() {
        if count >= max_chars {
            out.push('…');
            break;
        }
        let ch = if ch.is_control() { ' ' } else { ch };
        if ch == ' ' || ch == '\n' || ch == '\t' {
            if !last_space {
                out.push(' ');
                last_space = true;
                count += 1;
            }
        } else {
            out.push(ch);
            last_space = false;
            count += 1;
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_layout_rejections_allow_responses_fallback() {
        for status in [400, 422] {
            for body in [
                r#"{"detail":"Instructions are required"}"#,
                r#"{"error":{"code":"missing_required_parameter","param":"instructions"}}"#,
                r#"{"error":{"message":"input[0].role does not support 'developer'"}}"#,
                "Unsupported role: 'developer'",
                "Missing required parameter: 'instructions'.",
            ] {
                assert!(from_http_status(status, None, body.as_bytes()).rejects_developer_prefix());
            }
            for body in [
                "invalid tool call",
                "required parameter: model",
                "invalid image",
                "unsupported role: assistant",
                "missing tool result; see tool instructions",
                "invalid role: assistant; allowed roles: user, developer",
            ] {
                assert!(!from_http_status(status, None, body.as_bytes()).rejects_developer_prefix());
            }
        }
        for status in [401, 403, 429, 500] {
            assert!(!from_http_status(status, None, b"instructions required").rejects_developer_prefix());
        }
        let error = from_stream_error(
            ApiStyle::Responses,
            Some("error"),
            &serde_json::json!({
                "code": "missing_required_parameter", "param": "instructions"
            }),
        );
        assert!(error.rejects_developer_prefix());
    }

    #[test]
    fn transport_failures_map_to_the_right_provider_classification() {
        // kind -> (provider kind, retryable, connection failure)
        let cases = [
            (HttpErrorKind::Dns, ProviderErrorKind::Transport, true, true),
            (HttpErrorKind::Connect, ProviderErrorKind::Transport, true, true),
            (HttpErrorKind::Network, ProviderErrorKind::Transport, true, true),
            (HttpErrorKind::Timeout, ProviderErrorKind::Transport, true, false),
            (HttpErrorKind::Tls, ProviderErrorKind::Transport, false, false),
            (HttpErrorKind::Protocol, ProviderErrorKind::Transport, false, false),
            (HttpErrorKind::Cancelled, ProviderErrorKind::Cancelled, false, false),
        ];
        for (kind, expected, retryable, connection) in cases {
            let error = ProviderError::from_http(HttpError::new(kind.clone(), "failure"));
            assert_eq!(error.kind, expected, "{kind:?}");
            assert_eq!(error.retryable, retryable, "{kind:?}");
            assert_eq!(error.connection_failure, connection, "{kind:?}");
        }
        // A failure after bytes reached the sink is a truncation, never a replayable outage.
        let partial = ProviderError::from_http(HttpError::new(HttpErrorKind::Network, "reset").with_partial(true));
        assert_eq!(partial.kind, ProviderErrorKind::Truncated);
        assert!(!partial.retryable);
        assert!(!partial.connection_failure);
    }

    #[test]
    fn stream_envelopes_do_not_leak_into_the_error_message() {
        let e = from_stream_error(
            ApiStyle::Responses,
            None,
            &serde_json::json!({
                "type":"response.failed", "response":{"status":"failed", "headers":{"Retry-After":3},
                    "error":{"message":"Busy", "status_code":"503"}}
            }),
        );
        assert_eq!(e.to_string(), "HTTP 503: Busy");
        assert_eq!(e.retry_after, Some(Duration::from_secs(3)));
    }

    #[test]
    fn a_server_congestion_hint_reaches_the_caller() {
        let error = ProviderError::from_http(
            HttpError::new(HttpErrorKind::Timeout, "slow").with_retry_after(Some(Duration::from_secs(9))),
        );
        assert_eq!(error.retry_after, Some(Duration::from_secs(9)));
    }

    #[test]
    fn classification_reads_openai_and_anthropic_error_shapes() {
        let e = from_http_status(
            400,
            None,
            br#"{"error":{"message":"This model's maximum context length is 128000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
        );
        assert_eq!(e.kind, ProviderErrorKind::ContextLength);
        assert!(!e.is_retryable());
        let e = from_http_status(
            429,
            retry_after(&[("retry-after".into(), "7".into())]),
            br#"{"error":{"message":"slow down"}}"#,
        );
        assert_eq!(e.kind, ProviderErrorKind::RateLimit);
        assert_eq!(e.retry_after, Some(Duration::from_secs(7)));
        assert!(e.is_retryable());
        let e = from_http_status(
            529,
            None,
            br#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        );
        assert_eq!(e.kind, ProviderErrorKind::Overloaded);
        assert!(e.is_retryable());
        let e = from_http_status(401, None, br#"{"error":{"message":"Incorrect API key provided"}}"#);
        assert_eq!(e.kind, ProviderErrorKind::Auth);
        assert!(!e.is_retryable());
    }

    #[test]
    fn payload_rejections_are_not_token_overflows_or_retryable_stream_errors() {
        for body in [
            "Request Entity Too Large",
            "Payload too large (independent of context window)",
            "Request exceeds 20 MB, independent of the context window limit",
            r#"{"error":{"type":"request_too_large","message":"Request exceeds the model's maximum upload size"}}"#,
            "Rate limit: too many tokens per minute",
            "",
        ] {
            let error = from_http_status(413, Some(Duration::from_secs(1)), body.as_bytes());
            assert_eq!(error.kind, ProviderErrorKind::PayloadTooLarge, "{body}");
            assert!(!error.is_retryable());
        }
        for body in [
            "Copilot prompt token limit exceeded (205,000 > 200,000 tokens).",
            r#"{"error":{"code":"context_length_exceeded"}}"#,
            "prompt is too long",
            "Input token count (205000) exceeds 200000",
            "Context window limit exceeded",
        ] {
            let error = from_http_status(413, None, body.as_bytes());
            assert_eq!(error.kind, ProviderErrorKind::ContextLength, "{body}");
            assert!(!error.is_retryable());
        }
        let payload = serde_json::json!({"error":{"code":"request_too_large"}});
        let error = from_stream_error(ApiStyle::Responses, None, &payload);
        assert_eq!(error.kind, ProviderErrorKind::PayloadTooLarge);
        assert!(!error.is_retryable());
    }

    #[test]
    fn a_non_json_body_is_still_a_message() {
        let e = from_http_status(502, None, b"<html><body>Bad gateway\x1b[31m</body></html>");
        assert_eq!(e.kind, ProviderErrorKind::Server);
        assert!(e.message.contains("Bad gateway"));
        assert!(!e.message.contains('\x1b'));
    }

    #[test]
    fn redirects_are_never_retried_or_followed() {
        for status in [301, 302, 303, 307, 308] {
            let e = from_http_status(
                status,
                retry_after(&[("location".into(), "https://elsewhere.invalid".into())]),
                b"",
            );
            assert_eq!(e.kind, ProviderErrorKind::InvalidRequest);
            assert!(!e.is_retryable());
            assert_eq!(e.status, Some(status));
            assert!(e.message.contains("final API address"), "{:?}", e.message);
        }
    }

    #[test]
    fn stream_errors_classify_by_type() {
        let value: serde_json::Value =
            serde_json::from_str(r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#)
                .unwrap();
        let e = from_stream_error(ApiStyle::Anthropic, Some("error"), &value);
        assert_eq!(e.kind, ProviderErrorKind::Overloaded);
        assert!(e.is_retryable());
    }

    #[test]
    fn terminal_stream_codes_are_not_retried() {
        for (code, message) in [
            ("invalid_prompt", "Invalid prompt"),
            ("insufficient_quota", "You exceeded your current quota"),
            ("invalid_api_key", "Incorrect API key"),
            ("reasoning_deadline_exceeded", "The reasoning deadline was exceeded"),
        ] {
            let value: serde_json::Value = serde_json::from_str(&format!(
                r#"{{"type":"error","error":{{"type":"invalid_request_error","code":"{code}","message":"{message}"}}}}"#
            ))
            .unwrap();
            let e = from_stream_error(ApiStyle::Chat, Some("error"), &value);
            assert!(!e.is_retryable(), "{code} should stop retries: {e:?}");
        }
        let value: serde_json::Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"Invalid prompt"}}"#,
        )
        .unwrap();
        let e = from_stream_error(ApiStyle::Responses, Some("error"), &value);
        assert_eq!(e.kind, ProviderErrorKind::InvalidRequest);
        assert!(!e.is_retryable());
    }

    #[test]
    fn depleted_credit_is_terminal_even_with_retry_advice() {
        let value = serde_json::json!({"error":{"type":"insufficient_quota","code":"credit_balance_exhausted","message":"No credits remaining."}});
        for error in [
            from_stream_error(ApiStyle::Responses, Some("error"), &value),
            from_http_status(429, Some(Duration::from_secs(1)), value.to_string().as_bytes()),
            from_http_status(402, None, b"Payment required"),
        ] {
            assert!(!error.retryable);
            assert!(error.message.contains("no credit or quota left"));
        }
    }

    #[test]
    fn explicit_image_rejections_are_terminal_but_transient_image_failures_retry() {
        let rejected: serde_json::Value =
            serde_json::from_str(r#"{"error":{"type":"unknown_error","message":"Could not process image"}}"#).unwrap();
        let error = from_stream_error(ApiStyle::Chat, None, &rejected);
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(!error.is_retryable());

        let unavailable: serde_json::Value = serde_json::from_str(
            r#"{"error":{"type":"unknown_error","message":"image service temporarily unavailable"}}"#,
        )
        .unwrap();
        let error = from_stream_error(ApiStyle::Chat, None, &unavailable);
        assert!(error.is_retryable());
    }
}
