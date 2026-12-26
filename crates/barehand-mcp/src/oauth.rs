//! OAuth for MCP servers reached over HTTP: the first call that gets a 401 signs in, and the token
//! is renewed by itself.
//!
//! A server that wants OAuth answers 401 with `WWW-Authenticate: Bearer resource_metadata="..."`.
//! The call that got it opens the person's browser (`barehand -u NAME bu-login` does the same on
//! request; `BAREHAND_MCP_AUTOLOGIN=0` leaves it to that command), and later calls use and renew
//! the tokens without anyone being asked. The sign-in follows the MCP authorization spec: find the
//! server's authorization server (RFC 9728, then RFC 8414), register a public client there
//! (RFC 7591) unless `config.json` gives a `client_id`, send the person's browser through the
//! authorization code flow with PKCE (RFC 7636) and a loopback redirect, and keep the tokens in
//! `<barehand home>/mcp-oauth.json`.
//!
//! ```json
//! "docs": {"url": "https://example.com/mcp",
//!          "oauth": {"client_id": "...", "client_secret": "${SECRET}", "scope": "mcp"}}
//! ```
//!
//! `oauth` is optional: it is only for a server that does not allow registering a client. A server
//! with an `Authorization` header of its own in `config.json` never uses this.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use barehand_core::CancelToken;
use barehand_core::config::McpServerConfig;
use barehand_http::{
    HttpError, HttpErrorKind, HttpRequest as WireRequest, HttpTimeouts, ResponseSink, Transport as HttpTransport,
    WinHttpTransport,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::spec::expand;

/// The name of the file that keeps the tokens, under the Barehand data directory.
const STORE: &str = "mcp-oauth.json";
/// The name of the lock file beside it.
const LOCK: &str = "mcp-oauth.lock";
/// Mark a token as needing renewal this long before it expires.
const SKEW_S: f64 = 60.0;
/// The OAuth client name sent when registering a client dynamically.
const CLIENT_NAME: &str = "barehand";
/// The MCP protocol version sent in the unauthenticated probe.
const PROTOCOL: &str = crate::client::PROTOCOL;
/// The largest OAuth response body read into memory.
const BODY_LIMIT: usize = 1024 * 1024;
/// The default time to wait for the browser to come back.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
/// The longest an OAuth request (probe, metadata, token) may take.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// The most bytes a callback request may carry.
const CALLBACK_HEAD_LIMIT: usize = 64 * 1024;

/// What went wrong signing in or renewing a token, in words for whoever ran the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthError(String);

impl OAuthError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for OAuthError {}

/// What a finished sign-in saved, without the tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoginOutcome {
    /// The server URL the sign-in was made for.
    pub url: String,
    /// The scopes that were asked for.
    pub scope: String,
    /// When the access token expires, in seconds since the Unix epoch; none means unknown.
    pub expires_at: Option<f64>,
    /// Whether the sign-in can be renewed without asking the person again.
    pub refreshable: bool,
}

/// How `login` should behave.
#[derive(Clone, Debug)]
pub struct LoginOptions {
    /// Open the sign-in link in the default browser (the link is always reported first).
    pub open_browser: bool,
    /// The local port the browser comes back to; 0 picks any free port.
    pub port: u16,
    /// How long to wait for the browser to come back.
    pub timeout: Duration,
    /// The server's `WWW-Authenticate` header, when it was already sent; without it one is asked for.
    pub header: Option<String>,
    /// Cancel the sign-in promptly; the wait for the browser ends with an error.
    pub cancel: Option<barehand_core::CancelToken>,
}

impl Default for LoginOptions {
    fn default() -> Self {
        Self {
            open_browser: true,
            port: 0,
            timeout: DEFAULT_TIMEOUT,
            header: None,
            cancel: None,
        }
    }
}

/// The error every cancelled sign-in returns.
fn cancelled() -> OAuthError {
    OAuthError::new("the sign-in was cancelled")
}

fn check_cancelled(options: &LoginOptions) -> Result<(), OAuthError> {
    if options
        .cancel
        .as_ref()
        .is_some_and(barehand_core::CancelToken::is_cancelled)
    {
        Err(cancelled())
    } else {
        Ok(())
    }
}

