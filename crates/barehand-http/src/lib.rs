//! HTTPS, SSE and retry logic for model providers.
//!
//! The transport is WinHTTP: no TLS stack, HTTP/2 implementation or certificate store is shipped,
//! and the system proxy configuration applies. The crate owns its FFI boundary; every public API
//! outside [`winhttp`] and the tiny handle wrapper is safe.
//!
//! [`sse`] is a pure incremental Server-Sent Events decoder. [`retry`] classifies failures and
//! computes bounded, jittered waits. Neither needs a network to test.

#![allow(
    unsafe_code,
    reason = "WinHTTP is an operating-system API; the unsafe calls are contained in winhttp.rs"
)]

pub mod retry;
pub mod sse;
pub mod winhttp;

use barehand_core::CancelToken;

pub use retry::{RetryPolicy, is_retryable_status, parse_retry_after};
pub use sse::{SseDecoder, SseEvent};
pub use winhttp::{HttpTimeouts, WinHttpTransport};

/// A request to a model service.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    /// `GET`, `POST`, ...
    pub method: String,
    /// Absolute `http://` or `https://` URL.
    pub url: String,
    /// Request headers. Names and values are validated before they reach WinHTTP.
    pub headers: Vec<(String, String)>,
    /// Shared with an outstanding asynchronous send. Wrapping the Vec preserves
    /// its allocation, including for large transcript/image payloads.
    pub body: Option<std::sync::Arc<Vec<u8>>>,
    /// Per-phase timeouts.
    pub timeouts: HttpTimeouts,
    /// Follow HTTP redirects. Off by default: API, model-list, sign-in and MCP requests must
    /// reach the configured endpoint and never forward credentials to a redirect target.
    pub follow_redirects: bool,
}

impl HttpRequest {
    /// A POST with a JSON body and the ordinary API headers.
    pub fn post_json(url: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            method: "POST".into(),
            url: url.into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("Accept".into(), "text/event-stream".into()),
            ],
            body: Some(body.into()),
            timeouts: HttpTimeouts::default(),
            follow_redirects: false,
        }
    }

    /// A GET with the ordinary headers.
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers: vec![("Accept".into(), "application/json".into())],
            body: None,
            timeouts: HttpTimeouts::default(),
            follow_redirects: false,
        }
    }

    /// Add or replace a header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        if let Some(existing) = self.headers.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(&name)) {
            existing.1 = value.into();
        } else {
            self.headers.push((name, value.into()));
        }
        self
    }

    /// Replace the body and content type.
    pub fn json_body(mut self, body: Vec<u8>) -> Self {
        self.body = Some(body.into());
        self.header("Content-Type", "application/json")
    }

    /// Fetch a small, complete document (e.g. model list or sign-in response).
    /// Accumulate bytes, not strings: a UTF-8 code point may straddle reads.
    pub fn read_body(
        &self,
        transport: &dyn Transport,
        cancel: &CancelToken,
        limit: usize,
    ) -> Result<(u16, Vec<u8>), HttpError> {
        struct Body {
            limit: usize,
            status: Option<u16>,
            bytes: Vec<u8>,
        }
        impl ResponseSink for Body {
            fn on_head(&mut self, status: u16, _: &[(String, String)]) -> Result<(), HttpError> {
                if status == 206 {
                    return Err(HttpError::new(
                        HttpErrorKind::Protocol,
                        "unexpected HTTP 206 Partial Content",
                    ));
                }
                self.status = Some(status);
                Ok(())
            }

            fn on_data(&mut self, data: &[u8]) -> Result<(), HttpError> {
                if data.len() > self.limit - self.bytes.len() {
                    return Err(HttpError::new(HttpErrorKind::Sink, "the HTTP response is too large"));
                }
                self.bytes.extend_from_slice(data);
                Ok(())
            }
        }
        let mut body = Body {
            limit,
            status: None,
            bytes: Vec::new(),
        };
        transport.send(self, cancel, &mut body)?;
        let status = body
            .status
            .ok_or_else(|| HttpError::new(HttpErrorKind::Protocol, "missing HTTP response headers"))?;
        Ok((status, body.bytes))
    }
}

