//! The fake authorization server shared by the OAuth and HTTP transport tests: both the MCP
//! endpoint and its OAuth endpoints on 127.0.0.1.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use super::{form_encode, parse_form};

#[derive(Debug, Clone, Default)]
pub(crate) struct Recorded {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    pub(crate) fn form(&self) -> BTreeMap<String, String> {
        parse_form(&String::from_utf8_lossy(&self.body))
    }
}

#[derive(Clone)]
pub(crate) struct Behavior {
    pub base: String,
    pub url: String,
    pub expires_in: f64,
    pub refresh_ok: bool,
    pub rotate_refresh: bool,
    pub refresh_omits_refresh: bool,
    pub token_fail: bool,
    pub always_401: bool,
    pub use_scope_challenge: bool,
    pub registration_hidden: bool,
    pub valid: std::collections::HashSet<String>,
    pub issued: u64,
    pub issued_refresh: u64,
    pub registration_client_id: String,
    pub registration_secret: Option<String>,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            base: String::new(),
            url: String::new(),
            expires_in: 3600.0,
            refresh_ok: true,
            rotate_refresh: false,
            refresh_omits_refresh: false,
            token_fail: false,
            always_401: false,
            use_scope_challenge: true,
            registration_hidden: false,
            valid: Default::default(),
            issued: 0,
            issued_refresh: 0,
            registration_client_id: "client-1".into(),
            registration_secret: None,
        }
    }
}

/// The MCP endpoint and its authorization server in one on 127.0.0.1. Access tokens are tok-1,
/// tok-2... (refresh answers are tok-r1...), refresh tokens rt-1, rt-2...
pub(crate) struct Fake {
    stop: std::sync::Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    pub base: String,
    pub url: String,
    behavior: std::sync::Arc<Mutex<Behavior>>,
    requests: std::sync::Arc<Mutex<Vec<Recorded>>>,
}

impl Fake {
    pub fn start() -> Self {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{base}/mcp");
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let behavior = std::sync::Arc::new(Mutex::new(Behavior {
            base: base.clone(),
            url: url.clone(),
            ..Behavior::default()
        }));
        let requests: std::sync::Arc<Mutex<Vec<Recorded>>> = std::sync::Arc::new(Mutex::new(Vec::new()));
        let worker = {
            let stop = std::sync::Arc::clone(&stop);
            let behavior = std::sync::Arc::clone(&behavior);
            let requests = std::sync::Arc::clone(&requests);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let behavior = std::sync::Arc::clone(&behavior);
                            let requests = std::sync::Arc::clone(&requests);
                            std::thread::spawn(move || serve(stream, &behavior, &requests));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            stop,
            worker: Some(worker),
            base,
            url,
            behavior,
            requests,
        }
    }

    pub fn challenge(&self) -> String {
        format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"mcp\"",
            self.base
        )
    }

    pub fn change(&self, change: impl FnOnce(&mut Behavior)) {
        change(&mut self.behavior.lock().unwrap());
    }

    pub fn issue(&self, token: &str) {
        self.behavior.lock().unwrap().valid.insert(token.to_owned());
    }

    pub fn revoke_all(&self) {
        self.behavior.lock().unwrap().valid.clear();
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    pub fn refreshes(&self) -> usize {
        self.requests()
            .iter()
            .filter(|record| {
                record.target == "/token"
                    && record.form().get("grant_type").map(String::as_str) == Some("refresh_token")
            })
            .count()
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> std::io::Result<Option<Recorded>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte)? == 0 {
            return Ok(None);
        }
        head.push(byte[0]);
        if head.len() > 256 * 1024 {
            return Ok(None);
        }
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body)?;
    Ok(Some(Recorded {
        method,
        target,
        headers,
        body,
    }))
}

fn serve(
    mut stream: std::net::TcpStream,
    behavior: &std::sync::Arc<Mutex<Behavior>>,
    requests: &std::sync::Arc<Mutex<Vec<Recorded>>>,
) {
    let Some(recorded) = read_request(&mut stream).ok().flatten() else {
        return;
    };
    requests.lock().unwrap().push(recorded.clone());
    let path = recorded.target.split('?').next().unwrap_or("").to_owned();
    let query = recorded
        .target
        .split_once('?')
        .map(|(_, query)| parse_form(query))
        .unwrap_or_default();
    let (status, payload, extra) = respond(recorded.clone(), &path, &query, behavior);
    let raw = payload
        .map(|value| serde_json::to_vec(&value).unwrap_or_default())
        .unwrap_or_default();
    let mut response = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        "",
        raw.len()
    );
    for (name, value) in extra {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(&raw);
    let _ = stream.flush();
}

