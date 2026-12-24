//! GitHub Copilot sign-in: the GitHub device flow and the exchange for a short-lived Copilot
//! token. Network calls go through the same [`Transport`] the model requests use, so tests can
//! script every response.
//!
//! The flow is the one editor integrations use: request a device code for Copilot's public OAuth
//! client, poll `login/oauth/access_token` until the person authorizes it, then exchange the GitHub
//! token at `copilot_internal/v2/token` for a Copilot API token and base URL.

use std::sync::Arc;

use barehand_core::CancelToken;
use barehand_http::{HttpRequest, Transport};
use crate::connections::sign_in_reply as send;
use serde_json::Value;

/// Copilot's public editor OAuth client id, the same for every user.
pub const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
/// The scope the editor client asks for.
pub const SCOPE: &str = "read:user";
/// Where a person types the device code.
pub const VERIFICATION_URI: &str = "https://github.com/login/device";
/// The Copilot API when the token exchange names no other endpoint.
pub const DEFAULT_API: &str = "https://api.githubcopilot.com";
/// The integration id the Copilot gateway requires on its requests.
pub const INTEGRATION_ID: &str = "vscode-chat";
/// The editor version header the gateway expects.
pub const EDITOR_VERSION: &str = "vscode/1.99.0";

const DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const EXCHANGE_URL: &str = "https://api.github.com/copilot_internal/v2/token";

/// One device-flow grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCode {
    /// The opaque code the poll sends back.
    pub device_code: String,
    /// The short code the person types at the verification page.
    pub user_code: String,
    /// Where to type it.
    pub verification_uri: String,
    /// How long the grant stays valid, in seconds.
    pub expires_in: u64,
    /// The smallest poll interval GitHub allows, in seconds.
    pub interval: u64,
}

/// What a poll of the token endpoint produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Poll {
    /// The person has not authorized the app yet.
    Pending,
    /// GitHub asked for a slower poll.
    SlowDown,
    /// The grant expired; start over.
    Expired,
    /// The person declined.
    Denied,
    /// The exchange succeeded.
    Token {
        /// The GitHub access token.
        token: String,
    },
}

/// A short-lived Copilot API token and the endpoint it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotSession {
    /// The bearer token for `api`.
    pub token: String,
    /// Unix time when `token` stops working.
    pub expires_at: u64,
    /// The API base URL, from the exchange or the default.
    pub api: String,
}

fn json(body: &str) -> Result<Value, String> {
    serde_json::from_str(body).map_err(|error| format!("the server's reply was not JSON: {error}"))
}

/// Step one: ask GitHub for a device code.
pub fn request_device_code(
    transport: &dyn Transport,
    cancel: &CancelToken,
) -> Result<DeviceCode, String> {
    let body = serde_json::json!({"client_id": CLIENT_ID, "scope": SCOPE}).to_string();
    let request = HttpRequest::post_json(DEVICE_CODE_URL, body.into_bytes())
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
    let (status, body) = send(transport, cancel, &request)?;
    if !(200..300).contains(&status) {
        return Err(format!("GitHub answered {status}: {}", short(&body)));
    }
    let value = json(&body)?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return Err(format!("GitHub refused a device code: {error}"));
    }
    let device_code = value
        .get("device_code")
        .and_then(Value::as_str)
        .ok_or("the device-code reply had no `device_code`")?;
    let user_code = value
        .get("user_code")
        .and_then(Value::as_str)
        .ok_or("the device-code reply had no `user_code`")?;
    Ok(DeviceCode {
        device_code: device_code.to_owned(),
        user_code: user_code.to_owned(),
        verification_uri: value
            .get("verification_uri")
            .and_then(Value::as_str)
            .unwrap_or(VERIFICATION_URI)
            .to_owned(),
        expires_in: value.get("expires_in").and_then(Value::as_u64).unwrap_or(900).min(86_400),
        interval: value.get("interval").and_then(Value::as_u64).unwrap_or(5),
    })
}

/// Step two: poll until the person authorizes, slows down, or the grant ends.
pub fn poll_access_token(
    transport: &dyn Transport,
    cancel: &CancelToken,
    audience: &DeviceCode,
) -> Result<Poll, String> {
    let form = format!(
        "client_id={CLIENT_ID}&device_code={}&grant_type=urn:ietf:params:oauth:grant-type:device_code",
        audience.device_code
    );
    let request = HttpRequest::post_json(ACCESS_TOKEN_URL, form.into_bytes())
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded");
    let (status, body) = send(transport, cancel, &request)?;
    let value = json(&body)?;
    match value.get("error").and_then(Value::as_str) {
        Some("authorization_pending") => return Ok(Poll::Pending),
        Some("slow_down") => return Ok(Poll::SlowDown),
        Some("expired_token") => return Ok(Poll::Expired),
        Some("access_denied") => return Ok(Poll::Denied),
        Some(other) => return Err(format!("GitHub refused the sign-in: {other}")),
        None => {}
    }
    if let Some(token) = value.get("access_token").and_then(Value::as_str) {
        if token.is_empty() {
            return Err("GitHub returned an empty access token".to_owned());
        }
        return Ok(Poll::Token {
            token: token.to_owned(),
        });
    }
    if !(200..300).contains(&status) {
        return Err(format!("GitHub answered {status}: {}", short(&body)));
    }
    Err(format!("the token reply was not understood: {}", short(&body)))
}