/// Receives a response as it arrives. The transport guarantees `head`, then zero or more `data`,
/// then `end`; on an error or cancellation `end` is not called.
pub trait ResponseSink {
    /// Status and response headers. Called once before any data.
    fn on_head(&mut self, status: u16, headers: &[(String, String)]) -> Result<(), HttpError>;
    /// A chunk of response body bytes in arrival order.
    fn on_data(&mut self, data: &[u8]) -> Result<(), HttpError>;
    /// Optional protocol-level idle clock. Heartbeats can keep the socket busy without
    /// advancing a response. The transport applies the same idle budget to both clocks.
    fn idle_since(&self) -> Option<std::time::Instant> {
        None
    }
    /// The response ended normally.
    fn on_end(&mut self) -> Result<(), HttpError> {
        Ok(())
    }
}

/// A connection with exactly one owner. Dropping it aborts any pending I/O.
pub trait WebSocket {
    /// Send one UTF-8 message. Errors do not prove that the message was not delivered.
    fn send_text(&mut self, text: String, cancel: &CancelToken) -> Result<(), HttpError>;
    /// Read a complete UTF-8 message, including all fragments, before the given deadline.
    fn receive_text(&mut self, deadline: std::time::Instant, cancel: &CancelToken) -> Result<String, HttpError>;
}

/// The HTTP upgrade is distinct from sending application data. A normal HTTP response to
/// the GET can signal an endpoint that does not support WebSockets.
pub enum Upgrade {
    /// Connected; response headers can include opaque routing state.
    Connected(Box<dyn WebSocket>, Vec<(String, String)>),
    /// The peer returned an ordinary HTTP status. No application data was sent.
    Rejected(u16, Vec<(String, String)>, Vec<u8>),
    /// The transport has no WebSocket support.
    Unsupported,
}

/// Upper bound for a provider error body, including rejected upgrades.
pub const MAX_ERROR_BODY: usize = 1 << 20;

/// A transport that can perform one request.
pub trait Transport: Send + Sync {
    /// Upgrade a bodyless HTTP(S) GET without following redirects.
    fn upgrade(&self, _request: &HttpRequest, _cancel: &CancelToken) -> Result<Upgrade, HttpError> {
        Ok(Upgrade::Unsupported)
    }

    /// Perform the request. Cancellation is cooperative and bounded by the configured phases.
    fn send(&self, request: &HttpRequest, cancel: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError>;
}

/// What went wrong with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpErrorKind {
    /// The caller cancelled. Never retry automatically.
    Cancelled,
    /// A timeout elapsed before the response finished. Retryable.
    Timeout,
    /// The host name could not be resolved. Retryable.
    Dns,
    /// A connection could not be made. Retryable.
    Connect,
    /// The connection failed or broke. A sink that recorded the arriving bytes knows whether
    /// any had already been delivered; a pooled connection that went stale before the response
    /// started is retryable because nothing was.
    Network,
    /// TLS failed. Usually not retryable.
    Tls,
    /// The server's bytes did not make sense. Usually not retryable.
    Protocol,
    /// The request itself was malformed or unsupported. Never retry.
    InvalidRequest,
    /// The response sink rejected the data. Never retry.
    Sink,
}

/// A classified transport error with a message safe to show a person and a retry hint.
#[derive(Debug, Clone)]
pub struct HttpError {
    /// Classification.
    pub kind: HttpErrorKind,
    /// Human-readable detail.
    pub message: String,
    /// The Win32 error code, when there was one.
    pub win32: Option<u32>,
    /// Wait suggested by the server, parsed once here from `Retry-After`.
    pub retry_after: Option<std::time::Duration>,
    /// Whether any response byte reached the sink, and therefore whether replaying the request
    /// could duplicate output. Only a failure after delivery is non-retryable in that sense.
    pub partial: bool,
}

