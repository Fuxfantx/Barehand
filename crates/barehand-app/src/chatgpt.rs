//! Sign in with ChatGPT: the PKCE authorization-code flow Codex CLI uses, its localhost callback,
//! the token exchange and refresh, and the tokens the ChatGPT backend takes.
//!
//! The browser flow needs a one-shot listener on `http://localhost:1455/auth/callback`; the
//! authorization URL must use the `localhost` host (the auth service pins that exact redirect URI).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use barehand_core::CancelToken;
use barehand_core::{base64, digest::sha256};
use barehand_http::{HttpRequest, Transport};
use serde_json::Value;

/// Codex CLI's public OAuth client id, the same for every user.
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Where the browser authorizes.
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
/// Where the code is exchanged.
pub const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
/// The pinned callback; the host must be `localhost`, not `127.0.0.1`.
pub const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
/// The scopes Codex asks for.
pub const SCOPE: &str = "openid profile email offline_access";
/// The originator Codex sends.
pub const ORIGINATOR: &str = "codex_cli_rs";
/// The ChatGPT backend the access token is good for.
pub const API_BASE: &str = "https://chatgpt.com/backend-api/codex";
/// The Codex client version sent with the account's model catalog request. The service filters
/// out models that need a newer client (GPT-6.2 needs 0.166.0 and GPT-6.3 needs 0.177.1), so
/// this must be advanced with the catalog even when the OAuth flow itself is unchanged.
pub const CODEX_CLIENT_VERSION: &str = "0.179.0";

pub(crate) const CALLBACK_PORT: u16 = 1455;

/// The headers the ChatGPT backend takes for this account, shared by turns and model discovery.
#[must_use]
pub fn plan_headers(account_id: Option<&str>) -> Vec<(String, String)> {
    let mut headers = vec![
        ("originator".to_owned(), ORIGINATOR.to_owned()),
        ("User-Agent".to_owned(), "Barehand".to_owned()),
        ("OpenAI-Beta".to_owned(), "responses=experimental".to_owned()),
    ];
    if let Some(account_id) = account_id.filter(|account| !account.is_empty()) {
        headers.push(("chatgpt-account-id".to_owned(), account_id.to_owned()));
    }
    headers
}

/// A PKCE pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pkce {
    /// The secret kept by the app.
    pub verifier: String,
    /// The S256 challenge sent in the authorization URL.
    pub challenge: String,
}

impl Pkce {
    /// A fresh verifier and its challenge.
    #[must_use]
    pub fn new() -> Self {
        let verifier = barehand_platform::system::random_hex(32).unwrap_or_else(|_| {
            // A fixed verifier would still work locally but must never be used for a real sign-in;
            // the platform random source is available on Windows, so this is only a last resort.
            "barehand-pkce-fallback-verifier-0000000000000000000000".to_owned()
        });
        let challenge = base64::encode_urlsafe(&sha256(verifier.as_bytes()));
        Self { verifier, challenge }
    }
}

impl Default for Pkce {
    fn default() -> Self {
        Self::new()
    }
}

/// A random state parameter for the authorization URL.
pub fn state() -> String {
    barehand_platform::system::random_hex(16).unwrap_or_else(|_| "barehand".to_owned())
}

/// The URL the browser opens.
pub fn authorization_url(pkce: &Pkce, state: &str) -> String {
    let encode = |text: &str| {
        text.chars()
            .map(|ch| match ch {
                ' ' => "%20".to_owned(),
                '/' => "%2F".to_owned(),
                ':' => "%3A".to_owned(),
                '&' => "%26".to_owned(),
                '=' => "%3D".to_owned(),
                '?' => "%3F".to_owned(),
                _ => ch.to_string(),
            })
            .collect::<String>()
    };
    format!(
        "{AUTHORIZE_URL}?response_type=code&client_id={CLIENT_ID}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}&originator={ORIGINATOR}",
        encode(REDIRECT_URI),
        encode(SCOPE),
        pkce.challenge,
        encode(state)
    )
}