/// Step three: exchange the GitHub token for a Copilot API token.
pub fn exchange(
    transport: &dyn Transport,
    cancel: &CancelToken,
    github_token: &str,
) -> Result<CopilotSession, String> {
    let request = HttpRequest::get(EXCHANGE_URL)
        .header("Accept", "application/json")
        .header("Authorization", format!("token {github_token}"))
        .header("Copilot-Integration-Id", INTEGRATION_ID)
        .header("Editor-Version", EDITOR_VERSION);
    let (status, body) = send(transport, cancel, &request)?;
    if status == 401 || status == 403 {
        return Err("GitHub did not accept this sign-in; sign in again".to_owned());
    }
    if !(200..300).contains(&status) {
        return Err(format!("GitHub answered {status}: {}", short(&body)));
    }
    let value = json(&body)?;
    let token = value
        .get("token")
        .and_then(Value::as_str)
        .ok_or("the Copilot token reply had no `token`")?;
    let expires_at = value
        .get("expires_at")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let api = value
        .get("endpoints")
        .and_then(|endpoints| endpoints.get("api"))
        .and_then(Value::as_str)
        .filter(|api| !api.trim().is_empty())
        .unwrap_or(DEFAULT_API)
        .to_owned();
    Ok(CopilotSession {
        token: token.to_owned(),
        expires_at,
        api,
    })
}

/// The headers every Copilot API request needs.
pub fn api_headers() -> Vec<(String, String)> {
    vec![
        ("Copilot-Integration-Id".into(), INTEGRATION_ID.into()),
        ("Editor-Version".into(), EDITOR_VERSION.into()),
        (
            "User-Agent".into(),
            "GitHubCopilotChat/0.26.0".into(),
        ),
    ]
}

fn short(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() > 200 {
        format!("{}…", text.chars().take(200).collect::<String>())
    } else {
        text.to_owned()
    }
}

/// Where a sign-in is in its lifecycle, for the Settings button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInState {
    /// No stored token.
    SignedOut,
    /// A device code awaits the person.
    Waiting {
        /// The code to type.
        user_code: String,
        /// Where to type it.
        verification_uri: String,
    },
    /// A GitHub token is stored, and a Copilot token is being checked.
    Verifying,
    /// A Copilot token works until `expires_at`.
    SignedIn {
        /// Unix time when the Copilot token lapses.
        expires_at: u64,
    },
}

