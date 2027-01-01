//! The WinHTTP transport.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use barehand_core::CancelToken;
use windows::Win32::Foundation::GetLastError;
mod websocket;

use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ASYNC_RESULT, WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE,
    WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING, WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE,
    WINHTTP_CALLBACK_STATUS_READ_COMPLETE, WINHTTP_CALLBACK_STATUS_REQUEST_ERROR,
    WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE, WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE, WINHTTP_FLAG_ASYNC,
    WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_CONTEXT_VALUE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_RAW_HEADERS_CRLF, WINHTTP_QUERY_STATUS_CODE, WINHTTP_WEB_SOCKET_STATUS, WinHttpCloseHandle,
    WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetStatusCallback, WinHttpSetTimeouts,
};
use windows::core::PCWSTR;

use crate::{HttpError, HttpErrorKind, HttpRequest, ResponseSink, Transport, classify_win32};

/// Per-phase timeouts for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpTimeouts {
    /// Name resolution, in milliseconds.
    pub resolve_ms: u32,
    /// TCP/TLS connection, in milliseconds.
    pub connect_ms: u32,
    /// Sending the request, in milliseconds.
    pub send_ms: u32,
    /// How often a pending operation re-checks cancellation, in milliseconds.
    pub receive_poll_ms: u32,
    /// Maximum silence between response chunks before the stream is declared stalled.
    pub idle_ms: u32,
}

impl HttpTimeouts {
    /// The stall deadline: how long a request may go without any completion.
    pub fn idle(self) -> Duration {
        Duration::from_millis(u64::from(self.idle_ms.clamp(1_000, 86_400_000)))
    }

    /// How often a pending operation re-checks cancellation.
    fn poll(self) -> Duration {
        Duration::from_millis(u64::from(self.receive_poll_ms.clamp(10, 1_000)))
    }
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self {
            resolve_ms: 10_000,
            connect_ms: 15_000,
            send_ms: 30_000,
            receive_poll_ms: 500,
            idle_ms: 300_000,
        }
    }
}

/// A WinHTTP transport with one user agent.
#[derive(Debug, Clone)]
pub struct WinHttpTransport {
    agent: Box<str>,
}

impl WinHttpTransport {
    /// Use the given user-agent product string.
    pub fn new(agent: impl Into<String>) -> Self {
        let agent = agent.into();
        let agent = agent.trim();
        Self {
            agent: if agent.is_empty() {
                "Barehand".into()
            } else {
                agent.into()
            },
        }
    }
}

impl Default for WinHttpTransport {
    fn default() -> Self {
        Self::new(concat!("Barehand/", env!("CARGO_PKG_VERSION")))
    }
}

/// A WinHTTP handle closed on drop.
struct Handle(*mut c_void);

impl Handle {
    fn get(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this handle was created by WinHTTP and is not used after this drop.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug)]
enum Notification {
    Sent,
    Headers,
    Available(u32),
    Read(u32),
    SocketRead(u32, i32),
    SocketWritten,
    Error(u32),
}

/// Allocations retained while a cancelled operation is still in flight.
type ClosingBuffers = (Vec<u8>, Option<Arc<Vec<u8>>>);

struct Notifier {
    tx: SyncSender<Notification>,
    websocket: bool,
    // Cancellation can return while Windows is still using either allocation.
    // Move ownership here before closing, without waiting on the callback thread.
    closing: OnceLock<ClosingBuffers>,
}

// The context owns one Arc reference until HANDLE_CLOSING, WinHTTP's final notification. Only
// small completion records cross this boundary; body bytes remain in the request's one buffer.
unsafe extern "system" fn status_callback(
    _handle: *mut c_void,
    context: usize,
    status: u32,
    information: *mut c_void,
    length: u32,
) {
    if context == 0 {
        return;
    }
    let state = context as *const Notifier;
    // SAFETY: the raw Arc reference is installed before any asynchronous operation starts and
    // survives until HANDLE_CLOSING. A local reference also protects overlapping callbacks.
    let state = unsafe {
        Arc::increment_strong_count(state);
        Arc::from_raw(state)
    };
    let notification = match status {
        WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => Notification::Sent,
        WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => Notification::Headers,
        WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE if !information.is_null() && length >= 4 => {
            // SAFETY: DATA_AVAILABLE supplies a DWORD valid for this callback.
            Notification::Available(unsafe { information.cast::<u32>().read_unaligned() })
        }
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE if state.websocket => {
            if information.is_null() || (length as usize) < size_of::<WINHTTP_WEB_SOCKET_STATUS>() {
                return;
            }
            // SAFETY: socket READ_COMPLETE carries a status record, not the data buffer
            // and byte count used by WinHttpReadData. Copy it before returning to Windows.
            let read = unsafe { information.cast::<WINHTTP_WEB_SOCKET_STATUS>().read_unaligned() };
            Notification::SocketRead(read.dwBytesTransferred, read.eBufferType.0)
        }
        WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE if state.websocket => Notification::SocketWritten,
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE => Notification::Read(length),
        WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
            if !information.is_null() && length as usize >= std::mem::size_of::<WINHTTP_ASYNC_RESULT>() =>
        {
            // SAFETY: REQUEST_ERROR supplies a WINHTTP_ASYNC_RESULT valid for this callback.
            Notification::Error(unsafe { information.cast::<WINHTTP_ASYNC_RESULT>().read_unaligned() }.dwError)
        }
        WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING => {
            // SAFETY: this is the one final notification; release the context's raw Arc owner.
            unsafe {
                drop(Arc::from_raw(context as *const Notifier));
            }
            return;
        }
        _ => return,
    };
    // There is one in-flight operation, so at most its completion is queued between waits.
    // Never block an OS callback, including when the receiver is being dropped.
    let _ = state.tx.try_send(notification);
}

/// One request handle. Its buffer and completion channel stay alive until WinHTTP reports
/// HANDLE_CLOSING, after which no callback or write can touch them.
struct AsyncRequest {
    handle: Handle,
    rx: Receiver<Notification>,
    buffer: Vec<u8>,
    body: Option<Arc<Vec<u8>>>,
    notifier: Arc<Notifier>,
}