/// Tokens from the exchange or a refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokens {
    /// The bearer token for the ChatGPT backend.
    pub access_token: String,
    /// The token that renews the access token.
    pub refresh_token: Option<String>,
    /// Unix time when the access token lapses.
    pub expires_at: u64,
    /// The ChatGPT account id, when the id token names one.
    pub account_id: Option<String>,
}

impl Tokens {
    /// Parse a token response; a refresh response may omit the refresh token.
    #[must_use]
    pub fn from_json(value: &Value, previous_refresh: Option<&str>) -> Option<Self> {
        let access_token = value.get("access_token").and_then(Value::as_str)?;
        if access_token.is_empty() {
            return None;
        }
        let refresh_token = value
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .or_else(|| previous_refresh.map(str::to_owned));
        let expires_at = now().saturating_add(value.get("expires_in").and_then(Value::as_u64).unwrap_or(3600));
        let account_id = value
            .get("id_token")
            .and_then(Value::as_str)
            .and_then(account_id_from_id_token);
        Some(Self {
            access_token: access_token.to_owned(),
            refresh_token,
            expires_at,
            account_id,
        })
    }

    /// Serialize for the credential store.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "expires_at": self.expires_at,
            "account_id": self.account_id,
        })
        .to_string()
    }

    /// Read tokens written by [`Self::to_json`].
    #[must_use]
    pub fn from_stored(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text.trim()).ok()?;
        Some(Self {
            access_token: value.get("access_token").and_then(Value::as_str)?.to_owned(),
            refresh_token: value.get("refresh_token").and_then(Value::as_str).map(str::to_owned),
            expires_at: value.get("expires_at").and_then(Value::as_u64).unwrap_or(0),
            account_id: value.get("account_id").and_then(Value::as_str).map(str::to_owned),
        })
    }

    /// Whether the access token is expired or about to be.
    #[must_use]
    pub fn needs_refresh(&self, margin: u64) -> bool {
        self.expires_at <= now().saturating_add(margin)
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or(0)
}

/// The ChatGPT account id inside the id token's JWT claims, when present.
#[must_use]
pub fn account_id_from_id_token(id_token: &str) -> Option<String> {
    let payload = id_token.split('.').nth(1)?;
    let bytes = decode_urlsafe(payload).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    claims
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .or_else(|| claims.get("chatgpt_account_id").and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// URL-safe base64 decoding for JWT payloads.
fn decode_urlsafe(input: &str) -> Result<Vec<u8>, String> {
    let mut padded = input.replace('-', "+").replace('_', "/");
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    base64::decode(&padded)
}

fn post_form(transport: &dyn Transport, cancel: &CancelToken, form: &str) -> Result<(u16, String), String> {
    let request = HttpRequest::post_json(TOKEN_URL, form.as_bytes().to_vec())
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded");
    crate::connections::sign_in_reply(transport, cancel, &request)
}

/// Exchange the authorization code for tokens.
pub fn exchange_code(
    transport: &dyn Transport,
    cancel: &CancelToken,
    code: &str,
    verifier: &str,
) -> Result<Tokens, String> {
    let form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={CLIENT_ID}&code_verifier={verifier}",
        percent(code),
        percent(REDIRECT_URI)
    );
    let (status, body) = post_form(transport, cancel, &form)?;
    let value: Value =
        serde_json::from_str(&body).map_err(|error| format!("the sign-in reply was not JSON: {error}"))?;
    if !(200..300).contains(&status) {
        let message = value
            .get("error_description")
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .unwrap_or("the code exchange failed");
        return Err(message.to_owned());
    }
    Tokens::from_json(&value, None).ok_or_else(|| "the sign-in reply had no access token".to_owned())
}

/// Renew an access token.
pub fn refresh(transport: &dyn Transport, cancel: &CancelToken, refresh_token: &str) -> Result<Tokens, String> {
    let form = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={CLIENT_ID}",
        percent(refresh_token)
    );
    let (status, body) = post_form(transport, cancel, &form)?;
    let value: Value =
        serde_json::from_str(&body).map_err(|error| format!("the refresh reply was not JSON: {error}"))?;
    if !(200..300).contains(&status) {
        return Err(value
            .get("error_description")
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .unwrap_or("the refresh failed")
            .to_owned());
    }
    Tokens::from_json(&value, Some(refresh_token)).ok_or_else(|| "the refresh reply had no access token".to_owned())
}