/// The location of the token file and its lock, plus a clock for tests.
#[derive(Clone)]
struct Context {
    store: PathBuf,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl Context {
    fn default() -> Self {
        Self {
            store: default_store_path(),
            now: Arc::new(now_secs),
        }
    }

    #[cfg(test)]
    fn with_clock(store: PathBuf, now: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        Self {
            store,
            now: Arc::new(now),
        }
    }

    fn lock_path(&self) -> PathBuf {
        self.store.with_file_name(LOCK)
    }

    /// The time in seconds since the Unix epoch.
    fn now(&self) -> f64 {
        (self.now)()
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// Where the tokens are kept when nothing else is said: `<barehand home>/mcp-oauth.json`.
fn default_store_path() -> PathBuf {
    #[cfg(test)]
    if let Ok(guard) = TEST_STORE.lock()
        && let Some(path) = guard.as_ref()
    {
        return path.clone();
    }
    if let Some(path) = std::env::var_os("BAREHAND_MCP_OAUTH_STORE").filter(|path| !path.is_empty()) {
        return PathBuf::from(path);
    }
    barehand_core::paths::Paths::discover().root().join(STORE)
}

/// A test's own store: setting environment variables needs an unsafe block, which this crate
/// forbids, so the public API's store is redirected here while a test drives it. Tests using it
/// are serialized.
#[cfg(test)]
pub(crate) static TEST_STORE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

// ---- the token file ------------------------------------------------------------------------------- //

/// A saved sign-in, as stored under the server name.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    url: String,
    #[serde(default)]
    client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
    #[serde(default)]
    token_endpoint: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: Option<f64>,
}

impl Saved {
    /// A missing expiry is treated as valid until the server says otherwise.
    fn valid_for(&self, now: f64, seconds: f64) -> bool {
        self.expires_at.is_none_or(|expires| expires > now + seconds)
    }
}

fn load(path: &Path) -> BTreeMap<String, Saved> {
    let Ok(bytes) = std::fs::read(path) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(&bytes) else {
        return BTreeMap::new();
    };
    object
        .into_iter()
        .filter_map(|(name, value)| serde_json::from_value(value).ok().map(|saved| (name, saved)))
        .collect()
}

fn save(path: &Path, data: &BTreeMap<String, Saved>) -> std::io::Result<()> {
    let mut bytes = match serde_json::to_vec_pretty(data) {
        Ok(bytes) => bytes,
        Err(error) => return Err(std::io::Error::other(error)),
    };
    bytes.push(b'\n');
    barehand_core::paths::atomic_write(path, &bytes)
}

/// One process at a time renews or signs in: a rotating refresh token can be used once, and two
/// calls that both find no sign-in should open the browser once. The second finds what the first
/// saved. A thread that already has the lock (a renewal calling `login`) is let through: a second
/// file handle would wait for itself.
struct Locked {
    path: PathBuf,
    /// The held lease; none when this is a re-entrant take inside the same thread.
    #[allow(dead_code, reason = "the lock is held by the value's lifetime; dropping it releases")]
    lease: Option<barehand_platform::file_lock::FileLock>,
}

thread_local! {
    static HELD: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl Locked {
    fn acquire(path: &Path) -> Result<Self, OAuthError> {
        let path = path.to_path_buf();
        let held = HELD.with(|held| held.borrow().contains(&path));
        if held {
            return Ok(Self { path, lease: None });
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| OAuthError::new(format!("could not create the OAuth lock ({error})")))?;
        }
        // A blocking LockFileEx waits without closing. A second handle in this process (another
        // thread) contends for the byte range, so one waiter is woken at a time. Hundreds of
        // waiters can exhaust the kernel's default 8-thread thread-pool limit, so the wait runs on
        // a fresh thread, which gets its own reserved slot and never starves the pool. A quick
        // nonblocking try first avoids the extra thread when the lock is free.
        let lock = match barehand_platform::file_lock::FileLock::try_exclusive(&path)
            .map_err(|error| OAuthError::new(format!("could not lock the OAuth file ({error})")))?
        {
            Some(found) => found,
            None => std::thread::scope(|scope| {
                scope
                    .spawn(|| barehand_platform::file_lock::FileLock::exclusive(&path))
                    .join()
            })
            .map_err(|_| OAuthError::new("could not lock the OAuth file"))?
            .map_err(|error| OAuthError::new(format!("could not lock the OAuth file ({error})")))?,
        };
        // The lease is released when this value drops, on the calling thread: the helper thread
        // that took it cannot be woken again once the pool's waiters are exhausted, but the
        // calling thread can always observe a lease that is free by then.
        HELD.with(|held| held.borrow_mut().push(path.clone()));
        Ok(Self {
            path,
            lease: Some(lock),
        })
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(position) = held.iter().rposition(|path| *path == self.path) {
                held.remove(position);
            }
        });
        // Dropping the lease field closes its handle, which releases the file lock.
    }
}

fn entry_in<'a>(data: &'a BTreeMap<String, Saved>, name: &str, url: &str) -> Option<&'a Saved> {
    data.get(name)
        .filter(|saved| saved.url == url && !saved.access_token.is_empty())
}

// ---- URL validation ------------------------------------------------------------------------------- //

/// A parsed URL, with the pieces discovery cares about.
struct UrlParts {
    scheme: String,
    host: String,
    authority: String,
    path: String,
}

fn parse_url(url: &str) -> Result<UrlParts, OAuthError> {
    if url.is_empty()
        || url
            .chars()
            .any(|ch| ch <= ' ' || ch == '\u{7f}' || ch == '\\' || ch == '#')
    {
        return Err(OAuthError::new("invalid OAuth URL"));
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(OAuthError::new("invalid OAuth URL"));
    };
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return Err(OAuthError::new("invalid OAuth URL"));
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let tail = &rest[end..];
    let path = tail.split('?').next().unwrap_or("");
    if authority.is_empty() {
        return Err(OAuthError::new("OAuth URLs require a host"));
    }
    let (host, has_userinfo) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some(close) = bracketed.find(']') else {
            return Err(OAuthError::new("invalid OAuth host or port"));
        };
        let after = &bracketed[close + 1..];
        if !after.is_empty() {
            let Some(digits) = after.strip_prefix(':') else {
                return Err(OAuthError::new("invalid OAuth host or port"));
            };
            parse_port(digits)?;
        }
        (format!("[{}]", &bracketed[..close]), false)
    } else {
        let host_part = match authority.rfind('@') {
            Some(at) => &authority[at + 1..],
            None => authority,
        };
        let (host, _) = split_host_port(host_part)?;
        (host.to_owned(), authority.contains('@'))
    };
    if host.is_empty() || has_userinfo {
        return Err(OAuthError::new(
            "OAuth URLs require a host without user information and a valid port",
        ));
    }
    Ok(UrlParts {
        scheme: scheme.to_ascii_lowercase(),
        host,
        authority: authority.to_owned(),
        path: path.to_owned(),
    })
}

fn split_host_port(authority: &str) -> Result<(&str, Option<u16>), OAuthError> {
    if let Some(colon) = authority.find(':') {
        let host = &authority[..colon];
        let port = &authority[colon + 1..];
        if host.contains(':') {
            return Err(OAuthError::new("invalid OAuth host or port"));
        }
        return Ok((host, Some(parse_port(port)?)));
    }
    Ok((authority, None))
}

fn parse_port(digits: &str) -> Result<u16, OAuthError> {
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(OAuthError::new("invalid OAuth host or port"));
    }
    match digits.parse::<u16>() {
        Ok(port) if port != 0 => Ok(port),
        _ => Err(OAuthError::new("invalid OAuth host or port")),
    }
}