impl AsyncRequest {
    fn new(handle: Handle) -> Result<Self, HttpError> {
        let flags = WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE
            | WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE
            | WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE
            | WINHTTP_CALLBACK_STATUS_READ_COMPLETE
            | WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
            | WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
            | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;
        // SAFETY: the handle is live and the callback has the WinHTTP ABI.
        let previous = unsafe { WinHttpSetStatusCallback(handle.get(), Some(status_callback), flags, 0) };
        if previous.is_some_and(|callback| callback as usize == usize::MAX) {
            return Err(win_error_context(
                windows::core::Error::from_thread(),
                "could not set the HTTP callback",
            ));
        }
        Self::with_context(false, |context| {
            // SAFETY: WinHTTP copies the context value. The raw Arc owner is released only by the
            // final callback, after all operations and buffer writes have completed.
            if let Err(error) = unsafe {
                WinHttpSetOption(
                    Some(handle.get()),
                    WINHTTP_OPTION_CONTEXT_VALUE,
                    Some(&context.to_ne_bytes()),
                )
            } {
                return Err(win_error_context(error, "could not set the HTTP callback context"));
            }
            Ok(handle)
        })
    }

    // A socket inherits the callback but needs an independent context, since the
    // upgraded request can still receive HANDLE_CLOSING after socket I/O has started.
    fn with_context(
        websocket: bool,
        install: impl FnOnce(usize) -> Result<Handle, HttpError>,
    ) -> Result<Self, HttpError> {
        let (tx, rx) = mpsc::sync_channel(4);
        let notifier = Arc::new(Notifier {
            tx,
            websocket,
            closing: OnceLock::new(),
        });
        let context = Arc::into_raw(notifier.clone()) as usize;
        let handle = install(context).inspect_err(|_| {
            // SAFETY: no operation started and this context was not installed.
            unsafe {
                drop(Arc::from_raw(context as *const Notifier));
            }
        })?;
        Ok(Self {
            handle,
            rx,
            buffer: vec![0; 64 * 1024],
            body: None,
            notifier,
        })
    }

    fn get(&self) -> *mut c_void {
        self.handle.get()
    }

    /// Wait for the pending operation, checking cancellation every poll interval.
    fn wait(
        &self,
        cancel: &CancelToken,
        idle: Duration,
        poll: Duration,
        context: &str,
    ) -> Result<Notification, HttpError> {
        let started = Instant::now();
        loop {
            if cancel.is_cancelled() {
                return Err(HttpError::cancelled());
            }
            let remaining = idle.saturating_sub(started.elapsed());
            let notification = match self.rx.recv_timeout(cancel.limit_wait(poll.min(remaining))) {
                Ok(notification) => notification,
                Err(mpsc::RecvTimeoutError::Timeout) if cancel.is_cancelled() => return Err(HttpError::cancelled()),
                Err(mpsc::RecvTimeoutError::Timeout) if started.elapsed() >= idle => return Err(stalled(context)),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(HttpError::new(
                        HttpErrorKind::Network,
                        format!("{context}: the request closed"),
                    ));
                }
            };
            if cancel.is_cancelled() {
                return Err(HttpError::cancelled());
            }
            // A completion that arrives late still describes this operation; report what it
            // proves instead of an unrelated pairing error.
            if let Notification::Error(code) = notification {
                return Err(classify_win32(code, context.into()));
            }
            return Ok(notification);
        }
    }

    fn read(&mut self, cancel: &CancelToken, deadline: Instant, poll: Duration) -> Result<&[u8], HttpError> {
        const READ: &str = "could not read the HTTP response";
        let remaining = || deadline.saturating_duration_since(Instant::now());
        if remaining().is_zero() {
            return Err(stalled(READ));
        }
        // A larger read can wait for the next packet, hiding an already
        // delivered SSE event from the sink. Query the exact readable size.
        // SAFETY: asynchronous mode reports the count through DATA_AVAILABLE.
        unsafe { WinHttpQueryDataAvailable(self.get(), ptr::null_mut()) }
            .map_err(|error| win_error_context(error, READ))?;
        let want = match self.wait(cancel, remaining(), poll, READ)? {
            Notification::Available(0) => return Ok(&[]),
            Notification::Available(count) => (count as usize).min(self.buffer.len()),
            _ => return Err(unexpected("availability")),
        };
        // SAFETY: no overlapping reads. Drop transfers the allocation to the
        // callback context if WinHTTP still owns the pending operation.
        unsafe {
            WinHttpReadData(
                self.get(),
                self.buffer.as_mut_ptr().cast(),
                want as u32,
                ptr::null_mut(),
            )
        }
        .map_err(|error| win_error_context(error, READ))?;
        match self.wait(cancel, remaining(), poll, READ)? {
            Notification::Read(n) if n as usize <= want => Ok(&self.buffer[..n as usize]),
            _ => Err(unexpected("read")),
        }
    }
}

impl Drop for AsyncRequest {
    fn drop(&mut self) {
        // The handle field drops after this method. A deadline or an arbitrary
        // queued notification is *not* proof that WinHTTP finished with the bytes.
        let _ = self
            .notifier
            .closing
            .set((std::mem::take(&mut self.buffer), self.body.take()));
    }
}

fn stalled(context: &str) -> HttpError {
    HttpError::new(HttpErrorKind::Timeout, format!("{context}: the response stalled"))
}

thread_local! {
    // WinHTTP owns connection pooling. Retain the session, not idle requests,
    // buffers or locks. Taking it out also permits a reentrant sink.
    static SESSION: Cell<Option<Session>> = const { Cell::new(None) };
}

struct Session {
    agent: Box<str>,
    connection: Handle,
    _session: Handle,
    origin: (String, u16, bool),
}

impl Session {
    fn connect(agent: &str, url: &ParsedUrl) -> Result<Self, HttpError> {
        let name = wide(agent);
        // SAFETY: the agent string is NUL terminated and live for the call.
        let session = unsafe {
            WinHttpOpen(
                PCWSTR(name.as_ptr()),
                // Resolve per destination with the user's proxy/PAC and bypass policy.
                // No direct-session retry if that policy fails.
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                WINHTTP_FLAG_ASYNC,
            )
        };
        if session.is_null() {
            // SAFETY: GetLastError has no preconditions.
            let code = unsafe { GetLastError() }.0;
            return Err(classify_win32(code, "could not start an HTTP session".into()));
        }
        let session = Handle(session);
        let host = wide(&url.host);
        // Keep the parent connection live through WebSocketCompleteUpgrade. A child
        // HTTP request can finish on a closed parent but cannot create the new handle.
        // SAFETY: the session is live and host is NUL terminated.
        let connection = unsafe { WinHttpConnect(session.get(), PCWSTR(host.as_ptr()), url.port, 0) };
        if connection.is_null() {
            // SAFETY: the failing call sets the thread's last error.
            let code = unsafe { GetLastError() }.0;
            return Err(classify_win32(code, format!("could not connect to {}", url.host)));
        }
        Ok(Self {
            agent: agent.into(),
            connection: Handle(connection),
            _session: session,
            origin: (url.host.clone(), url.port, url.secure),
        })
    }