fn percent(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The `code` and `state` a callback request carries.
pub fn parse_callback(request_line: &str) -> Result<(String, String), String> {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        return Err("the callback was not a GET request".to_owned());
    }
    let query = target
        .split_once('?')
        .map(|(_, query)| query)
        .ok_or("the callback had no query string")?;
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value);
        match name {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "error" => error = Some(value),
            _ => {}
        }
    }
    if let Some(error) = error {
        return Err(format!("the authorization failed: {error}"));
    }
    let code = code.filter(|code| !code.is_empty()).ok_or("the callback had no code")?;
    let state = state.ok_or("the callback had no state")?;
    Ok((code, state))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            )
        {
            out.push(char::from_u32(high * 16 + low).unwrap_or('?'));
            index += 3;
        } else {
            out.push(bytes[index] as char);
            index += 1;
        }
    }
    out
}

/// Bind the callback port before the browser opens, so a busy port fails early.
pub fn bind_callback(port: u16) -> Result<TcpListener, String> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|error| format!("the callback port {port} is not available: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("the callback listener could not be configured: {error}"))?;
    Ok(listener)
}

/// Wait on an already bound listener for the authorization redirect.
pub fn callback_code(listener: &TcpListener, cancel: &CancelToken, expected_state: &str) -> Result<String, String> {
    let started = std::time::Instant::now();
    loop {
        if cancel.is_cancelled() {
            return Err("the sign-in was cancelled".to_owned());
        }
        if started.elapsed() > Duration::from_secs(300) {
            return Err("the browser did not return an authorization code in five minutes".to_owned());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let line = request.lines().next().unwrap_or_default();
                let (code, state) = match parse_callback(line) {
                    Ok(pair) => pair,
                    Err(error) => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nBarehand could not read the sign-in code.",
                        );
                        return Err(error);
                    }
                };
                if state != expected_state {
                    let _ = stream
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nSign-in request mismatch.");
                    return Err("the callback's state did not match the sign-in request".to_owned());
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<!doctype html><title>Barehand</title><p>Authorization received. Return to Barehand to check whether sign-in succeeded.</p>",
                );
                return Ok(code);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(format!("the callback listener failed: {error}")),
        }
    }
}