/// The whole sign-in in one call: request a code, then poll until authorized or the grant ends.
/// `sleep` is injected so tests do not wait.
pub fn sign_in(
    transport: &dyn Transport,
    cancel: &CancelToken,
    announce: &mut dyn FnMut(&DeviceCode),
    sleep: &mut dyn FnMut(u64),
) -> Result<CopilotSession, String> {
    let audience = request_device_code(transport, cancel)?;
    announce(&audience);
    let mut wait = audience.interval.max(1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(audience.expires_in);
    loop {
        if cancel.is_cancelled() {
            return Err("the sign-in was cancelled".to_owned());
        }
        if std::time::Instant::now() >= deadline {
            return Err("the device code expired; start the sign-in again".to_owned());
        }
        match poll_access_token(transport, cancel, &audience)? {
            Poll::Pending => {}
            Poll::SlowDown => wait = wait.saturating_add(5),
            Poll::Expired => return Err("the device code expired; start the sign-in again".to_owned()),
            Poll::Denied => return Err("the GitHub authorization was declined".to_owned()),
            Poll::Token { token } => {
                return exchange(transport, cancel, &token);
            }
        }
        sleep(wait);
    }
}

/// Shared handle for a sign-in run in a worker thread.
pub type SharedSignIn = Arc<std::sync::Mutex<SignInState>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ScriptedTransport;


    fn cancel() -> CancelToken {
        CancelToken::new()
    }

    #[test]
    fn a_device_code_is_requested_with_the_editor_client() {
        let transport = ScriptedTransport::new(vec![(
            200,
            r#"{"device_code":"dev-1","user_code":"ABCD-1234","verification_uri":"https://github.com/login/device","expires_in":900,"interval":5}"#,
        )]);
        let code = request_device_code(&transport, &cancel()).expect("device code");
        assert_eq!(code.device_code, "dev-1");
        assert_eq!(code.user_code, "ABCD-1234");
        assert_eq!(code.interval, 5);
        let request = transport.only_request();
        assert!(request.starts_with(&format!("POST {DEVICE_CODE_URL}")), "{request}");
        assert!(request.contains(CLIENT_ID), "{request}");
        assert!(request.contains(SCOPE), "{request}");
    }

    #[test]
    fn polling_understands_pending_slow_down_and_a_token() {
        let transport = ScriptedTransport::new(vec![
            (200, r#"{"error":"authorization_pending"}"#),
            (200, r#"{"error":"slow_down"}"#),
            (200, r#"{"access_token":"gho_abc"}"#),
        ]);
        let audience = DeviceCode {
            device_code: "dev-1".into(),
            user_code: "ABCD".into(),
            verification_uri: VERIFICATION_URI.into(),
            expires_in: 900,
            interval: 5,
        };
        let cancel = cancel();
        assert_eq!(poll_access_token(&transport, &cancel, &audience).unwrap(), Poll::Pending);
        assert_eq!(poll_access_token(&transport, &cancel, &audience).unwrap(), Poll::SlowDown);
        assert_eq!(
            poll_access_token(&transport, &cancel, &audience).unwrap(),
            Poll::Token {
                token: "gho_abc".into()
            }
        );
        let request = transport.requests().pop().expect("a poll request");
        assert!(request.contains("device_code=dev-1"), "{request}");
        assert!(
            request.contains("grant_type=urn:ietf:params:oauth:grant-type:device_code"),
            "{request}"
        );
    }

    #[test]
    fn an_expired_or_denied_grant_ends_the_flow() {
        let transport = ScriptedTransport::new(vec![
            (200, r#"{"error":"expired_token"}"#),
            (200, r#"{"error":"access_denied"}"#),
            (403, r#"{"message":"forbidden"}"#),
        ]);
        let audience = DeviceCode {
            device_code: "dev-1".into(),
            user_code: "ABCD".into(),
            verification_uri: VERIFICATION_URI.into(),
            expires_in: 900,
            interval: 5,
        };
        let cancel = cancel();
        assert_eq!(poll_access_token(&transport, &cancel, &audience).unwrap(), Poll::Expired);
        assert_eq!(poll_access_token(&transport, &cancel, &audience).unwrap(), Poll::Denied);
        assert!(poll_access_token(&transport, &cancel, &audience).is_err());
    }

    #[test]
    fn the_exchange_returns_a_token_expiry_and_api() {
        let transport = ScriptedTransport::new(vec![(
            200,
            r#"{"token":"tid_abc","expires_at":1760000000,"endpoints":{"api":"https://api.example.test"}}"#,
        )]);
        let session = exchange(&transport, &cancel(), "gho_abc").expect("exchange");
        assert_eq!(session.token, "tid_abc");
        assert_eq!(session.expires_at, 1_760_000_000);
        assert_eq!(session.api, "https://api.example.test");
        let request = transport.only_request();
        assert!(request.contains("Authorization: token gho_abc"), "{request}");
        assert!(request.contains(INTEGRATION_ID), "{request}");

        let default = ScriptedTransport::new(vec![(200, r#"{"token":"tid_abc","expires_at":5}"#)]);
        assert_eq!(exchange(&default, &cancel(), "gho_abc").unwrap().api, DEFAULT_API);
    }

    #[test]
    fn a_rejected_exchange_asks_for_a_new_sign_in() {
        let transport = ScriptedTransport::new(vec![(401, r#"{"message":"bad credentials"}"#)]);
        let error = exchange(&transport, &cancel(), "gho_bad").unwrap_err();
        assert!(error.contains("sign in again"), "{error}");
    }

    #[test]
    fn the_whole_sign_in_announces_the_code_then_exchanges() {
        let transport = ScriptedTransport::new(vec![
            (
                200,
                r#"{"device_code":"dev-1","user_code":"WXYZ-9876","expires_in":60,"interval":1}"#,
            ),
            (200, r#"{"error":"authorization_pending"}"#),
            (200, r#"{"access_token":"gho_abc"}"#),
            (200, r#"{"token":"tid_abc","expires_at":99}"#),
        ]);
        let cancel = cancel();
        let mut seen_code: Option<String> = None;
        let mut sleep_calls = 0usize;
        let mut announce = |code: &DeviceCode| seen_code = Some(code.user_code.clone());
        let session = sign_in(
            &transport,
            &cancel,
            &mut announce,
            &mut |_| sleep_calls += 1,
        )
        .expect("sign in");
        assert_eq!(session.token, "tid_abc");
        assert_eq!(seen_code.as_deref(), Some("WXYZ-9876"));
        assert_eq!(sleep_calls, 1, "one wait after the pending poll");
    }
}
