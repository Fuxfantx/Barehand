//! Google Cloud sign-in for Vertex AI: read Application Default Credentials, refresh an
//! `authorized_user` grant, or ask the installed `gcloud` CLI for an access token. Service-account
//! JSON needs a signed JWT, which Barehand does not mint; those files fall back to `gcloud`.

use std::path::{Path, PathBuf};
use std::process::Command;

use barehand_core::CancelToken;
use barehand_http::{HttpRequest, Transport};
use serde_json::Value;

/// Where Google's token endpoint lives.
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// A Google access token and when it lapses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleToken {
    /// The bearer token.
    pub access_token: String,
    /// Unix time when it stops working.
    pub expires_at: u64,
    /// How the token was obtained, for Settings text.
    pub source: String,
}

impl GoogleToken {
    /// Serialize for the credential store.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "access_token": self.access_token,
            "expires_at": self.expires_at,
            "source": self.source,
        })
        .to_string()
    }

    /// Read a token written by [`Self::to_json`].
    #[must_use]
    pub fn from_stored(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text.trim()).ok()?;
        Some(Self {
            access_token: value.get("access_token").and_then(Value::as_str)?.to_owned(),
            expires_at: value.get("expires_at").and_then(Value::as_u64).unwrap_or(0),
            source: value
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("Google Cloud")
                .to_owned(),
        })
    }

    /// Whether the token is expired or about to be.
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

/// The Application Default Credentials file: `GOOGLE_APPLICATION_CREDENTIALS`, else gcloud's.
#[must_use]
pub fn adc_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let appdata = std::env::var_os("APPDATA")?;
    let path = PathBuf::from(appdata)
        .join("gcloud")
        .join("application_default_credentials.json");
    path.is_file().then_some(path)
}

/// Acquire a token from ADC, then from `gcloud`.
pub fn acquire(transport: &dyn Transport, cancel: &CancelToken) -> Result<GoogleToken, String> {
    let path = adc_path();
    acquire_with(path.as_deref(), &|| gcloud_token(cancel), transport, cancel)
}

/// [`acquire`] with the credential file and the gcloud reader injected, so tests need neither.
pub fn acquire_with(
    adc: Option<&Path>,
    gcloud: &dyn Fn() -> Result<String, String>,
    transport: &dyn Transport,
    cancel: &CancelToken,
) -> Result<GoogleToken, String> {
    // A readable authorized-user file is the first choice; anything it cannot supply falls back
    // to `gcloud`, exactly as an unreadable file does.
    if cancel.is_cancelled() {
        return Err("the sign-in was cancelled".into());
    }
    if let Some(path) = adc
        && let Ok(credentials) = read_authorized_user(path)
        && let Ok(token) = refresh_authorized_user(transport, cancel, &credentials)
    {
        return Ok(token);
    }
    if cancel.is_cancelled() {
        return Err("the sign-in was cancelled".into());
    }
    match gcloud() {
        Ok(token) => {
            let access_token = token.trim().to_owned();
            if access_token.is_empty() {
                return Err("gcloud returned no access token".to_owned());
            }
            Ok(GoogleToken {
                access_token,
                expires_at: now() + 3600,
                source: "gcloud CLI".to_owned(),
            })
        }
        Err(error) => Err(format!(
            "No Google Cloud credentials: {error}. Run `gcloud auth application-default login`, or set GOOGLE_APPLICATION_CREDENTIALS to an authorized-user file."
        )),
    }
}

/// The refresh fields of an `authorized_user` ADC file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AdcCredentials {
    client_id: String,
    client_secret: String,
    refresh_token: String,
}

fn read_authorized_user(path: &Path) -> Result<AdcCredentials, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let value: Value = serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    if value.get("type").and_then(Value::as_str) != Some("authorized_user") {
        return Err("the credentials are not an authorized-user grant".to_owned());
    }
    let field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("the credentials have no `{name}`"))
    };
    Ok(AdcCredentials {
        client_id: field("client_id")?,
        client_secret: field("client_secret")?,
        refresh_token: field("refresh_token")?,
    })
}