    /// Open one request on this session's connection.
    fn open(&self, method: &str, url: &ParsedUrl, timeouts: HttpTimeouts) -> Result<AsyncRequest, HttpError> {
        let method = wide(method);
        let target = wide(&url.target);
        let flags = if url.secure {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        // SAFETY: every string is NUL terminated and live for its call; the session is live.
        unsafe {
            let handle = WinHttpOpenRequest(
                self.connection.get(),
                PCWSTR(method.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                ptr::null(),
                flags,
            );
            if handle.is_null() {
                // SAFETY: GetLastError has no preconditions.
                let code = GetLastError().0;
                return Err(classify_win32(code, "could not create the HTTP request".into()));
            }
            let request = AsyncRequest::new(Handle(handle))?;
            request.configure(timeouts)?;
            Ok(request)
        }
    }
}

/// The parsed request, validated once before any handle exists.
struct Prepared {
    url: ParsedUrl,
    method: String,
    /// WinHttpSendRequest takes a counted UTF-16 slice, without a trailing NUL.
    headers: Vec<u16>,
    follow_redirects: bool,
}

impl Prepared {
    fn parse(request: &HttpRequest) -> Result<Self, HttpError> {
        let url = parse_url(&request.url)?;
        let method = if request.method.trim().is_empty() {
            "GET".to_owned()
        } else {
            request.method.trim().to_ascii_uppercase()
        };
        if !method.bytes().all(|b| b.is_ascii_uppercase() || b == b'-') {
            return Err(HttpError::new(
                HttpErrorKind::InvalidRequest,
                "the HTTP method contains invalid characters",
            ));
        }
        let mut headers = Vec::with_capacity(request.headers.iter().map(|(n, v)| n.len() + v.len() + 4).sum());
        for (name, value) in &request.headers {
            validate_header(name, value)?;
            headers.extend(name.encode_utf16());
            headers.extend([b':' as u16, b' ' as u16]);
            headers.extend(value.encode_utf16());
            headers.extend([b'\r' as u16, b'\n' as u16]);
        }
        Ok(Self {
            url,
            method,
            headers,
            follow_redirects: request.follow_redirects,
        })
    }
}

impl Transport for WinHttpTransport {
    fn upgrade(&self, request: &HttpRequest, cancel: &CancelToken) -> Result<crate::Upgrade, HttpError> {
        websocket::connect(&self.agent, request, cancel)
    }

    fn send(&self, request: &HttpRequest, cancel: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
        let prepared = Prepared::parse(request)?;
        let url = &prepared.url;
        let mut cached = SESSION.take().filter(|s| {
            s.agent == self.agent && s.origin.0 == url.host && s.origin.1 == url.port && s.origin.2 == url.secure
        });
        loop {
            if cancel.is_cancelled() {
                return Err(HttpError::cancelled());
            }
            // No received bytes is not evidence that the server didn't execute a
            // POST. Reconnect once only for a safe read before its first callback.
            let mut reconnect = cached.is_some() && matches!(prepared.method.as_str(), "GET" | "HEAD");
            let session = match cached.take() {
                Some(session) => session,
                None => Session::connect(&self.agent, url)?,
            };
            let error = match self.exchange(&session, &prepared, request, cancel, sink, &mut reconnect) {
                Ok(()) => {
                    SESSION.set(Some(session));
                    return Ok(());
                }
                Err(error) => error,
            };
            if cancel.is_cancelled() {
                return Err(HttpError::cancelled());
            }
            if !reconnect || error.kind != HttpErrorKind::Network {
                return Err(error);
            }
        }
    }
}

impl WinHttpTransport {
    /// One exchange: open the request on the session's connection, send it, and stream the
    /// response. The handle is closed on every exit, returning or discarding its socket.
    fn exchange(
        &self,
        session: &Session,
        prepared: &Prepared,
        request: &HttpRequest,
        cancel: &CancelToken,
        sink: &mut dyn ResponseSink,
        reconnect: &mut bool,
    ) -> Result<(), HttpError> {
        let mut handle = start_request(session, prepared, request, cancel, false)?;
        let idle = request.timeouts.idle();
        let poll = request.timeouts.poll();
        *reconnect = false;
        let status = query_status(handle.get())?;
        let headers = query_headers(handle.get())?;
        let expected = body_length(&prepared.method, status, &headers)?;
        let mut received = 0u64;
        sink.on_head(status, &headers)?;
        // Allow a slow SSE stream to continue indefinitely, but don't let a
        // one-byte trickle reset the deadline. Credit depends on bytes, not
        // network packetization. Never accumulate more than one idle window.
        let mut deadline = Instant::now() + idle;
        loop {
            if cancel.is_cancelled() {
                return Err(HttpError::cancelled());
            }
            let read_by = sink.idle_since().map_or(deadline, |last| deadline.min(last + idle));
            let bytes = handle
                .read(cancel, read_by, poll)
                .map_err(|error| error.with_partial(received > 0))?;
            if bytes.is_empty() {
                break;
            }
            received = received.saturating_add(bytes.len() as u64);
            sink.on_data(bytes)?;
            // A sustained 20 B/s replenishes the allowance. A stalled
            // connection still times out within one idle interval.
            deadline = (deadline + Duration::from_millis(bytes.len() as u64 * 50)).min(Instant::now() + idle);
        }
        if cancel.is_cancelled() {
            return Err(HttpError::cancelled());
        }
        if expected.is_some_and(|length| received != length) {
            // Length-checked EOF is a disconnect, not a complete document.
            return Err(HttpError::new(
                HttpErrorKind::Network,
                "the connection closed before the complete HTTP response arrived",
            )
            .with_partial(received > 0));
        }
        sink.on_end()
    }
}

fn start_request(
    session: &Session,
    prepared: &Prepared,
    request: &HttpRequest,
    cancel: &CancelToken,
    upgrade: bool,
) -> Result<AsyncRequest, HttpError> {
    let body = request.body.as_deref().map_or(&[][..], Vec::as_slice);
    if body.len() > u32::MAX as usize {
        return Err(HttpError::new(
            HttpErrorKind::InvalidRequest,
            "the request body is larger than WinHTTP accepts",
        ));
    }
    let mut handle = session.open(&prepared.method, &prepared.url, request.timeouts)?;
    let idle = request.timeouts.idle();
    let poll = request.timeouts.poll();
    if upgrade {
        // SAFETY: WinHTTP expects a live, unsent GET and no option buffer.
        unsafe { WinHttpSetOption(Some(handle.get()), WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, None) }
            .map_err(|error| win_error_context(error, "could not enable WebSocket upgrade"))?;
    }
    if !prepared.follow_redirects || upgrade {
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_le_bytes();
        // SAFETY: the request is live and the policy buffer covers the call.
        if let Err(error) =
            unsafe { WinHttpSetOption(Some(handle.get()), WINHTTP_OPTION_REDIRECT_POLICY, Some(&policy)) }
        {
            return Err(win_error_context(error, "could not disable HTTP redirects"));
        }
    }
    if cancel.is_cancelled() {
        return Err(HttpError::cancelled());
    }
    handle.body.clone_from(&request.body);
    let body_pointer = if body.is_empty() {
        None
    } else {
        Some(body.as_ptr().cast::<c_void>())
    };
    // SAFETY: the request is live, the header bytes are valid for their length (the
    // windows-rs wrapper derives it from the slice), and the body pointer is null or
    // covers exactly `body.len()` bytes.
    unsafe {
        WinHttpSendRequest(
            handle.get(),
            Some(&prepared.headers),
            body_pointer,
            body.len() as u32,
            body.len() as u32,
            Arc::as_ptr(&handle.notifier) as usize,
        )
    }
    .map_err(|error| win_error_context(error, "could not send the HTTP request"))?;
    match handle.wait(cancel, idle, poll, "could not send the HTTP request")? {
        Notification::Sent => {}
        _ => return Err(unexpected("send")),
    }
    // SAFETY: the request is live and asynchronous mode takes no result pointer.
    unsafe { WinHttpReceiveResponse(handle.get(), ptr::null_mut()) }
        .map_err(|error| win_error_context(error, "could not receive the HTTP response"))?;
    match handle.wait(cancel, idle, poll, "could not receive the HTTP response")? {
        Notification::Headers => {}
        _ => return Err(unexpected("header")),
    }
    handle.body = None;
    Ok(handle)
}

fn unexpected(operation: &str) -> HttpError {
    HttpError::new(
        HttpErrorKind::Protocol,
        format!("unexpected HTTP {operation} completion"),
    )
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn phase_ms(ms: u32) -> i32 {
    ms.min(i32::MAX as u32) as i32
}

fn win_error(error: windows::core::Error) -> HttpError {
    classify_win32(error.code().0 as u32, error.message())
}

fn win_error_context(error: windows::core::Error, context: &str) -> HttpError {
    let mut mapped = win_error(error);
    mapped.message = format!("{context}: {}", mapped.message);
    mapped
}

impl AsyncRequest {
    /// Apply the per-phase timeouts to this handle's connection.
    fn configure(&self, timeouts: HttpTimeouts) -> Result<(), HttpError> {
        // SAFETY: the request is live.
        unsafe {
            WinHttpSetTimeouts(
                self.get(),
                phase_ms(timeouts.resolve_ms),
                phase_ms(timeouts.connect_ms),
                phase_ms(timeouts.send_ms),
                phase_ms(timeouts.idle_ms.clamp(1_000, 86_400_000)),
            )
        }
        .map_err(|error| win_error_context(error, "could not set the HTTP timeouts"))
    }
}

/// Validation for user-entered model bases, not OAuth or MCP URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelBaseError {
    /// Not a base URL: for example, userinfo or a query was supplied.
    Invalid,
    /// A public endpoint must protect credentials and messages in transit.
    RequiresHttps,
}

/// Validate a model address without DNS or network I/O. LAN names are a trust
/// decision by the user, not a guarantee about the IP a resolver will return.
pub fn validate_model_base(url: &str) -> Result<(), ModelBaseError> {
    if url.contains(['?', '#']) {
        return Err(ModelBaseError::Invalid);
    }
    let parts = split_url(url).map_err(|_| ModelBaseError::Invalid)?;
    if !parts.secure && !local_model_host(parts.host) {
        return Err(ModelBaseError::RequiresHttps);
    }
    Ok(())
}

/// Literal loopback, private or link-local address, including IPv4 mapped into IPv6.
pub fn local_ip(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        std::net::IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

fn local_model_host(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    if let Ok(ip) = name.parse() {
        return local_ip(ip);
    }
    if !name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    }) {
        return false;
    }
    if let Some((_, suffix)) = name.rsplit_once('.') {
        return ["localhost", "local", "internal"]
            .iter()
            .any(|s| suffix.eq_ignore_ascii_case(s));
    }
    // WinHTTP accepts several legacy integer spellings of public IPv4 addresses.
    !name.bytes().all(|c| c.is_ascii_digit())
        && !name
            .strip_prefix("0x")
            .or_else(|| name.strip_prefix("0X"))
            .is_some_and(|rest| rest.bytes().all(|c| c.is_ascii_hexdigit()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UrlParts<S> {
    secure: bool,
    host: S,
    port: u16,
    target: S,
}

type ParsedUrl = UrlParts<String>;

fn parse_url(url: &str) -> Result<ParsedUrl, HttpError> {
    let UrlParts {
        secure,
        host,
        port,
        target,
    } = split_url(url)?;
    let target = if target.starts_with('/') {
        target.to_owned()
    } else {
        format!("/{target}")
    };
    Ok(ParsedUrl {
        secure,
        host: host.to_owned(),
        port,
        target,
    })
}

fn split_url(url: &str) -> Result<UrlParts<&str>, HttpError> {
    let url = url.trim();
    let invalid = |message: &str| HttpError::new(HttpErrorKind::InvalidRequest, message);
    if url.is_empty() {
        return Err(invalid("the URL is empty"));
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(invalid("the URL contains whitespace or control characters"));
    }
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| invalid("the URL needs an http:// or https:// scheme"))?;
    let secure = if scheme.eq_ignore_ascii_case("https") {
        true
    } else if scheme.eq_ignore_ascii_case("http") {
        false
    } else {
        return Err(invalid("only http:// and https:// URLs are supported"));
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, target) = match rest.find(['/', '?']) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(invalid("the URL has no host"));
    }
    if authority.contains('@') {
        return Err(invalid(
            "credentials in a URL are not accepted; use an Authorization header",
        ));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| invalid("the IPv6 host is missing its closing bracket"))?;
        let host = &stripped[..end];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(invalid("the URL has an invalid IPv6 host"));
        }
        let after = &stripped[end + 1..];
        let port = if after.is_empty() {
            if secure { 443 } else { 80 }
        } else {
            let digits = after
                .strip_prefix(':')
                .ok_or_else(|| invalid("junk after the IPv6 host"))?;
            parse_port(digits)?
        };
        (host, port)
    } else if authority.matches(':').count() > 1 {
        return Err(invalid("an IPv6 host must be written in brackets"));
    } else if let Some((host, digits)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err(invalid("the URL has no host"));
        }
        (host, parse_port(digits)?)
    } else {
        (authority, if secure { 443 } else { 80 })
    };
    if host.is_empty() || host.contains(['\\', '[', ']']) {
        return Err(invalid("the URL has an invalid host"));
    }
    Ok(UrlParts {
        secure,
        host,
        port,
        target,
    })
}

