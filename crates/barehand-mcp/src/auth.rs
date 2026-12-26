//! The one place the HTTP transport turns a refused request into a sign-in: a 401 that names a
//! Bearer challenge (or arrives on a server that has no `Authorization` header of its own) renews
//! the token, or opens the browser once, and hands the message back for one more try.
//!
//! The policy lives here so the HTTP transport stays a transport. Nothing in this module prints
//! to stdout: the link and instructions go to stderr, where a JSON-RPC peer and a shell caller
//! reading tool results from stdout are both safe from them.

use barehand_core::config::McpServerConfig;

use crate::oauth::{self, LoginOptions};

/// The environment switch that turns the browser sign-in off: `BAREHAND_MCP_AUTOLOGIN=0`.
/// `FREEHAND_MCP_AUTOLOGIN` is read as the same switch for people migrating from FreeHand.
const AUTOLOGIN_ENV: &str = "BAREHAND_MCP_AUTOLOGIN";
const LEGACY_AUTOLOGIN_ENV: &str = "FREEHAND_MCP_AUTOLOGIN";

/// Whether a 401 may open the browser. A 401 without a challenge never does: it is not asking for
/// a sign-in.
pub(crate) fn auto_signin(challenge: &str) -> bool {
    !challenge.is_empty()
        && std::env::var(AUTOLOGIN_ENV).ok().as_deref() != Some("0")
        && std::env::var(LEGACY_AUTOLOGIN_ENV).ok().as_deref() != Some("0")
}

/// The token to try this message again with after the server answered 401 to `stale`, or none
/// when the person must sign in themselves. Every sign-in link is written to stderr when it is
/// produced: a later renewal or a second server must be able to show its own link too.
///
/// A test may install a sink to receive the link instead and play the browser for it (a test
/// cannot read its own stderr back). The worker thread the HTTP transport uses therefore reads a
/// process-wide sink; the tests that use it are serialized.
pub(crate) fn renewed_token(
    name: &str,
    spec: &McpServerConfig,
    stale: Option<&str>,
    challenge: &str,
    options: &LoginOptions,
) -> Result<Option<String>, oauth::OAuthError> {
    let url = spec.url.as_deref().unwrap_or_default().trim();
    let auto = auto_signin(challenge);
    #[cfg(test)]
    if let Some(sender) = TEST_SENDER.lock().ok().and_then(|guard| guard.clone()) {
        // A test sink means the test thread itself plays the browser by visiting the link it
        // receives. Never also launch the person's real browser through ShellExecuteW.
        let mut options = options.clone();
        options.open_browser = false;
        return oauth::renew_with_options(name, url, spec, stale, challenge, auto, options, &mut |text| {
            let _ = sender.send(text.to_owned());
        });
    }
    oauth::renew_with_options(name, url, spec, stale, challenge, auto, options.clone(), &mut |text| {
        eprintln!("{text}");
    })
}

/// Where a test collects the link instead of stderr: a sender it set for the calls it drives.
#[cfg(test)]
pub(crate) static TEST_SENDER: std::sync::Mutex<Option<std::sync::mpsc::Sender<String>>> = std::sync::Mutex::new(None);