impl HttpError {
    /// Construct an error.
    pub fn new(kind: HttpErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            win32: None,
            retry_after: None,
            partial: false,
        }
    }

    /// Add the Win32 code.
    pub fn with_win32(mut self, code: u32) -> Self {
        self.win32 = Some(code);
        self
    }

    /// Attach the server's suggested wait.
    pub fn with_retry_after(mut self, retry_after: Option<std::time::Duration>) -> Self {
        self.retry_after = retry_after;
        self
    }

    /// WinHTTP can reject a transient, malformed server reply even on a live connection.
    pub fn invalid_server_response(&self) -> bool {
        self.kind == HttpErrorKind::Protocol && self.win32 == Some(12152)
    }

    /// Whether an automatic retry can help. Cancellation and malformed requests never can.
    pub fn retryable(&self) -> bool {
        !self.partial
            && (matches!(
                self.kind,
                HttpErrorKind::Timeout | HttpErrorKind::Dns | HttpErrorKind::Connect | HttpErrorKind::Network
            ) || self.invalid_server_response())
    }

    /// Attach whether bytes had already reached the sink.
    pub fn with_partial(mut self, partial: bool) -> Self {
        self.partial = partial;
        self
    }

    /// The cancelled error.
    pub fn cancelled() -> Self {
        Self::new(HttpErrorKind::Cancelled, "the request was cancelled")
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(code) = self.win32 {
            write!(f, "{} (Windows error {code})", self.message)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for HttpError {}

/// Classify a Win32 error code that came out of WinHTTP. The lower 16 bits of a
/// `HRESULT_FROM_WIN32` are the Win32 code.
pub(crate) fn classify_win32(code: u32, message: String) -> HttpError {
    use HttpErrorKind::*;
    let win32 = code & 0xFFFF;
    let kind = match win32 {
        12002 => Timeout,
        12007 => Dns,
        12029 => Connect,
        12030 | 12031 | 12006 | 12004 => Network,
        12045 | 12057 | 12157 | 12175 => Tls,
        12005 | 12009 | 12011 | 12012 | 12013 | 12014 | 12015 | 12016 | 12017 | 12018 | 12019 | 12036 | 12037
        | 12150 | 12151 | 12152 | 12153 | 12154 | 12155 | 12156 | 12159 | 12181 | 12182 | 12183 | 12184 => Protocol,
        _ => Network,
    };
    HttpError {
        kind,
        message,
        win32: Some(win32),
        retry_after: None,
        partial: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_documents_preserve_split_utf8_and_reject_partial_or_oversized_data() {
        struct Fragments(u16);
        impl Transport for Fragments {
            fn send(&self, _: &HttpRequest, _: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
                sink.on_head(self.0, &[])?;
                for byte in "请求".as_bytes().chunks(1) {
                    sink.on_data(byte)?;
                }
                sink.on_end()
            }
        }
        let request = HttpRequest::get("https://example.invalid");
        let read = |status, limit| request.read_body(&Fragments(status), &CancelToken::new(), limit);
        assert_eq!(read(200, 6).unwrap().1, "请求".as_bytes());
        assert_eq!(read(400, 6).unwrap().0, 400);
        assert_eq!(read(200, 5).unwrap_err().kind, HttpErrorKind::Sink);
        assert_eq!(read(206, 6).unwrap_err().kind, HttpErrorKind::Protocol);
    }

    #[test]
    fn deterministic_failures_do_not_cause_retry_storms() {
        for kind in [
            HttpErrorKind::Cancelled,
            HttpErrorKind::Tls,
            HttpErrorKind::Protocol,
            HttpErrorKind::InvalidRequest,
            HttpErrorKind::Sink,
        ] {
            assert!(!HttpError::new(kind, "failure").retryable());
        }
        for kind in [
            HttpErrorKind::Timeout,
            HttpErrorKind::Dns,
            HttpErrorKind::Connect,
            HttpErrorKind::Network,
        ] {
            assert!(HttpError::new(kind, "failure").retryable());
        }
    }
    #[test]
    fn invalid_server_response_retries_only_before_delivery() {
        for code in [12152, 0x8007_0000 | 12152] {
            let error = classify_win32(code, "could not read the HTTP response".into());
            assert_eq!(error.kind, HttpErrorKind::Protocol);
            assert!(error.retryable());
            assert!(!error.with_partial(true).retryable());
        }
        for code in [12151, 12153] {
            assert!(!classify_win32(code, String::new()).retryable());
        }
    }

    #[test]
    fn native_response_limit_failures_are_not_retryable_network_outages() {
        // HEADER_COUNT_EXCEEDED, HEADER_SIZE_OVERFLOW, CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW,
        // RESPONSE_DRAIN_OVERFLOW describe deterministic bounds, not connectivity failures.
        for code in [12181, 12182, 12183, 12184] {
            let error = classify_win32(code, "response limit".into());
            assert_eq!(error.kind, HttpErrorKind::Protocol);
            assert!(!error.retryable());
            let wrapped = classify_win32(0x8007_0000 | code, "response limit".into());
            assert_eq!(wrapped.kind, error.kind);
            assert_eq!(wrapped.win32, Some(code));
        }
    }
}