fn respond(
    recorded: Recorded,
    path: &str,
    query: &BTreeMap<String, String>,
    behavior: &std::sync::Arc<Mutex<Behavior>>,
) -> (u16, Option<Value>, Vec<(String, String)>) {
    let settings = behavior.lock().unwrap().clone();
    let mut extra: Vec<(String, String)> = Vec::new();
    let answer: (u16, Option<Value>) = match (recorded.method.as_str(), path) {
        ("GET", "/.well-known/oauth-protected-resource/mcp") => (
            200,
            Some(json!({
                "resource": settings.url,
                "authorization_servers": [format!("{}/oauth", settings.base)],
                "scopes_supported": ["mcp"],
            })),
        ),
        ("GET", "/.well-known/oauth-authorization-server/oauth") => {
            let mut metadata = json!({
                "issuer": format!("{}/oauth", settings.base),
                "authorization_endpoint": format!("{}/authorize", settings.base),
                "token_endpoint": format!("{}/token", settings.base),
                "code_challenge_methods_supported": ["S256"],
            });
            if !settings.registration_hidden {
                metadata["registration_endpoint"] = json!(format!("{}/reg", settings.base));
            }
            (200, Some(metadata))
        }
        ("GET", "/authorize") => {
            let redirect = query.get("redirect_uri").cloned().unwrap_or_default();
            if redirect.is_empty() || !query.contains_key("state") {
                (400, Some(json!({"error": "no_redirect_uri_or_state"})))
            } else {
                let state = query.get("state").cloned().unwrap_or_default();
                let back = format!("{redirect}?code=code-1&state={}&plus=fixed", form_encode(&state));
                extra.push(("Location".into(), back));
                (302, None)
            }
        }
        ("POST", "/reg") => {
            let mut body = json!({"client_id": settings.registration_client_id});
            if let Some(secret) = &settings.registration_secret {
                body["client_secret"] = json!(secret);
            }
            (201, Some(body))
        }
        ("POST", "/token") => {
            let form = recorded.form();
            if settings.token_fail {
                (500, Some(json!({"error": "server_error"})))
            } else if form.get("grant_type").map(String::as_str) == Some("refresh_token") {
                if !settings.refresh_ok {
                    (400, Some(json!({"error": "invalid_grant"})))
                } else {
                    let mut locked = behavior.lock().unwrap();
                    locked.issued_refresh += 1;
                    let access = format!("tok-r{}", locked.issued_refresh);
                    locked.valid.insert(access.clone());
                    let refresh = if settings.refresh_omits_refresh {
                        None
                    } else if settings.rotate_refresh {
                        Some(format!("rt-{}", locked.issued_refresh))
                    } else {
                        form.get("refresh_token").cloned()
                    };
                    let mut body = json!({"access_token": access, "expires_in": settings.expires_in});
                    if let Some(refresh) = refresh {
                        body["refresh_token"] = json!(refresh);
                    }
                    (200, Some(body))
                }
            } else if form.get("grant_type").map(String::as_str) == Some("authorization_code") {
                let mut locked = behavior.lock().unwrap();
                locked.issued += 1;
                let access = format!("tok-{}", locked.issued);
                locked.valid.insert(access.clone());
                (
                    200,
                    Some(json!({
                        "access_token": access,
                        "refresh_token": format!("rt-{}", locked.issued),
                        "expires_in": settings.expires_in,
                    })),
                )
            } else {
                (400, Some(json!({"error": "unsupported_grant_type"})))
            }
        }
        ("POST", "/mcp") => {
            let message: Value = serde_json::from_slice(&recorded.body).unwrap_or(Value::Null);
            let token = recorded
                .header("Authorization")
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(str::to_owned);
            let valid = token
                .as_deref()
                .is_some_and(|token| behavior.lock().unwrap().valid.contains(token));
            if settings.always_401 || !valid {
                let challenge = if settings.use_scope_challenge {
                    format!(
                        "Basic realm=\"tools\", Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"mcp\"",
                        settings.base
                    )
                } else {
                    // A 401 that does not name Bearer is not an OAuth challenge.
                    String::new()
                };
                if !challenge.is_empty() {
                    extra.push(("WWW-Authenticate".into(), challenge));
                }
                (401, Some(json!({"error": "invalid_token"})))
            } else if message.get("method").and_then(Value::as_str) == Some("initialize") {
                (
                    200,
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": message.get("id").cloned().unwrap_or(json!(1)),
                        "result": {"protocolVersion": "2025-06-18"},
                    })),
                )
            } else if message.get("id").is_none() {
                extra.push(("Mcp-Session-Id".into(), "sess-1".into()));
                (202, None)
            } else {
                extra.push(("Mcp-Session-Id".into(), "sess-1".into()));
                (
                    200,
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": message.get("id").cloned().unwrap_or(json!(1)),
                        "result": {"tools": [{"name": "search", "description": "Search."}]},
                    })),
                )
            }
        }
        _ => (404, Some(json!({}))),
    };
    (answer.0, answer.1, extra)
}

/// Open a URL the way a browser would and return the response text.
pub(crate) fn http_get(url: &str) -> std::io::Result<String> {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let path = &rest[authority.len()..];
    let mut stream = std::net::TcpStream::connect(authority)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    stream.write_all(format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n").as_bytes())?;
    stream.flush()?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response)
}

/// The "browser": open the authorization link, take the redirect it answers with, and follow
/// that to the loopback listener. Returns the loopback reply text.
pub(crate) fn browser_approves(text: &str) -> String {
    let link = text
        .split_once('\n')
        .map(|(_, link)| link)
        .expect("the link is on the line after the instruction");
    let authorized = http_get(link).expect("authorize endpoint answered");
    let location = authorized
        .lines()
        .find_map(|line| line.strip_prefix("Location: ").map(str::to_owned))
        .expect("authorize endpoint redirected");
    http_get(&location).expect("the loopback listener answered")
}