/// Check where a sign-in URL points: HTTPS everywhere except the literal loopback, no user
/// information, no fragment, and a valid port. Every URL discovered or saved goes through this
/// before a request or a browser sees it.
fn validate_url(url: &str) -> Result<UrlParts, OAuthError> {
    let parts = parse_url(url)?;
    if parts.scheme == "http" {
        let literal_loopback = parts.host == "127.0.0.1" || parts.host == "[::1]";
        let plain_authority = parts.authority == parts.host
            || parts
                .authority
                .strip_prefix(parts.host.as_str())
                .and_then(|rest| rest.strip_prefix(':'))
                .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()));
        if literal_loopback && plain_authority {
            return Ok(parts);
        }
    }
    if parts.scheme != "https" {
        return Err(OAuthError::new("OAuth requires HTTPS except on 127.0.0.1 or [::1]"));
    }
    Ok(parts)
}

// ---- http ----------------------------------------------------------------------------------------- //

struct Fetch {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Fetch {
    /// The response body as a JSON object, when it is one.
    fn json_object(&self) -> Option<Value> {
        match serde_json::from_slice::<Value>(&self.body) {
            Ok(value @ Value::Object(_)) => Some(value),
            _ => None,
        }
    }
}

struct BodySink {
    status: Option<u16>,
    headers: Vec<(String, String)>,
    bytes: Vec<u8>,
}

impl ResponseSink for BodySink {
    fn on_head(&mut self, status: u16, headers: &[(String, String)]) -> Result<(), HttpError> {
        self.status = Some(status);
        self.headers = headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        Ok(())
    }

    fn on_data(&mut self, data: &[u8]) -> Result<(), HttpError> {
        if data.len() > BODY_LIMIT - self.bytes.len() {
            return Err(HttpError::new(HttpErrorKind::Sink, "the OAuth response is too large"));
        }
        self.bytes.extend_from_slice(data);
        Ok(())
    }
}

fn header_valid(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        && !value.bytes().any(|byte| byte.is_ascii_control() && byte != b'\t')
}

/// Make one request; an HTTP error status is returned, not raised. Redirects are never followed:
/// what a sign-in endpoint answers is the answer.
fn fetch(
    url: &str,
    form: Option<&[(&str, String)]>,
    json_body: Option<&Value>,
    accept: Option<&str>,
) -> Result<Fetch, OAuthError> {
    validate_url(url)?;
    let mut headers: Vec<(String, String)> = vec![("Accept".into(), accept.unwrap_or("application/json").into())];
    let mut wire = WireRequest::get(url);
    wire.follow_redirects = false;
    wire.timeouts = HttpTimeouts {
        idle_ms: u32::try_from(HTTP_TIMEOUT.as_millis()).unwrap_or(u32::MAX),
        ..HttpTimeouts::default()
    };
    if let Some(form) = form {
        let mut body = String::new();
        for (index, (key, value)) in form.iter().enumerate() {
            if index > 0 {
                body.push('&');
            }
            body.push_str(&form_encode(key));
            body.push('=');
            body.push_str(&form_encode(value));
        }
        wire.method = "POST".into();
        wire.body = Some(Arc::new(body.into_bytes()));
        headers.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
    } else if let Some(json_body) = json_body {
        let bytes = serde_json::to_vec(json_body)
            .map_err(|error| OAuthError::new(format!("could not encode the OAuth request ({error})")))?;
        wire.method = "POST".into();
        wire.body = Some(Arc::new(bytes));
        headers.push(("Content-Type".into(), "application/json".into()));
    }
    headers.retain(|(name, value)| header_valid(name, value));
    wire.headers = headers;
    let mut sink = BodySink {
        status: None,
        headers: Vec::new(),
        bytes: Vec::new(),
    };
    WinHttpTransport::default()
        .send(&wire, &CancelToken::new(), &mut sink)
        .map_err(|error| OAuthError::new(format!("could not reach {url} ({error})")))?;
    let status = sink
        .status
        .ok_or_else(|| OAuthError::new(format!("no HTTP response from {url}")))?;
    Ok(Fetch {
        status,
        headers: sink.headers,
        body: sink.bytes,
    })
}

/// `application/x-www-form-urlencoded` escaping, which is also how query parameters are escaped.
fn form_encode(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b' ' => out.push('+'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0F) as usize] as char);
            }
        }
    }
    out
}

