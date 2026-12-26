//! The HTTP transport's OAuth path against the fake server: a first call that gets 401 signs in
//! through the browser and retries once; an `Authorization` header of the person's own wins; and
//! a 401 without a Bearer challenge never opens a browser.

use std::sync::Mutex;
use std::time::Duration;

use barehand_core::config::McpServerConfig;

use super::oauth_tests_fake::{Fake, http_get};
use crate::auth;
use crate::oauth::TEST_STORE;

static SERIAL: Mutex<()> = Mutex::new(());

/// Redirect the public API's store to a throwaway file for the length of one test.
struct Store(std::path::PathBuf);

impl Store {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "barehand-mcp-http-oauth-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mcp-oauth.json");
        *TEST_STORE.lock().unwrap() = Some(path.clone());
        Self(dir)
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        *TEST_STORE.lock().unwrap() = None;
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Read the sign-in link from `login_text` and let the browser visit it and follow its redirect.
fn approve(login_text: &str) {
    let link = login_text
        .split_once('\n')
        .map(|(_, link)| link)
        .expect("the link follows the instruction");
    let authorized = http_get(link).unwrap();
    let location = authorized
        .lines()
        .find_map(|line| line.strip_prefix("Location: ").map(str::to_owned))
        .expect("the authorization endpoint redirected");
    let reply = http_get(&location).unwrap();
    assert!(reply.contains("sign-in finished"), "{reply}");
}

/// Play the browser for a link printed on stderr: the transport's worker thread is the one that
/// signs in, so the link arrives on a channel the test installed in `auth::TEST_SENDER`.
fn browser_for_sign_in(link_rx: &std::sync::mpsc::Receiver<String>) {
    let text = link_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the link was reported");
    approve(&text);
}

fn open(name: &str, spec: &McpServerConfig) -> Result<crate::Client, String> {
    crate::Client::open_named(name, spec, Duration::from_secs(20)).map_err(|error| error.0)
}

fn with_browser<T>(test: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let launches_before = crate::oauth::TEST_SYSTEM_BROWSER_CALLS.load(std::sync::atomic::Ordering::SeqCst);
    let (link_tx, link_rx) = std::sync::mpsc::channel::<String>();
    *auth::TEST_SENDER.lock().unwrap() = Some(link_tx);
    let browser = std::thread::spawn(move || browser_for_sign_in(&link_rx));
    let result = test();
    browser.join().unwrap();
    *auth::TEST_SENDER.lock().unwrap() = None;
    assert_eq!(
        crate::oauth::TEST_SYSTEM_BROWSER_CALLS.load(std::sync::atomic::Ordering::SeqCst),
        launches_before,
        "a test must never launch the OS default browser"
    );
    result
}

#[test]
fn the_first_call_401_signs_in_and_the_token_is_then_used() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _store = Store::new("first");
    let fake = Fake::start();
    let spec = McpServerConfig {
        url: Some(fake.url.clone()),
        ..McpServerConfig::default()
    };
    let mut client = with_browser(|| open("docs", &spec)).unwrap();
    let tools = client.tools().unwrap();
    assert_eq!(tools[0]["name"], "search");
    let requests = fake.requests();
    let mcp: Vec<_> = requests.iter().filter(|record| record.target == "/mcp").collect();
    let tokens: Vec<Option<&str>> = mcp.iter().map(|record| record.header("Authorization")).collect();
    assert_eq!(tokens[0], None, "the first call carried no token");
    assert!(
        tokens[1..]
            .iter()
            .all(|token| token.is_some_and(|token| token == "Bearer tok-1")),
        "after the sign-in every call carried the token: {tokens:?}"
    );
    let exchanges = requests.iter().filter(|record| record.target == "/token").count();
    assert_eq!(exchanges, 1);
    assert_eq!(requests.iter().filter(|record| record.target == "/reg").count(), 1);
    // The token stays saved for the next process: the second call sends it without signing in.
    assert!(crate::oauth::is_signed_in("docs", &fake.url));
}