fn parse_port(digits: &str) -> Result<u16, HttpError> {
    if digits.is_empty() || digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HttpError::new(
            HttpErrorKind::InvalidRequest,
            "the URL port is not a number from 1 to 65535",
        ));
    }
    let port: u32 = digits
        .parse()
        .map_err(|_| HttpError::new(HttpErrorKind::InvalidRequest, "the URL port is invalid"))?;
    if port == 0 || port > u16::MAX as u32 {
        return Err(HttpError::new(
            HttpErrorKind::InvalidRequest,
            "the URL port is not a number from 1 to 65535",
        ));
    }
    Ok(port as u16)
}

fn validate_header(name: &str, value: &str) -> Result<(), HttpError> {
    let invalid = |message: String| Err(HttpError::new(HttpErrorKind::InvalidRequest, message));
    // RFC 9110 field-name is an ASCII token. In values horizontal tab is
    // permitted, other ASCII controls are not. Never echo a credential value.
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    {
        return invalid(format!("invalid header name {name:?}"));
    }
    if value.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
        return invalid(format!("header {name} contains a control character"));
    }
    Ok(())
}

fn query_status(request: *mut c_void) -> Result<u16, HttpError> {
    let mut status: u32 = 0;
    let mut length = std::mem::size_of::<u32>() as u32;
    // SAFETY: the pointer and length describe a live u32 for the duration of the call.
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut length,
            ptr::null_mut(),
        )
    }
    .map_err(|error| win_error_context(error, "could not read the HTTP status"))?;
    Ok(status as u16)
}

