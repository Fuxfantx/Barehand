//! WinHTTP owns the handshake, TLS and WebSocket framing. One caller alternates
//! writes and reads: a timeout/cancellation poisons the connection, never a buffer.

use super::*;
use crate::{Upgrade, WebSocket};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE, WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE,
    WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE, WinHttpWebSocketCompleteUpgrade, WinHttpWebSocketReceive,
    WinHttpWebSocketSend,
};

fn invalid(message: &str) -> HttpError {
    HttpError::new(HttpErrorKind::InvalidRequest, message)
}

const MAX_MESSAGE: usize = 32 * 1024 * 1024;

pub(super) fn connect(agent: &str, request: &HttpRequest, cancel: &CancelToken) -> Result<Upgrade, HttpError> {
    if cancel.is_cancelled() {
        return Err(HttpError::cancelled());
    }
    if request.method != "GET" || request.body.is_some() || request.follow_redirects {
        return Err(invalid("WebSocket upgrade requires a bodyless GET without redirects"));
    }
    let prepared = Prepared::parse(request)?;
    // A dedicated session keeps the HTTP pool free for tools and concurrent turns.
    let session = Session::connect(agent, &prepared.url)?;
    let mut handshake = start_request(&session, &prepared, request, cancel, true)?;
    let status = query_status(handshake.get())?;
    let headers = query_headers(handshake.get())?;
    if status != 101 {
        // A rejected upgrade is an ordinary HTTP response. Preserve the status
        // and retry headers even when its diagnostic body is truncated.
        let deadline = Instant::now() + request.timeouts.idle();
        let mut body = Vec::new();
        while body.len() < crate::MAX_ERROR_BODY {
            let chunk = match handshake.read(cancel, deadline, request.timeouts.poll()) {
                Ok([]) => break,
                Ok(chunk) => chunk,
                Err(error) if cancel.is_cancelled() => return Err(error),
                Err(_) => break,
            };
            body.extend_from_slice(&chunk[..chunk.len().min(crate::MAX_ERROR_BODY - body.len())]);
        }
        return Ok(Upgrade::Rejected(status, headers, body));
    }
    if cancel.is_cancelled() {
        return Err(HttpError::cancelled());
    }
    let socket = AsyncRequest::with_context(true, |context| {
        // SAFETY: completed 101; the socket inherits the status callback and uses
        // this fresh context until its own HANDLE_CLOSING notification.
        let handle = unsafe { WinHttpWebSocketCompleteUpgrade(handshake.get(), Some(context)) };
        if handle.is_null() {
            // SAFETY: the failed upgrade set the thread's last error.
            Err(classify_win32(
                unsafe { GetLastError() }.0,
                "WebSocket upgrade failed".into(),
            ))
        } else {
            Ok(Handle(handle))
        }
    })?;
    drop(handshake);
    Ok(Upgrade::Connected(
        Box::new(Socket {
            ready: true,
            socket,
            _session: session,
            timeouts: request.timeouts,
        }),
        headers,
    ))
}

struct Socket {
    ready: bool,
    socket: AsyncRequest,
    _session: Session,
    timeouts: HttpTimeouts,
}

impl Socket {
    // Never reuse either buffer after an interrupted operation; WinHTTP may still own it.
    fn begin(&mut self, cancel: &CancelToken) -> Result<(), HttpError> {
        if cancel.is_cancelled() {
            return Err(HttpError::cancelled());
        }
        if !std::mem::take(&mut self.ready) {
            return Err(invalid("WebSocket is no longer usable"));
        }
        Ok(())
    }

    fn wait(&mut self, result: u32, deadline: Instant, cancel: &CancelToken) -> Result<Notification, HttpError> {
        if result != 0 {
            return Err(classify_win32(result, "WebSocket transfer failed".into()));
        }
        self.socket.wait(
            cancel,
            deadline.saturating_duration_since(Instant::now()),
            self.timeouts.poll(),
            "WebSocket transfer",
        )
    }
}

impl WebSocket for Socket {
    fn send_text(&mut self, text: String, cancel: &CancelToken) -> Result<(), HttpError> {
        self.begin(cancel)?;
        let bytes = Arc::new(text.into_bytes());
        u32::try_from(bytes.len()).map_err(|_| invalid("WebSocket message too large"))?;
        self.socket.body = Some(bytes.clone());
        let deadline = Instant::now() + self.timeouts.idle();
        // SAFETY: the allocation lives through WRITE_COMPLETE or, on early drop,
        // through HANDLE_CLOSING, just like a pending HTTP body.
        let result = unsafe {
            WinHttpWebSocketSend(
                self.socket.get(),
                WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE,
                Some(&bytes),
            )
        };
        match self.wait(result, deadline, cancel)? {
            Notification::SocketWritten => {
                self.ready = true;
                self.socket.body = None;
                Ok(())
            }
            _ => Err(unexpected("writing a WebSocket message")),
        }
    }

    fn receive_text(&mut self, deadline: Instant, cancel: &CancelToken) -> Result<String, HttpError> {
        self.begin(cancel)?;
        let mut data = Vec::new();
        loop {
            if cancel.is_cancelled() {
                return Err(HttpError::cancelled());
            }
            if Instant::now() >= deadline {
                return Err(stalled("WebSocket receive"));
            }
            let handle = self.socket.get();
            let buffer = &mut self.socket.buffer;
            // SAFETY: the read allocation has the same lifetime as the send buffer.
            // Both out parameters must be null in async mode; the callback supplies them.
            let result = unsafe {
                WinHttpWebSocketReceive(
                    handle,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            let Notification::SocketRead(n, kind) = self.wait(result, deadline, cancel)? else {
                return Err(unexpected("reading a WebSocket message"));
            };
            if kind == WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE.0 {
                return Err(HttpError::new(
                    HttpErrorKind::Network,
                    "WebSocket closed before the response finished",
                ));
            }
            let last = kind == WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE.0;
            if !last && kind != WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE.0 {
                return Err(invalid("expected a WebSocket text message"));
            }
            let bytes = self
                .socket
                .buffer
                .get(..n as usize)
                .ok_or_else(|| invalid("invalid WebSocket read length"))?;
            if bytes.len() > MAX_MESSAGE - data.len() {
                return Err(invalid("WebSocket response message too large"));
            }
            data.extend_from_slice(bytes);
            if last {
                let text = String::from_utf8(data).map_err(|_| invalid("invalid WebSocket UTF-8"))?;
                self.ready = true;
                return Ok(text);
            }
        }
    }
}