#[test]
fn signing_in_again_after_revocation_does_not_open_a_browser_twice_for_one_call() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _store = Store::new("revoked");
    let fake = Fake::start();
    let spec = McpServerConfig {
        url: Some(fake.url.clone()),
        ..McpServerConfig::default()
    };
    let mut client = with_browser(|| open("docs", &spec)).unwrap();
    client.tools().unwrap();

    // The server now refuses the saved token and the refresh token: a fresh call signs in again.
    fake.revoke_all();
    fake.change(|behavior| behavior.refresh_ok = false);
    // A new connection is the next process's first call: no initialize token, 401, sign-in, retry.
    let mut second = with_browser(|| open("docs", &spec)).unwrap();
    assert_eq!(second.tools().unwrap()[0]["name"], "search");
}

#[test]
fn an_authorization_header_of_the_persons_own_is_used_instead_of_a_sign_in() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _store = Store::new("own-header");
    let fake = Fake::start();
    fake.issue("mine");
    let spec = McpServerConfig {
        url: Some(fake.url.clone()),
        headers: [("Authorization".to_owned(), "Bearer mine".to_owned())]
            .into_iter()
            .collect(),
        ..McpServerConfig::default()
    };
    let (link_tx, link_rx) = std::sync::mpsc::channel::<String>();
    *auth::TEST_SENDER.lock().unwrap() = Some(link_tx);
    let mut client = open("docs", &spec).unwrap();
    assert_eq!(client.tools().unwrap()[0]["name"], "search");
    *auth::TEST_SENDER.lock().unwrap() = None;
    assert!(link_rx.try_recv().is_err(), "nothing was offered");
    let requests = fake.requests();
    assert!(
        requests
            .iter()
            .all(|record| record.target != "/reg" && record.target != "/token")
    );
    assert!(
        requests
            .iter()
            .filter(|record| record.target == "/mcp")
            .all(|record| record.header("Authorization") == Some("Bearer mine"))
    );
}

#[test]
fn a_401_without_a_challenge_does_not_open_a_browser_and_names_the_command() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _store = Store::new("no-challenge");
    let fake = Fake::start();
    fake.change(|behavior| behavior.use_scope_challenge = false);
    let spec = McpServerConfig {
        url: Some(fake.url.clone()),
        ..McpServerConfig::default()
    };
    let (link_tx, link_rx) = std::sync::mpsc::channel::<String>();
    *auth::TEST_SENDER.lock().unwrap() = Some(link_tx);
    let Err(error) = open("docs", &spec) else {
        panic!("the call was not refused")
    };
    *auth::TEST_SENDER.lock().unwrap() = None;
    assert!(error.contains("HTTP 401"), "{error}");
    assert!(error.contains("barehand -u docs bu-login"), "{error}");
    assert!(link_rx.try_recv().is_err(), "no sign-in link and no browser");
    let requests = fake.requests();
    assert!(
        requests
            .iter()
            .all(|record| record.target != "/reg" && record.target != "/token")
    );
}

#[test]
fn a_401_with_a_bearer_challenge_but_no_registration_names_the_config_key() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _store = Store::new("no-registration");
    let fake = Fake::start();
    fake.change(|behavior| behavior.registration_hidden = true);
    let spec = McpServerConfig {
        url: Some(fake.url.clone()),
        ..McpServerConfig::default()
    };
    let (link_tx, link_rx) = std::sync::mpsc::channel::<String>();
    *auth::TEST_SENDER.lock().unwrap() = Some(link_tx);
    let Err(error) = open("docs", &spec) else {
        panic!("the call was not refused")
    };
    *auth::TEST_SENDER.lock().unwrap() = None;
    assert!(error.contains("Signing in failed"), "{error}");
    assert!(error.contains("client_id"), "{error}");
    assert!(link_rx.try_recv().is_err(), "no link without a registration endpoint");
}