/// Shared sign-in state for a worker thread.
pub type SharedTokens = Arc<std::sync::Mutex<Option<Tokens>>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ScriptedTransport;

    fn cancel() -> CancelToken {
        CancelToken::new()
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    fn hex(bytes: &[u8; 32]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn pkce_matches_its_own_verifier() {
        let pkce = Pkce::new();
        let expected = base64::encode_urlsafe(&sha256(pkce.verifier.as_bytes()));
        assert_eq!(pkce.challenge, expected);
        assert!(pkce.challenge.len() >= 43);
        assert!(!pkce.verifier.is_empty());
    }

    #[test]
    fn the_authorization_url_names_the_pinned_callback_and_scopes() {
        let pkce = Pkce::new();
        let url = authorization_url(&pkce, "state-1");
        assert!(url.starts_with(AUTHORIZE_URL), "{url}");
        assert!(url.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"), "{url}");
        assert!(
            url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"),
            "{url}"
        );
        assert!(url.contains("code_challenge_method=S256"), "{url}");
        assert!(url.contains(&format!("code_challenge={}", pkce.challenge)), "{url}");
        assert!(url.contains("state=state-1"), "{url}");
    }

    #[test]
    fn a_callback_request_yields_the_code_and_state() {
        assert_eq!(
            parse_callback("GET /auth/callback?code=abc%2F123&state=s1 HTTP/1.1").unwrap(),
            ("abc/123".to_owned(), "s1".to_owned())
        );
        assert!(parse_callback("GET /auth/callback?error=access_denied HTTP/1.1").is_err());
        assert!(parse_callback("GET /auth/callback HTTP/1.1").is_err());
    }

    #[test]
    fn the_code_exchange_sends_the_verifier_and_reads_tokens() {
        let transport = ScriptedTransport::new(vec![(
            200,
            r#"{"access_token":"at","refresh_token":"rt","expires_in":3600,"id_token":"a.b.c"}"#,
        )]);
        let tokens = exchange_code(&transport, &cancel(), "abc/123", "verifier").unwrap();
        assert_eq!(tokens.access_token, "at");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt"));
        assert!(tokens.expires_at > now());
        let request = transport.only_request();
        assert!(request.contains("code=abc%2F123"), "{request}");
        assert!(
            request.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"),
            "{request}"
        );
        assert!(request.contains("code_verifier=verifier"), "{request}");
    }

    #[test]
    fn a_failed_exchange_surfaces_the_oauth_error_description() {
        let transport = ScriptedTransport::new(vec![(
            400,
            r#"{"error":"invalid_grant","error_description":"the code is expired"}"#,
        )]);
        let error = exchange_code(&transport, &cancel(), "abc", "verifier").unwrap_err();
        assert!(error.contains("the code is expired"), "{error}");
    }

    #[test]
    fn refresh_keeps_the_previous_refresh_token_when_the_reply_omits_it() {
        let transport = ScriptedTransport::new(vec![(200, r#"{"access_token":"at2","expires_in":60}"#)]);
        let tokens = refresh(&transport, &cancel(), "rt").unwrap();
        assert_eq!(tokens.access_token, "at2");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt"));
        let request = transport.only_request();
        assert!(request.contains("grant_type=refresh_token"), "{request}");
        assert!(request.contains("refresh_token=rt"), "{request}");
    }

    #[test]
    fn stored_tokens_round_trip_and_flag_expiry() {
        let tokens = Tokens {
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            expires_at: now() + 10,
            account_id: Some("acct".into()),
        };
        let text = tokens.to_json();
        let parsed = Tokens::from_stored(&text).expect("stored tokens");
        assert_eq!(parsed.access_token, "at");
        assert_eq!(parsed.account_id.as_deref(), Some("acct"));
        assert!(parsed.needs_refresh(60));
        let later = Tokens {
            expires_at: now() + 3600,
            ..tokens
        };
        assert!(!later.needs_refresh(60));
    }

    #[test]
    fn the_account_id_comes_from_the_id_token_claims() {
        let payload = base64::encode_urlsafe(br#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct-1"}}"#);
        let id_token = format!("header.{payload}.signature");
        assert_eq!(account_id_from_id_token(&id_token).as_deref(), Some("acct-1"));
        assert!(account_id_from_id_token("no-dots").is_none());
    }

    #[test]
    fn the_loopback_callback_returns_the_authorization_code() {
        let listener = bind_callback(0).expect("an ephemeral callback port");
        let address = listener.local_addr().expect("the listener address");
        let client = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let mut stream = std::net::TcpStream::connect(address).expect("connect");
            stream
                .write_all(b"GET /auth/callback?code=cb-1&state=st-1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .expect("write the callback");
        });
        let code = callback_code(&listener, &cancel(), "st-1").expect("the callback");
        assert_eq!(code, "cb-1");
        client.join().unwrap();
    }
}