fn form_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16);
                let low = (bytes[index + 2] as char).to_digit(16);
                match (high, low) {
                    (Some(high), Some(low)) => {
                        out.push(((high << 4) | low) as u8);
                        index += 3;
                    }
                    _ => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `key=value&...`; the first value wins.
fn parse_form(text: &str) -> BTreeMap<String, String> {
    let mut pairs = BTreeMap::new();
    for piece in text.split('&') {
        if piece.is_empty() {
            continue;
        }
        let (key, value) = piece.split_once('=').unwrap_or((piece, ""));
        pairs.entry(form_decode(key)).or_insert_with(|| form_decode(value));
    }
    pairs
}

fn problem(what: &str, status: u16, body: Option<&Value>) -> OAuthError {
    let mut detail = String::new();
    if let Some(object) = body.and_then(Value::as_object) {
        let parts: Vec<String> = ["error", "error_description"]
            .iter()
            .filter_map(|key| object.get(*key).and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        if !parts.is_empty() {
            detail = format!(": {}", parts.join(" - "));
        }
    }
    OAuthError::new(format!("{what} answered HTTP {status}{detail}"))
}

// ---- discovery ------------------------------------------------------------------------------------ //

/// Split an HTTP list header (`WWW-Authenticate`, `Accept`) into comma-separated items while
/// keeping a quoted string — which may itself contain commas and the separator — in one piece.
/// This mirrors Python's `urllib.request.parse_http_list`.
fn parse_http_list(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if in_quotes {
            if ch == '\\' {
                current.push(ch);
                index += 1;
                if index < chars.len() {
                    current.push(chars[index]);
                    index += 1;
                }
            } else {
                if ch == '"' {
                    in_quotes = false;
                }
                current.push(ch);
                index += 1;
            }
        } else if ch == '"' {
            in_quotes = true;
            current.push(ch);
            index += 1;
        } else if ch == ',' {
            items.push(current.trim().to_owned());
            current.clear();
            index += 1;
        } else if ch.is_whitespace() {
            let mut end = index;
            while end < chars.len() && chars[end].is_whitespace() {
                end += 1;
            }
            if end < chars.len() && chars[end] == ',' {
                // Whitespace before a separator belongs to neither item.
                index = end;
            } else {
                current.push(ch);
                index += 1;
            }
        } else {
            current.push(ch);
            index += 1;
        }
    }
    items.push(current.trim().to_owned());
    items
}

/// True when `item` starts with `Bearer` as a scheme: followed by whitespace or the end.
fn is_bearer(item: &str) -> bool {
    let trimmed = item.trim_start();
    let Some(rest) = trimmed.get(6..) else {
        return false;
    };
    trimmed
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer"))
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// The scheme token of an auth-param item, when the item reads `token [= value]`, lowercased.
fn item_scheme(item: &str) -> Option<(String, bool)> {
    let trimmed = item.trim_start();
    let end = trimmed
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')))
        .unwrap_or(trimmed.len());
    if end == 0 {
        return None;
    }
    let token = trimmed[..end].to_ascii_lowercase();
    Some((token, trimmed[end..].trim_start().starts_with('=')))
}

/// True when `item` starts a new challenge: an auth-scheme (a token not followed by `=`) that is
/// not the Bearer scheme itself. `item` is trimmed by [`parse_http_list`], so `x=Bearer` stays
/// an auth-param of the Bearer challenge while `Digest realm="other"` starts another one.
fn is_new_scheme(item: &str) -> bool {
    matches!(item_scheme(item), Some((token, is_param)) if !is_param && token != "bearer")
}

/// The Bearer challenge among the server's `WWW-Authenticate` values, as the challenge text the
/// parameters are read from (scheme name and its comma-separated parameters only, quoting intact).
pub(crate) fn bearer_challenge<'a>(headers: impl IntoIterator<Item = &'a str>) -> String {
    for value in headers {
        let mut parts: Vec<String> = Vec::new();
        let mut collecting = false;
        for item in parse_http_list(value) {
            // Skip an item with no scheme starting it: that is an auth-param belonging to a
            // challenge that came before the Bearer one, or garbage, so it is not ours.
            if item_scheme(&item).is_none() {
                continue;
            }
            if !collecting {
                if is_bearer(&item) {
                    collecting = true;
                    parts.push(item);
                }
                continue;
            }
            if is_new_scheme(&item) {
                break;
            }
            parts.push(item);
        }
        if !parts.is_empty() {
            return parts.join(", ");
        }
    }
    String::new()
}

/// One parameter of a Bearer challenge: `Bearer ... key=value`.
fn challenge_param(header: &str, key: &str) -> Option<String> {
    let rest = if is_bearer(header) {
        header.trim_start().get(6..).map(str::trim_start).unwrap_or("")
    } else {
        header
    };
    for item in parse_http_list(rest) {
        let Some((name, value)) = item.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(key) {
            return Some(value.trim().trim_matches('"').trim().to_owned());
        }
    }
    None
}

fn header_values<'a>(headers: &'a [(String, String)], name: &str) -> impl Iterator<Item = &'a str> {
    headers
        .iter()
        .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The server's `WWW-Authenticate` header, from a request that carries no credentials.
fn challenge(url: &str) -> Result<String, OAuthError> {
    let ping = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")},
        }
    });
    let response = fetch(url, None, Some(&ping), Some("application/json, text/event-stream"))?;
    if response.status != 401 {
        return Err(OAuthError::new(format!(
            "the server answered HTTP {} without credentials, so it does not ask for a sign-in",
            response.status
        )));
    }
    Ok(bearer_challenge(header_values(&response.headers, "WWW-Authenticate")))
}

/// Where to sign in.
#[derive(Debug, Clone)]
struct Discovered {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    scope: String,
}