fn query_headers(request: *mut c_void) -> Result<Vec<(String, String)>, HttpError> {
    // Common responses fit on the stack. WinHTTP reports the exact byte
    // count (including the terminating NUL) on ERROR_INSUFFICIENT_BUFFER.
    let mut small = [0u16; 1024];
    let mut large = Vec::new();
    let text = loop {
        let buffer: &mut [u16] = if large.is_empty() { &mut small } else { &mut large };
        let mut length = std::mem::size_of_val(buffer) as u32;
        // SAFETY: length describes the entire writable slice in bytes.
        let result = unsafe {
            WinHttpQueryHeaders(
                request,
                WINHTTP_QUERY_RAW_HEADERS_CRLF,
                PCWSTR::null(),
                Some(buffer.as_mut_ptr().cast()),
                &mut length,
                ptr::null_mut(),
            )
        };
        if let Err(error) = result {
            let mut error = win_error_context(error, "could not read the HTTP headers (64 KiB limit)");
            if error.win32 == Some(122) {
                if large.is_empty() && (2049..=65536).contains(&length) {
                    large.resize((length as usize).div_ceil(2), 0);
                    continue;
                }
                // Lost framing, Retry-After or session identity is not a network outage.
                error.kind = HttpErrorKind::Protocol;
            }
            return Err(error);
        }
        break String::from_utf16_lossy(&buffer[..length as usize / 2]);
    };
    let mut headers = Vec::new();
    for line in text.trim_end_matches('\0').split("\r\n").skip(1) {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    Ok(headers)
}

/// WinHTTP can report ordinary EOF for a short Content-Length body. Do not let consumers
/// commit that prefix as a complete JSON/document. Transfer-Encoding owns chunked framing;
/// HEAD and bodyless statuses describe metadata, not bytes to be received.
fn body_length(method: &str, status: u16, headers: &[(String, String)]) -> Result<Option<u64>, HttpError> {
    if method == "HEAD"
        || status < 200
        || matches!(status, 204 | 304)
        || headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Ok(None);
    }
    let mut length = None;
    for (_, value) in headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        for field in value.split(',').map(str::trim) {
            let parsed = (!field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()))
                .then(|| field.parse::<u64>().ok())
                .flatten()
                .ok_or_else(|| HttpError::new(HttpErrorKind::Protocol, "invalid HTTP Content-Length"))?;
            if length.is_some_and(|previous| previous != parsed) {
                return Err(HttpError::new(
                    HttpErrorKind::Protocol,
                    "conflicting HTTP Content-Length values",
                ));
            }
            length = Some(parsed);
        }
    }
    Ok(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_model_bases_are_local_and_unambiguous() {
        for host in [
            "127.0.0.1",
            "[::1]",
            "[::ffff:192.168.0.2]",
            "[fc00::1]",
            "[fe80::1]",
            "169.254.3.2",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.0.1",
            "gpu-box",
            "A.Local.",
            "llm.INTERNAL",
            "foo.localhost",
        ] {
            assert_eq!(
                validate_model_base(&format!("http://{host}:11434/v1")),
                Ok(()),
                "{host}"
            );
        }
        for host in [
            "8.8.8.8",
            "134744072",
            "0X08080808",
            "8.8",
            "[::ffff:8.8.8.8]",
            "example.com",
            "local.example.net",
            "..local",
            "[localhost]",
            "[::1]junk",
            "localhost@elsewhere",
            "foo%2ecom",
            "example.com\\localhost",
        ] {
            assert!(validate_model_base(&format!("http://{host}/v1")).is_err(), "{host}");
        }
        assert!(validate_model_base("https://api.example.org/v1").is_ok());
        for url in [
            "https://host#frag",
            "https://host?x",
            "https://user@host",
            "https://host:0",
            "ftp://gpu",
        ] {
            assert_eq!(validate_model_base(url), Err(ModelBaseError::Invalid));
        }
    }

    #[test]
    fn request_headers_are_counted_utf16_with_no_terminating_nul() {
        let mut request = HttpRequest::get("hTtPs://example.invalid").header("X-Test", "你好 🌎");
        let prepared = Prepared::parse(&request).unwrap();
        assert!(prepared.url.secure);
        assert_eq!(
            String::from_utf16(&prepared.headers).unwrap(),
            "Accept: application/json\r\nX-Test: 你好 🌎\r\n"
        );
        request.headers.clear();
        assert!(Prepared::parse(&request).unwrap().headers.is_empty());
    }

    #[test]
    fn urls_split_into_connection_and_target() {
        let p = parse_url("https://api.openai.com/v1/responses?x=1#frag").unwrap();
        assert!(p.secure);
        assert_eq!(p.host, "api.openai.com");
        assert_eq!(p.port, 443);
        assert_eq!(p.target, "/v1/responses?x=1");
        let p = parse_url("http://127.0.0.1:11434/v1/chat").unwrap();
        assert!(!p.secure);
        assert_eq!(p.host, "127.0.0.1");
        assert_eq!(p.port, 11434);
        let p = parse_url("https://example.com?q=1").unwrap();
        assert_eq!(p.target, "/?q=1");
        let p = parse_url("https://example.com").unwrap();
        assert_eq!(p.target, "/");
    }

    #[test]
    fn bad_urls_and_headers_are_refused() {
        assert!(parse_url("").is_err());
        assert!(parse_url("ftp://example.com").is_err());
        assert!(parse_url("https://user:pass@example.com").is_err());
        assert!(parse_url("https://example.com:0/").is_err());
        assert!(parse_url("https://example.com:99999/").is_err());
        assert!(parse_url("https://example.com/a b").is_err());
        assert!(parse_url("https://exa mple.com").is_err());
        assert!(validate_header("X-Test", "a\r\nb").is_err());
        assert!(validate_header("Bad:Name", "v").is_err());
        assert!(validate_header("X-Test", "value").is_ok());
        for name in ["", "X/Y", "x@y", "(a)", "名", "X\tName"] {
            assert!(validate_header(name, "value").is_err());
        }
        for value in ["secret\u{7f}", "secret\u{1b}", "secret\u{b}"] {
            assert!(
                !validate_header("Authorization", value)
                    .unwrap_err()
                    .to_string()
                    .contains("secret")
            );
        }
        assert!(validate_header("X-Test_2", "a\tb").is_ok());
    }

    #[test]
    fn ipv6_hosts_keep_their_address() {
        let p = parse_url("http://[::1]:8080/v1").unwrap();
        assert_eq!(p.host, "::1");
        assert_eq!(p.port, 8080);
        assert!(parse_url("http://::1/v1").is_err());
    }
    struct BytesSink {
        status: u16,
        body: Vec<u8>,
    }

    impl ResponseSink for BytesSink {
        fn on_head(&mut self, status: u16, _headers: &[(String, String)]) -> Result<(), HttpError> {
            self.status = status;
            Ok(())
        }
        fn on_data(&mut self, bytes: &[u8]) -> Result<(), HttpError> {
            self.body.extend_from_slice(bytes);
            Ok(())
        }
    }

    fn local_server(reply: impl FnOnce(std::net::TcpStream) + Send + 'static) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/test", listener.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            reply(stream);
        });
        (url, thread)
    }

    #[test]
    fn async_reads_survive_silence_longer_than_the_cancellation_poll() {
        use std::io::Write;
        let (url, server) = local_server(|mut stream| {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\none")
                .unwrap();
            std::thread::sleep(Duration::from_millis(350));
            stream.write_all(b"two").unwrap();
        });
        let mut request = HttpRequest::get(url);
        request.timeouts.receive_poll_ms = 20;
        request.timeouts.idle_ms = 3000;
        let mut sink = BytesSink {
            status: 0,
            body: Vec::new(),
        };
        WinHttpTransport::default()
            .send(&request, &CancelToken::new(), &mut sink)
            .unwrap();
        server.join().unwrap();
        assert_eq!(sink.status, 200);
        assert_eq!(sink.body, b"onetwo");
    }

    #[test]
    fn cancellation_aborts_a_pending_header_receive() {
        let (url, server) = local_server(|_stream| {
            std::thread::sleep(Duration::from_millis(1200));
        });
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stop.cancel();
        });
        let mut request = HttpRequest::get(url);
        request.timeouts.receive_poll_ms = 20;
        let mut sink = BytesSink {
            status: 0,
            body: Vec::new(),
        };
        let started = Instant::now();
        let error = WinHttpTransport::default()
            .send(&request, &cancel, &mut sink)
            .unwrap_err();
        assert_eq!(error.kind, HttpErrorKind::Cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancellation took {:?}",
            started.elapsed()
        );
        canceller.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn cancellation_aborts_a_pending_body_read() {
        use std::io::Write;
        let (url, server) = local_server(|mut stream| {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx")
                .unwrap();
            std::thread::sleep(Duration::from_millis(1200));
        });
        struct StopSink(CancelToken);
        impl ResponseSink for StopSink {
            fn on_head(&mut self, _: u16, _: &[(String, String)]) -> Result<(), HttpError> {
                Ok(())
            }
            fn on_data(&mut self, _: &[u8]) -> Result<(), HttpError> {
                let cancel = self.0.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(100));
                    cancel.cancel();
                });
                Ok(())
            }
        }
        let cancel = CancelToken::new();
        let mut request = HttpRequest::get(url);
        request.timeouts.receive_poll_ms = 20;
        let started = Instant::now();
        let error = WinHttpTransport::default()
            .send(&request, &cancel, &mut StopSink(cancel.clone()))
            .unwrap_err();
        assert_eq!(error.kind, HttpErrorKind::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(1));
        server.join().unwrap();
    }

    #[test]
    fn malformed_chunked_body_is_not_silently_accepted_as_eof() {
        use std::io::Write;
        let (url, server) = local_server(|mut stream| {
            stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\none\r\nNOT-A-CHUNK\r\n").unwrap();
        });
        let mut sink = BytesSink {
            status: 0,
            body: Vec::new(),
        };
        let result = WinHttpTransport::default().send(&HttpRequest::get(url), &CancelToken::new(), &mut sink);
        server.join().unwrap();
        assert!(result.is_err(), "malformed chunked framing was accepted");
    }
    #[test]
    fn a_sink_rejection_aborts_the_request_without_calling_end() {
        use std::io::Write;
        let (url, server) = local_server(|mut stream| {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx")
                .unwrap();
            std::thread::sleep(Duration::from_millis(1200));
        });
        struct Reject;
        impl ResponseSink for Reject {
            fn on_head(&mut self, _: u16, _: &[(String, String)]) -> Result<(), HttpError> {
                Ok(())
            }
            fn on_data(&mut self, _: &[u8]) -> Result<(), HttpError> {
                Err(HttpError::new(HttpErrorKind::Sink, "enough"))
            }
            fn on_end(&mut self) -> Result<(), HttpError> {
                panic!("on_end after rejection");
            }
        }
        let started = Instant::now();
        let error = WinHttpTransport::default()
            .send(&HttpRequest::get(url), &CancelToken::new(), &mut Reject)
            .unwrap_err();
        assert_eq!(error.kind, HttpErrorKind::Sink);
        assert!(started.elapsed() < Duration::from_secs(1));
        server.join().unwrap();
    }

    #[test]
    fn an_idle_deadline_ends_the_request_instead_of_spinning_on_a_dead_handle() {
        let (url, server) = local_server(|_stream| {
            std::thread::sleep(Duration::from_millis(2000));
        });
        let mut request = HttpRequest::get(url);
        request.timeouts.idle_ms = 1000;
        request.timeouts.receive_poll_ms = 20;
        let started = Instant::now();
        let error = WinHttpTransport::default()
            .send(
                &request,
                &CancelToken::new(),
                &mut BytesSink {
                    status: 0,
                    body: vec![],
                },
            )
            .unwrap_err();
        assert_eq!(error.kind, HttpErrorKind::Timeout);
        assert!(started.elapsed() < Duration::from_millis(1800));
        server.join().unwrap();
    }

    #[test]
    fn slow_but_progressing_stream_can_outlive_the_idle_window() {
        use std::io::Write;
        let (url, server) = local_server(|mut stream| {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 96\r\nConnection: close\r\n\r\n")
                .unwrap();
            for _ in 0..6 {
                std::thread::sleep(Duration::from_millis(240));
                stream.write_all(b"data: progress\n\n").unwrap();
            }
        });
        let mut request = HttpRequest::get(url);
        request.timeouts.idle_ms = 1_000;
        let mut sink = BytesSink {
            status: 0,
            body: Vec::new(),
        };
        WinHttpTransport::default()
            .send(&request, &CancelToken::new(), &mut sink)
            .unwrap();
        assert_eq!(sink.body, b"data: progress\n\n".repeat(6));
        server.join().unwrap();
    }

    #[test]
    fn an_ordinary_callback_cannot_free_cancelled_io_buffers() {
        let (tx, rx) = mpsc::sync_channel(1);
        let notifier = Arc::new(Notifier {
            tx,
            websocket: false,
            closing: OnceLock::new(),
        });
        let context = Arc::into_raw(notifier.clone()) as usize;
        let body = Arc::new(vec![9; 128]);
        let weak = Arc::downgrade(&body);
        drop(AsyncRequest {
            handle: Handle(ptr::null_mut()),
            rx,
            notifier,
            body: Some(body),
            buffer: vec![0; 128],
        });
        // SAFETY: the test holds WinHTTP's raw Arc and sends the final callback once.
        unsafe {
            status_callback(
                ptr::null_mut(),
                context,
                WINHTTP_CALLBACK_STATUS_READ_COMPLETE,
                ptr::null_mut(),
                8,
            );
            assert!(weak.upgrade().is_some());
            status_callback(
                ptr::null_mut(),
                context,
                WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
                ptr::null_mut(),
                0,
            );
        }
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn a_trickling_body_ends_instead_of_lasting_forever() {
        use std::io::Write;
        // One byte every 300 ms: each read completes and restarts the per-operation deadline, so
        // the transfer would last two minutes. Only the body budget ends it.
        let (url, server) = local_server(|mut stream| {
            // No declared length, so the body lasts as long as the server keeps writing.
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
            for _ in 0..400 {
                if stream.write_all(b"x").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        let mut request = HttpRequest::get(url);
        request.timeouts.idle_ms = 1_000;
        request.timeouts.receive_poll_ms = 20;
        let started = Instant::now();
        let mut sink = BytesSink {
            status: 0,
            body: Vec::new(),
        };
        let error = WinHttpTransport::default()
            .send(&request, &CancelToken::new(), &mut sink)
            .unwrap_err();
        assert_eq!(error.kind, HttpErrorKind::Timeout, "{error:?}");
        assert!(error.partial && !error.retryable(), "a partial body must not replay");
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
        let _ = server.join();
    }

    #[test]
    fn an_async_request_can_be_closed_before_any_operation_starts() {
        // Exercise setup/teardown directly: cancellation or an option failure can return after
        // callback registration but before SendRequest, so HANDLE_CLOSING must still arrive.
        let agent = wide("Barehand-test");
        let host = wide("127.0.0.1");
        let method = wide("GET");
        let target = wide("/");
        // SAFETY: all handles are checked, strings are terminated and guards close in reverse.
        unsafe {
            let session = Handle(WinHttpOpen(
                PCWSTR(agent.as_ptr()),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                WINHTTP_FLAG_ASYNC,
            ));
            assert!(!session.get().is_null());
            let connect = Handle(WinHttpConnect(session.get(), PCWSTR(host.as_ptr()), 80, 0));
            assert!(!connect.get().is_null());
            let handle = Handle(WinHttpOpenRequest(
                connect.get(),
                PCWSTR(method.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                ptr::null(),
                WINHTTP_OPEN_REQUEST_FLAGS(0),
            ));
            assert!(!handle.get().is_null());
            drop(AsyncRequest::new(handle).unwrap());
        }
    }

    #[test]
    fn a_short_content_length_body_is_a_disconnect_not_a_successful_end() {
        use std::io::Write;
        let (url, server) = local_server(|mut stream| {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial")
                .unwrap();
        });
        struct Partial {
            bytes: Vec<u8>,
            ended: bool,
        }
        impl ResponseSink for Partial {
            fn on_head(&mut self, _: u16, _: &[(String, String)]) -> Result<(), HttpError> {
                Ok(())
            }
            fn on_data(&mut self, bytes: &[u8]) -> Result<(), HttpError> {
                self.bytes.extend_from_slice(bytes);
                Ok(())
            }
            fn on_end(&mut self) -> Result<(), HttpError> {
                self.ended = true;
                Ok(())
            }
        }
        let mut sink = Partial {
            bytes: vec![],
            ended: false,
        };
        let result = WinHttpTransport::default().send(&HttpRequest::get(url), &CancelToken::new(), &mut sink);
        server.join().unwrap();
        assert!(result.is_err(), "short Content-Length was accepted as complete");
        assert!(!sink.ended, "on_end must not commit a truncated document");
    }

    #[test]
    fn content_length_policy_respects_bodyless_and_chunked_responses() {
        let headers = vec![("Content-Length".into(), "42".into())];
        assert_eq!(body_length("GET", 200, &headers).unwrap(), Some(42));
        for (method, status) in [("HEAD", 200), ("GET", 204), ("GET", 304)] {
            assert_eq!(body_length(method, status, &headers).unwrap(), None);
        }
        let chunked = vec![("Transfer-Encoding".into(), "chunked".into()), headers[0].clone()];
        assert_eq!(body_length("GET", 200, &chunked).unwrap(), None);
        for value in ["-1", "+1", "", "1, 2", "18446744073709551616"] {
            assert!(body_length("GET", 200, &[("content-length".into(), value.into())]).is_err());
        }
        assert_eq!(
            body_length("GET", 200, &[("content-length".into(), "42, 42".into())]).unwrap(),
            Some(42)
        );
    }

    #[test]
    fn head_metadata_does_not_require_a_response_body() {
        use std::io::Write;
        let (url, server) = local_server(|mut stream| {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let mut request = HttpRequest::get(url);
        request.method = "HEAD".into();
        let mut sink = BytesSink {
            status: 0,
            body: vec![],
        };
        WinHttpTransport::default()
            .send(&request, &CancelToken::new(), &mut sink)
            .unwrap();
        server.join().unwrap();
        assert!(sink.body.is_empty());
        assert_eq!(sink.status, 200);
    }
    #[test]
    fn headers_beyond_inline_storage_retain_framing_and_retry_after() {
        use std::io::Write;
        let (url, server) = local_server(|mut stream| {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nX-Large: {}\r\nRetry-After: 17\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                "x".repeat(8192)
            )
            .unwrap();
        });
        struct Check;
        impl ResponseSink for Check {
            fn on_head(&mut self, status: u16, headers: &[(String, String)]) -> Result<(), HttpError> {
                assert_eq!(status, 200);
                assert!(
                    headers
                        .iter()
                        .any(|(name, value)| name == "x-large" && value.len() == 8192)
                );
                assert!(
                    headers
                        .iter()
                        .any(|(name, value)| name == "retry-after" && value == "17")
                );
                assert_eq!(body_length("GET", status, headers)?, Some(2));
                Ok(())
            }
            fn on_data(&mut self, _: &[u8]) -> Result<(), HttpError> {
                Ok(())
            }
        }
        WinHttpTransport::default()
            .send(&HttpRequest::get(url), &CancelToken::new(), &mut Check)
            .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn header_budget_failures_do_not_retry_as_network_outages() {
        use std::io::Write;
        // 40 KiB fits WinHTTP's ordinary header limit but not our UTF-16 query buffer;
        // 100 KiB exceeds WinHTTP's own limit. Neither can be fixed by reconnecting.
        for size in [40 * 1024, 100 * 1024] {
            let (url, server) = local_server(move |mut stream| {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nX-Large: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "x".repeat(size)
                );
                let _ = stream.write_all(head.as_bytes());
            });
            let mut sink = BytesSink {
                status: 0,
                body: vec![],
            };
            let error = WinHttpTransport::default()
                .send(&HttpRequest::get(url), &CancelToken::new(), &mut sink)
                .unwrap_err();
            server.join().unwrap();
            assert_eq!(error.kind, HttpErrorKind::Protocol, "size {size}: {error:?}");
            assert!(!error.retryable());
            assert_eq!(sink.status, 0, "oversized headers must not reach the consumer");
        }
    }
}

#[cfg(test)]
mod pool_probe {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Body(Vec<u8>);

    impl ResponseSink for Body {
        fn on_head(&mut self, _: u16, _: &[(String, String)]) -> Result<(), HttpError> {
            Ok(())
        }

        fn on_data(&mut self, data: &[u8]) -> Result<(), HttpError> {
            self.0.extend_from_slice(data);
            Ok(())
        }
    }

    /// Read one request head from an open HTTP/1.1 connection.
    fn read_request(stream: &mut TcpStream) -> bool {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match stream.read(&mut byte) {
                Ok(0) | Err(_) => return false,
                Ok(_) => head.push(byte[0]),
            }
            if head.ends_with(b"\r\n\r\n") {
                return true;
            }
        }
    }

    /// Keep the socket open and answer requests until the client closes it, so the pool's own
    /// reuse decision is the only reason a connection would not be reused.
    fn serve(mut stream: TcpStream, served: &AtomicUsize) {
        loop {
            if !read_request(&mut stream) {
                return;
            }
            if stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok")
                .is_err()
            {
                return;
            }
            served.fetch_add(1, Ordering::SeqCst);
        }
    }

    // The probe counts accepted TCP connections for a fixed number of HTTP requests. A pool
    // that reuses one connection accepts one; one that reconnects per request accepts each.
    #[test]
    fn sequential_requests_reuse_one_connection() {
        const REQUESTS: usize = 6;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/probe", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicUsize::new(0));
        let answers = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        let served_answers = Arc::clone(&answers);
        let _server = std::thread::spawn(move || {
            // One worker per accepted connection: the client may have several open at once.
            loop {
                let Ok((stream, _)) = listener.accept() else {
                    continue;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                let served = Arc::clone(&served_answers);
                std::thread::spawn(move || serve(stream, &served));
            }
        });
        for _ in 0..REQUESTS {
            let mut request = HttpRequest::get(url.clone());
            request.timeouts.idle_ms = 3_000;
            request.timeouts.receive_poll_ms = 20;
            let mut sink = Body(Vec::new());
            WinHttpTransport::default()
                .send(&request, &CancelToken::new(), &mut sink)
                .expect("request");
            assert_eq!(sink.0, b"ok");
        }
        let connections = accepted.load(Ordering::SeqCst);
        assert_eq!(answers.load(Ordering::SeqCst), REQUESTS);
        assert_eq!(connections, 1, "{connections} TCP connections for {REQUESTS} requests");
    }

    #[test]
    fn a_post_with_a_lost_response_is_not_sent_twice() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/call", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            assert!(read_request(&mut socket));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n")
                .unwrap();
            assert!(read_request(&mut socket));
            let mut body = [0; 2];
            socket.read_exact(&mut body).unwrap();
            assert_eq!(&body, b"{}");
            // The server executed the operation but lost the response.
            drop(socket);
            listener
        });
        let transport = WinHttpTransport::default();
        let mut sink = Body(Vec::new());
        transport
            .send(&HttpRequest::get(&url), &CancelToken::new(), &mut sink)
            .unwrap();
        let mut request = HttpRequest::post_json(url, b"{}".to_vec());
        request.timeouts.idle_ms = 1_000;
        assert!(transport.send(&request, &CancelToken::new(), &mut sink).is_err());
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }
}