fn refresh_authorized_user(
    transport: &dyn Transport,
    cancel: &CancelToken,
    credentials: &AdcCredentials,
) -> Result<GoogleToken, String> {
    let form = format!(
        "client_id={}&client_secret={}&refresh_token={}&grant_type=refresh_token",
        percent(&credentials.client_id),
        percent(&credentials.client_secret),
        percent(&credentials.refresh_token)
    );
    let request = HttpRequest::post_json(TOKEN_URL, form.into_bytes())
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded");
    let (status, body) = crate::connections::sign_in_reply(transport, cancel, &request)?;
    let value: Value =
        serde_json::from_str(&body).map_err(|error| format!("the Google token reply was not JSON: {error}"))?;
    if !(200..300).contains(&status) {
        return Err(value
            .get("error_description")
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .unwrap_or("the Google token refresh failed")
            .to_owned());
    }
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or("the Google token reply had no access_token")?;
    let expires_in = value.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
    Ok(GoogleToken {
        access_token: access_token.to_owned(),
        expires_at: now().saturating_add(expires_in),
        source: "Application Default Credentials".to_owned(),
    })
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

/// Ask the installed `gcloud` for an access token.
fn gcloud_token(cancel: &CancelToken) -> Result<String, String> {
    let mut command = Command::new(if cfg!(windows) { "gcloud.cmd" } else { "gcloud" });
    command.args(["auth", "print-access-token"]);
    read_gcloud_token(&mut command, cancel)
}

/// Run one gcloud-shaped command and return its trimmed stdout.
fn read_gcloud_token(command: &mut Command, cancel: &CancelToken) -> Result<String, String> {
    let output =
        barehand_shell::process::JobChild::capture(command, cancel, std::time::Duration::from_secs(60), 64 * 1024)
            .map_err(|error| format!("gcloud could not run: {error}"))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if message.is_empty() {
            format!("gcloud exited with {}", output.status)
        } else {
            message
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ScriptedTransport;

    fn cancel() -> CancelToken {
        CancelToken::new()
    }

    fn temp_adc(json: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "barehand-adc-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&path, json).expect("write the fake ADC file");
        path
    }

    #[test]
    fn an_authorized_user_file_is_refreshed() {
        let path = temp_adc(
            r#"{"type":"authorized_user","client_id":"id","client_secret":"secret","refresh_token":"refresh"}"#,
        );
        let transport = ScriptedTransport::new(vec![(200, r#"{"access_token":"tok","expires_in":300}"#)]);
        let token = acquire_with(
            Some(path.as_path()),
            &|| Err("gcloud is not installed".to_owned()),
            &transport,
            &cancel(),
        )
        .expect("an ADC token");
        assert_eq!(token.access_token, "tok");
        assert!(token.expires_at > now());
        assert_eq!(token.source, "Application Default Credentials");
        let request = transport.only_request();
        assert!(request.contains("client_id=id"), "{request}");
        assert!(request.contains("refresh_token=refresh"), "{request}");
        assert!(request.contains("grant_type=refresh_token"), "{request}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_service_account_file_falls_back_to_gcloud() {
        let path =
            temp_adc(r#"{"type":"service_account","project_id":"p","private_key":"-----BEGIN PRIVATE KEY-----"}"#);
        let token = acquire_with(
            Some(path.as_path()),
            &|| Ok("gcloud-token\n".to_owned()),
            &ScriptedTransport::new(Vec::new()),
            &cancel(),
        )
        .expect("a gcloud token");
        assert_eq!(token.access_token, "gcloud-token");
        assert_eq!(token.source, "gcloud CLI");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_credentials_explain_the_two_ways_to_sign_in() {
        let error = acquire_with(
            None,
            &|| Err("gcloud could not run".to_owned()),
            &ScriptedTransport::new(Vec::new()),
            &cancel(),
        )
        .unwrap_err();
        assert!(error.contains("gcloud auth application-default login"), "{error}");
        assert!(error.contains("GOOGLE_APPLICATION_CREDENTIALS"), "{error}");
    }

    #[test]
    fn gcloud_output_is_trimmed_and_failures_keep_stderr() {
        #[cfg(windows)]
        let mut ok = {
            let mut command = Command::new("cmd");
            command.args(["/C", "echo gcloud-token"]);
            command
        };
        #[cfg(not(windows))]
        let mut ok = {
            let mut command = Command::new("sh");
            command.args(["-c", "echo gcloud-token"]);
            command
        };
        assert_eq!(read_gcloud_token(&mut ok, &cancel()).unwrap(), "gcloud-token");

        #[cfg(windows)]
        let mut bad = {
            let mut command = Command::new("cmd");
            command.args(["/C", "echo nope 1>&2 & exit 3"]);
            command
        };
        #[cfg(not(windows))]
        let mut bad = {
            let mut command = Command::new("sh");
            command.args(["-c", "echo nope >&2; exit 3"]);
            command
        };
        let error = read_gcloud_token(&mut bad, &cancel()).unwrap_err();
        assert!(error.contains("nope"), "{error}");
    }

    #[test]
    fn stored_tokens_round_trip_and_flag_expiry() {
        let token = GoogleToken {
            access_token: "tok".into(),
            expires_at: now() + 10,
            source: "Application Default Credentials".into(),
        };
        let parsed = GoogleToken::from_stored(&token.to_json()).expect("stored token");
        assert_eq!(parsed.access_token, "tok");
        assert!(parsed.needs_refresh(60));
        assert!(
            !GoogleToken {
                expires_at: now() + 3600,
                ..token
            }
            .needs_refresh(60)
        );
    }
}