fn discover(url: &str, header: &str) -> Result<Discovered, OAuthError> {
    let parts = validate_url(url)?;
    let root = format!("{}://{}", parts.scheme, parts.authority);
    let path = parts.path.trim_end_matches('/');
    let mut resources: Vec<String> = Vec::new();
    if let Some(metadata) = challenge_param(header, "resource_metadata").filter(|value| !value.is_empty()) {
        resources.push(metadata.to_owned());
    }
    if !path.is_empty() {
        resources.push(format!("{root}/.well-known/oauth-protected-resource{path}"));
    }
    resources.push(format!("{root}/.well-known/oauth-protected-resource"));
    // A server without resource metadata is its own issuer.
    let mut issuer = root.clone();
    let mut scopes: Vec<String> = Vec::new();
    for candidate in &resources {
        let response = fetch(candidate, None, None, None)?;
        if response.status != 200 {
            continue;
        }
        let Some(meta) = response.json_object() else {
            continue;
        };
        let Some(servers) = meta.get("authorization_servers") else {
            continue;
        };
        let Some(servers) = servers.as_array() else {
            return Err(OAuthError::new("expected a list of OAuth authorization servers"));
        };
        let Some(first) = servers.first().and_then(Value::as_str) else {
            continue;
        };
        // The first authorization server is the one to use, as the spec says.
        issuer = first.to_owned();
        validate_url(&issuer)?;
        if issuer.contains('?') {
            return Err(OAuthError::new("the OAuth issuer cannot contain a query"));
        }
        scopes = meta
            .get("scopes_supported")
            .and_then(Value::as_array)
            .map(|scopes| scopes.iter().map(value_text).collect())
            .unwrap_or_default();
        break;
    }
    let issuer_parts = validate_url(&issuer)?;
    let iroot = format!("{}://{}", issuer_parts.scheme, issuer_parts.authority);
    let ipath = issuer_parts.path.trim_end_matches('/');
    let mut seen: Vec<String> = Vec::new();
    let mut candidates: Vec<String> = Vec::new();
    for candidate in [
        format!("{iroot}/.well-known/oauth-authorization-server{ipath}"),
        format!("{iroot}/.well-known/openid-configuration{ipath}"),
        format!("{iroot}/.well-known/oauth-authorization-server"),
        format!("{iroot}{ipath}/.well-known/openid-configuration"),
    ] {
        if !seen.contains(&candidate) {
            seen.push(candidate.clone());
            candidates.push(candidate);
        }
    }
    for candidate in &candidates {
        let response = fetch(candidate, None, None, None)?;
        if response.status != 200 {
            continue;
        }
        let Some(meta) = response.json_object() else {
            continue;
        };
        let authorization_endpoint = meta.get("authorization_endpoint").and_then(Value::as_str);
        let token_endpoint = meta.get("token_endpoint").and_then(Value::as_str);
        let (Some(authorization_endpoint), Some(token_endpoint)) = (authorization_endpoint, token_endpoint) else {
            continue;
        };
        if meta.get("issuer").and_then(Value::as_str) != Some(issuer.as_str()) {
            return Err(OAuthError::new(
                "the authorization server metadata does not match the discovered issuer",
            ));
        }
        let registration_endpoint = meta.get("registration_endpoint").and_then(Value::as_str);
        for endpoint in [
            Some(authorization_endpoint),
            Some(token_endpoint),
            registration_endpoint,
        ]
        .into_iter()
        .flatten()
        {
            validate_url(endpoint)?;
        }
        if let Some(methods) = meta.get("code_challenge_methods_supported") {
            let has_s256 = methods
                .as_array()
                .is_some_and(|methods| methods.iter().any(|method| method.as_str() == Some("S256")));
            if !has_s256 {
                return Err(OAuthError::new(format!(
                    "{issuer} does not support PKCE with S256, which the sign-in needs"
                )));
            }
        }
        let scope = challenge_param(header, "scope")
            .filter(|scope| !scope.is_empty())
            .unwrap_or_else(|| scopes.join(" "));
        return Ok(Discovered {
            authorization_endpoint: authorization_endpoint.to_owned(),
            token_endpoint: token_endpoint.to_owned(),
            registration_endpoint: registration_endpoint.map(str::to_owned),
            scope,
        });
    }
    Err(OAuthError::new(format!(
        "found no OAuth server for {url}; looked at {issuer}"
    )))
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

// ---- sign in -------------------------------------------------------------------------------------- //

fn random_bytes(count: usize) -> Result<Vec<u8>, OAuthError> {
    let mut bytes = vec![0u8; count];
    getrandom::fill(&mut bytes)
        .map_err(|error| OAuthError::new(format!("could not generate a random sign-in token ({error})")))?;
    Ok(bytes)
}

fn random_token(bytes: usize) -> Result<String, OAuthError> {
    Ok(barehand_core::base64::encode_urlsafe(&random_bytes(bytes)?))
}

/// One finished or refused sign-in the loopback listener received.
#[derive(Debug, Clone, Default)]
struct Callback {
    code: Option<String>,
    error: Option<String>,
    state: Option<String>,
    error_description: Option<String>,
}

impl Callback {
    fn has_outcome(&self) -> bool {
        self.code.is_some() || self.error.is_some()
    }
}

const CALLBACK_DONE: &str = "Barehand: sign-in finished. You can close this tab.";

struct CallbackServer {
    listener: TcpListener,
    port: u16,
}

impl CallbackServer {
    fn start(port: u16) -> Result<Self, OAuthError> {
        let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|error| {
            OAuthError::new(format!(
                "could not listen on 127.0.0.1:{port} for the sign-in ({error})"
            ))
        })?;
        let port = listener
            .local_addr()
            .map_err(|error| OAuthError::new(format!("could not read the sign-in address ({error})")))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|error| OAuthError::new(format!("could not watch the sign-in port ({error})")))?;
        Ok(Self { listener, port })
    }

    fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }

    /// Wait for the browser to come back, answering every connection politely. Unrelated requests
    /// (the favicon, a reload) get the same answer and do not end the wait. Cancellation is
    /// noticed within one poll (50 ms).
    fn accept_until(&self, timeout: Duration, cancel: Option<&barehand_core::CancelToken>) -> Option<Callback> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_some_and(barehand_core::CancelToken::is_cancelled) {
                return None;
            }
            loop {
                match self.listener.accept() {
                    Ok((stream, _)) => match handle_callback_connection(stream) {
                        Some(callback) => return Some(callback),
                        None => continue,
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
        }
    }
}

fn handle_callback_connection(stream: TcpStream) -> Option<Callback> {
    send_callback_response(stream, |request: &str| {
        let mut parts = request.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");
        if method != "GET" {
            return None;
        }
        let path = target.split('?').next().unwrap_or("");
        if path != "/callback" {
            return None;
        }
        let query = target
            .split_once('?')
            .map(|(_, query)| parse_form(query))
            .unwrap_or_default();
        let callback = Callback {
            code: query.get("code").cloned(),
            error: query.get("error").cloned(),
            state: query.get("state").cloned(),
            error_description: query.get("error_description").cloned(),
        };
        callback.has_outcome().then_some(callback)
    })
}

/// Read one HTTP request (at most [`CALLBACK_HEAD_LIMIT`] bytes), answer it, and return what the
/// request line carried.
fn send_callback_response(mut stream: TcpStream, parse: impl FnOnce(&str) -> Option<Callback>) -> Option<Callback> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut head = Vec::new();
    let mut buffer = [0u8; 2048];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                head.extend_from_slice(&buffer[..read]);
                if head.len() > CALLBACK_HEAD_LIMIT {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&head);
    let request_line = text.lines().next().unwrap_or("");
    let found = parse(request_line);
    let body = CALLBACK_DONE;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    found
}

fn login_in(
    context: &Context,
    name: &str,
    spec: &McpServerConfig,
    options: LoginOptions,
    notify: &mut dyn FnMut(&str),
) -> Result<LoginOutcome, OAuthError> {
    let url = spec.url.as_deref().unwrap_or_default().trim().to_owned();
    validate_url(&url)?;
    check_cancelled(&options)?;
    let conf = spec.oauth.as_ref();
    let header = match options.header.clone() {
        Some(header) => header,
        None => challenge(&url)?,
    };
    check_cancelled(&options)?;
    let found = discover(&url, &header)?;
    check_cancelled(&options)?;
    let scope = conf
        .and_then(|conf| conf.scope.as_deref())
        .filter(|scope| !scope.is_empty())
        .map(str::to_owned)
        .or_else(|| Some(found.scope.clone()).filter(|scope| !scope.is_empty()))
        .unwrap_or_default();
    let server = CallbackServer::start(options.port)?;
    let redirect = server.redirect_uri();
    let configured_secret = conf
        .and_then(|conf| conf.client_secret.as_deref())
        .map(expand)
        .unwrap_or_default();
    let mut client_id = conf
        .and_then(|conf| conf.client_id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_default();
    let mut secret = configured_secret.clone();
    if client_id.is_empty() {
        let Some(registration_endpoint) = found.registration_endpoint.as_deref() else {
            return Err(OAuthError::new(format!(
                "the server does not allow registering a client; put a client_id under \"oauth\" for {name} in config.json"
            )));
        };
        let mut registration = Map::new();
        registration.insert("client_name".into(), json!(CLIENT_NAME));
        registration.insert("redirect_uris".into(), json!([redirect]));
        registration.insert("grant_types".into(), json!(["authorization_code", "refresh_token"]));
        registration.insert("response_types".into(), json!(["code"]));
        registration.insert("token_endpoint_auth_method".into(), json!("none"));
        if !scope.is_empty() {
            registration.insert("scope".into(), json!(scope));
        }
        check_cancelled(&options)?;
        let response = fetch(registration_endpoint, None, Some(&Value::Object(registration)), None)?;
        let body = response.json_object();
        let registered = (response.status < 300)
            .then_some(
                body.as_ref()
                    .and_then(|body| body.get("client_id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty()),
            )
            .flatten();
        let Some(client_id_value) = registered else {
            return Err(problem("the client registration", response.status, body.as_ref()));
        };
        client_id = client_id_value.to_owned();
        secret = body
            .as_ref()
            .and_then(|body| body.get("client_secret"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_default();
    }
    let verifier = random_token(64)?;
    let state = random_token(16)?;
    let code_challenge = barehand_core::base64::encode_urlsafe(&sha256(verifier.as_bytes()));
    let mut query = String::new();
    let mut push = |key: &str, value: &str| {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(&form_encode(key));
        query.push('=');
        query.push_str(&form_encode(value));
    };
    push("response_type", "code");
    push("client_id", &client_id);
    push("redirect_uri", &redirect);
    push("state", &state);
    push("code_challenge", &code_challenge);
    push("code_challenge_method", "S256");
    push("resource", &url);
    if !scope.is_empty() {
        push("scope", &scope);
    }
    let link = format!(
        "{}{}{query}",
        found.authorization_endpoint,
        if found.authorization_endpoint.contains('?') {
            '&'
        } else {
            '?'
        }
    );
    notify(&format!(
        "Sign in to {name} in your browser. If it does not open, visit:\n{link}"
    ));
    if options.open_browser {
        // A browser that cannot be opened is not fatal: the printed link still works.
        #[cfg(test)]
        TEST_SYSTEM_BROWSER_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = barehand_platform::system::open_url(&link);
    }
    let timeout = options.timeout;
    let Some(result) = server.accept_until(timeout, options.cancel.as_ref()) else {
        check_cancelled(&options)?;
        return Err(no_callback(timeout));
    };
    if result.state.as_deref() != Some(state.as_str()) {
        return Err(OAuthError::new("the sign-in came back with the wrong state; try again"));
    }
    if let Some(error) = result.error.as_deref() {
        let why = match result.error_description.as_deref().map(str::trim) {
            Some(description) if !description.is_empty() => format!("{error} {description}"),
            _ => error.to_owned(),
        };
        return Err(OAuthError::new(format!("the server refused the sign-in: {why}")));
    }
    let Some(code) = result.code.as_deref().filter(|code| !code.is_empty()) else {
        return Err(OAuthError::new("the sign-in came back without a code; try again"));
    };
    let mut form: Vec<(&str, String)> = vec![
        ("grant_type", "authorization_code".into()),
        ("code", code.to_owned()),
        ("redirect_uri", redirect),
        ("client_id", client_id.clone()),
        ("code_verifier", verifier),
        ("resource", url.clone()),
    ];
    if !secret.is_empty() {
        form.push(("client_secret", secret.clone()));
    }
    check_cancelled(&options)?;
    let response = fetch(&found.token_endpoint, Some(&form), None, None)?;
    let body = response.json_object();
    let access_token = (response.status < 300)
        .then_some(
            body.as_ref()
                .and_then(|body| body.get("access_token"))
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty()),
        )
        .flatten();
    let Some(access_token) = access_token else {
        return Err(problem("the token endpoint", response.status, body.as_ref()));
    };
    let tokens = tokens_from(body.as_ref().expect("validated object"), None, context.now());
    let saved = Saved {
        url: url.clone(),
        client_id,
        // A secret put in config.json stays there; only a registered one is kept with the tokens.
        client_secret: (!secret.is_empty() && configured_secret.is_empty()).then_some(secret),
        token_endpoint: found.token_endpoint,
        scope: scope.clone(),
        access_token: access_token.to_owned(),
        refresh_token: tokens.refresh_token,
        expires_at: tokens.expires_at,
    };
    let refreshable = saved.refresh_token.is_some();
    let expires_at = saved.expires_at;
    let _lock = Locked::acquire(&context.lock_path())?;
    let mut data = load(&context.store);
    data.insert(name.to_owned(), saved);
    save(&context.store, &data).map_err(|error| OAuthError::new(format!("could not save the sign-in ({error})")))?;
    Ok(LoginOutcome {
        url,
        scope,
        expires_at,
        refreshable,
    })
}

fn no_callback(timeout: Duration) -> OAuthError {
    // Whole seconds read as integers, like FreeHand's `{timeout:g}`; fractions keep their digits.
    let text = if timeout.subsec_nanos() == 0 {
        format!("{}", timeout.as_secs())
    } else {
        let seconds = timeout.as_secs_f64();
        let trimmed = format!("{seconds:.3}");
        trimmed.trim_end_matches('0').trim_end_matches('.').to_owned()
    };
    OAuthError::new(format!("no sign-in came back within {text} seconds"))
}

struct Tokens {
    refresh_token: Option<String>,
    expires_at: Option<f64>,
}

/// The token fields to keep from a token response; a refresh that returns no new refresh token
/// keeps the old.
fn tokens_from(token: &Value, old_refresh: Option<&str>, now: f64) -> Tokens {
    let expires_in = token.get("expires_in").and_then(Value::as_f64);
    let refresh = token
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| old_refresh.map(str::to_owned));
    Tokens {
        refresh_token: refresh,
        expires_at: expires_in.map(|seconds| now + seconds),
    }
}

// ---- using the token ------------------------------------------------------------------------------ //

fn refresh_in(context: &Context, name: &str, url: &str, spec: &McpServerConfig) -> Option<String> {
    let data = load(&context.store);
    let saved = data.get(name)?;
    if saved.url != url || saved.refresh_token.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    let configured = spec
        .oauth
        .as_ref()
        .and_then(|conf| conf.client_secret.as_deref())
        .map(expand)
        .unwrap_or_default();
    let secret = if configured.is_empty() {
        saved.client_secret.clone().unwrap_or_default()
    } else {
        configured
    };
    let mut form: Vec<(&str, String)> = vec![
        ("grant_type", "refresh_token".into()),
        ("refresh_token", saved.refresh_token.clone().unwrap_or_default()),
        ("client_id", saved.client_id.clone()),
        ("resource", url.to_owned()),
    ];
    if !secret.is_empty() {
        form.push(("client_secret", secret));
    }
    let response = fetch(&saved.token_endpoint, Some(&form), None, None).ok()?;
    if response.status >= 300 {
        return None;
    }
    let body = response.json_object()?;
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())?
        .to_owned();
    let tokens = tokens_from(&body, saved.refresh_token.as_deref(), context.now());
    let mut data = load(&context.store);
    let removed = data.remove(name)?;
    let updated = Saved {
        access_token: access_token.clone(),
        refresh_token: tokens.refresh_token,
        expires_at: tokens.expires_at,
        ..removed
    };
    data.insert(name.to_owned(), updated);
    save(&context.store, &data).ok()?;
    Some(access_token)
}

fn access_token_in(
    context: &Context,
    name: &str,
    url: &str,
    spec: &McpServerConfig,
) -> Result<Option<String>, OAuthError> {
    let Some(saved) = entry_in(&load(&context.store), name, url).cloned() else {
        return Ok(None);
    };
    if saved.valid_for(context.now(), SKEW_S) {
        return Ok(Some(saved.access_token));
    }
    let _lock = Locked::acquire(&context.lock_path())?;
    // Another call may have renewed it while this one waited.
    let Some(saved) = entry_in(&load(&context.store), name, url).cloned() else {
        return Ok(None);
    };
    if !saved.valid_for(context.now(), SKEW_S) {
        if let Some(token) = refresh_in(context, name, url, spec) {
            return Ok(Some(token));
        }
        // A failed refresh may have taken the rest of the token's lifetime.
        if !saved.valid_for(context.now(), 0.0) {
            return Ok(None);
        }
    }
    Ok(Some(saved.access_token))
}

#[allow(clippy::too_many_arguments)]
fn renew_in(
    context: &Context,
    name: &str,
    url: &str,
    spec: &McpServerConfig,
    stale: Option<&str>,
    header: &str,
    auto_signin: bool,
    options: LoginOptions,
    notify: &mut dyn FnMut(&str),
) -> Result<Option<String>, OAuthError> {
    let _lock = Locked::acquire(&context.lock_path())?;
    if let Some(saved) = entry_in(&load(&context.store), name, url)
        && Some(saved.access_token.as_str()) != stale
        && saved.valid_for(context.now(), 0.0)
    {
        return Ok(Some(saved.access_token.clone()));
    }
    if let Some(token) = refresh_in(context, name, url, spec) {
        return Ok(Some(token));
    }
    if !auto_signin {
        return Ok(None);
    }
    let options = LoginOptions {
        header: Some(header.to_owned()),
        ..options
    };
    // This thread already holds the lock, so the login takes it again without waiting.
    login_in(context, name, spec, options, notify)?;
    Ok(entry_in(&load(&context.store), name, url).map(|saved| saved.access_token.clone()))
}

// ---- public API ----------------------------------------------------------------------------------- //

/// The saved sign-in for this server, if it was made for this URL.
#[must_use]
pub fn is_signed_in(name: &str, url: &str) -> bool {
    entry_in(&load(&default_store_path()), name, url.trim()).is_some()
}

/// Forget a server's sign-in. Returns whether there was one.
pub fn forget(name: &str) -> Result<bool, OAuthError> {
    forget_in(&Context::default(), name)
}

fn forget_in(context: &Context, name: &str) -> Result<bool, OAuthError> {
    let _lock = Locked::acquire(&context.lock_path())?;
    let mut data = load(&context.store);
    if data.remove(name).is_none() {
        return Ok(false);
    }
    save(&context.store, &data).map_err(|error| OAuthError::new(format!("could not save the OAuth file ({error})")))?;
    Ok(true)
}

/// A bearer token for this server that should still work, renewed first if it is about to expire.
pub fn access_token(name: &str, url: &str, spec: &McpServerConfig) -> Result<Option<String>, OAuthError> {
    access_token_in(&Context::default(), name, url.trim(), spec)
}

/// A token to try again with after the server answered 401 to `stale_token` (none: no token was
/// sent). Another call's new token if there is one, else a renewed one, else, when allowed, a new
/// sign-in. `Ok(None)` if nothing works.
#[allow(clippy::too_many_arguments)]
pub fn renew(
    name: &str,
    url: &str,
    spec: &McpServerConfig,
    stale_token: Option<&str>,
    challenge_header: &str,
    auto_signin: bool,
    open_browser: bool,
    notify: &mut dyn FnMut(&str),
) -> Result<Option<String>, OAuthError> {
    let options = LoginOptions {
        open_browser,
        ..LoginOptions::default()
    };
    renew_with_options(
        name,
        url,
        spec,
        stale_token,
        challenge_header,
        auto_signin,
        options,
        notify,
    )
}

/// Like [`renew`], with the whole set of sign-in options.
#[allow(clippy::too_many_arguments)]
pub fn renew_with_options(
    name: &str,
    url: &str,
    spec: &McpServerConfig,
    stale_token: Option<&str>,
    challenge_header: &str,
    auto_signin: bool,
    options: LoginOptions,
    notify: &mut dyn FnMut(&str),
) -> Result<Option<String>, OAuthError> {
    let context = Context::default();
    renew_in(
        &context,
        name,
        url.trim(),
        spec,
        stale_token,
        challenge_header,
        auto_signin,
        options,
        notify,
    )
}

/// Sign in to the server called `name` and save the tokens. `notify` receives the sign-in link
/// before the browser opens. `header` is the server's `WWW-Authenticate` when it was already
/// sent; without it one is asked for.
pub fn login(
    name: &str,
    spec: &McpServerConfig,
    open_browser: bool,
    port: u16,
    timeout: Duration,
    header: Option<&str>,
    notify: &mut dyn FnMut(&str),
) -> Result<LoginOutcome, OAuthError> {
    let options = LoginOptions {
        open_browser,
        port,
        timeout,
        header: header.map(str::to_owned),
        cancel: None,
    };
    login_with_options(name, spec, options, notify)
}

/// Like [`login`], with the whole set of options.
pub fn login_with_options(
    name: &str,
    spec: &McpServerConfig,
    options: LoginOptions,
    notify: &mut dyn FnMut(&str),
) -> Result<LoginOutcome, OAuthError> {
    login_in(&Context::default(), name, spec, options, notify)
}

// ---- SHA-256 -------------------------------------------------------------------------------------- //

/// SHA-256, so PKCE's `S256` challenge needs no extra crate. The barehand-core Base64 module
/// provides the unpadded URL-safe encoding the challenge is sent in.
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffered: usize,
    length: u64,
}

impl Sha256 {
    #[allow(clippy::unreadable_literal)]
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buffer: [0; 64],
            buffered: 0,
            length: 0,
        }
    }

    fn update(&mut self, input: &[u8]) {
        self.length = self.length.wrapping_add(input.len() as u64);
        let mut rest = input;
        while !rest.is_empty() {
            let take = (64 - self.buffered).min(rest.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&rest[..take]);
            self.buffered += take;
            rest = &rest[take..];
            if self.buffered == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffered = 0;
            }
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bit_length = self.length.wrapping_mul(8);
        self.update(&[0x80]);
        let padding = (64 - ((self.buffered + 8) % 64)) % 64;
        self.update(&vec![0; padding]);
        self.update(&bit_length.to_be_bytes());
        let mut out = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (index, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7) ^ w[index - 15].rotate_right(18) ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17) ^ w[index - 2].rotate_right(19) ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (word, constant) in w.iter().zip(Self::K.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(*constant)
                .wrapping_add(*word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }
}

fn sha256(input: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(input);
    digest.finish()
}

/// Test-only entry points: the encoding helpers the fake server shares, and a context around an
/// explicit store so tests run in parallel without touching the real data directory.
/// Counts real calls to the OS browser launcher so tests can assert none happened.
#[cfg(test)]
pub(crate) static TEST_SYSTEM_BROWSER_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn login_in_context(
    context: &Context,
    name: &str,
    spec: &McpServerConfig,
    options: LoginOptions,
    notify: &mut dyn FnMut(&str),
) -> Result<LoginOutcome, OAuthError> {
    login_in(context, name, spec, options, notify)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn renew_in_context(
    context: &Context,
    name: &str,
    spec: &McpServerConfig,
    stale: Option<&str>,
    header: &str,
    auto_signin: bool,
    options: LoginOptions,
    notify: &mut dyn FnMut(&str),
) -> Result<Option<String>, OAuthError> {
    renew_in(
        context,
        name,
        spec.url.as_deref().unwrap_or_default().trim(),
        spec,
        stale,
        header,
        auto_signin,
        options,
        notify,
    )
}

#[cfg(test)]
fn access_token_in_context(
    context: &Context,
    name: &str,
    url: &str,
    spec: &McpServerConfig,
) -> Result<Option<String>, OAuthError> {
    access_token_in(context, name, url, spec)
}

#[cfg(test)]
fn forget_in_context(context: &Context, name: &str) -> Result<bool, OAuthError> {
    forget_in(context, name)
}

#[cfg(test)]
#[path = "http_oauth_tests.rs"]
mod http_oauth_tests;
#[cfg(test)]
#[path = "oauth_tests.rs"]
mod oauth_tests;
#[cfg(test)]
#[path = "oauth_tests_fake.rs"]
mod oauth_tests_fake;
