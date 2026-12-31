//! OAuth sign-in, renewal and revocation against a fake authorization server on loopback.
//!
//! Everything runs in-process on 127.0.0.1: the fake server plays both the MCP endpoint and its
//! authorization server, and the "browser" is the test thread opening the authorization link and
//! then following the redirect to the loopback listener Barehand opened.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use barehand_core::config::McpServerConfig;
use serde_json::json;

use super::oauth_tests_fake::{Fake, browser_approves, http_get};
use super::*;

/// One test at a time: `BAREHAND_MCP_AUTOLOGIN` and the stderr notice flag are process-wide.
static SERIAL: Mutex<()> = Mutex::new(());

pub(super) struct TempStore {
    pub(super) path: PathBuf,
}

impl TempStore {
    pub(super) fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let dir = std::env::temp_dir().join(format!(
                "barehand-mcp-oauth-{}-{tag}-{}",
                std::process::id(),
                NEXT.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    return Self {
                        path: dir.join("mcp-oauth.json"),
                    };
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("could not create temporary store: {e}"),
            }
        }
    }

    fn context(&self) -> Context {
        Context::with_clock(self.path.clone(), now_secs)
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn spec(url: &str) -> McpServerConfig {
    McpServerConfig {
        url: Some(url.to_owned()),
        ..McpServerConfig::default()
    }
}

fn no_browser() -> LoginOptions {
    LoginOptions {
        open_browser: false,
        port: 0,
        timeout: Duration::from_secs(20),
        header: None,
        cancel: None,
    }
}

#[test]
fn watcher_reports_add_and_removal_without_token_data() {
    let store = TempStore::new("watch");
    let cancel = CancelToken::new();
    let (send, recv) = std::sync::mpsc::channel();
    let path = store.path.clone();
    let stop = cancel.clone();
    let watch = std::thread::spawn(move || watch_sign_ins_at(&path, &stop, |entries| send.send(entries).is_ok()));
    let next = || recv.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(next().is_empty());
    let saved = Saved {
        url: "https://docs.example".into(),
        access_token: "test".into(),
        ..Default::default()
    };
    let expected = BTreeMap::from([("docs".into(), saved.url.clone())]);
    save(
        &store.path,
        &BTreeMap::from([("docs".into(), saved), ("empty".into(), Saved::default())]),
    )
    .unwrap();
    assert_eq!(next(), expected);
    std::fs::remove_file(&store.path).unwrap();
    assert!(next().is_empty());
    cancel.cancel();
    watch.join().unwrap();
}

#[test]
fn nested_file_guard_does_not_unregister_the_outer_lease() {
    let store = TempStore::new("nested-lease");
    let path = store.context().lock_path();
    let owner = Locked::acquire(&path).unwrap();
    for _ in 0..2 {
        let nested = Locked::acquire(&path).unwrap();
        assert!(nested.lease.is_none());
        drop(nested);
        assert!(HELD.with(|held| held.borrow().contains(&path)));
        assert!(
            barehand_platform::file_lock::FileLock::try_exclusive(&path)
                .unwrap()
                .is_none()
        );
    }
    drop(owner);
    assert!(!HELD.with(|held| held.borrow().contains(&path)));
    assert!(
        barehand_platform::file_lock::FileLock::try_exclusive(&path)
            .unwrap()
            .is_some()
    );
}

#[test]
fn sha256_matches_the_standard_vectors() {
    let hex = |bytes: [u8; 32]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    assert_eq!(
        hex(sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        hex(sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn http_list_keeps_quoted_separators() {
    assert_eq!(
        parse_http_list("Basic realm=\"tools, Bearer hidden\", Bearer realm=\"a,b\", SCOPE = \"read write\""),
        vec![
            "Basic realm=\"tools, Bearer hidden\"",
            "Bearer realm=\"a,b\"",
            "SCOPE = \"read write\"",
        ]
    );
    assert_eq!(parse_http_list("a , b"), vec!["a", "b"]);
    assert_eq!(parse_http_list(""), vec![""]);
}

#[test]
fn only_bearer_challenges_are_used_and_their_parameters_read() {
    let challenge = bearer_challenge([
        "Basic realm=\"tools, Bearer hidden\"",
        "Basic realm=\"users\", bEaReR realm=\"a,b\", SCOPE = \"read write\", Digest realm=\"other\", scope=\"ignored\"",
    ]);
    assert_eq!(challenge, "bEaReR realm=\"a,b\", SCOPE = \"read write\"");
    assert_eq!(challenge_param(&challenge, "scope").as_deref(), Some("read write"));
    assert_eq!(bearer_challenge(["BearerExtra realm=\"tools, Bearer hidden\""]), "");
    assert_eq!(bearer_challenge(["Basic realm=\"x\""]), "");
}

#[test]
fn urls_allow_http_only_for_the_literal_loopback() {
    for host in ["127.0.0.1", "[::1]"] {
        let url = format!("http://{host}:8080/token");
        validate_url(&url).unwrap();
    }
    for url in [
        "http://localhost",
        "http://127.0.0.2",
        "https://user@example.test",
        "https://example.test#",
        "http://[::1",
        "http://127.0.0.1:65536",
        "https:///missing-host",
        "javascript:void(0)",
        "http://example.test/token",
    ] {
        assert!(validate_url(url).is_err(), "{url}");
    }
}

#[test]
fn form_values_round_trip_with_spaces_and_reserved_bytes() {
    let pairs = [
        ("scope", "read write"),
        ("resource", "https://x.test/a?b=c"),
        ("state", "a+b/c"),
    ];
    let encoded = pairs
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let decoded = parse_form(&encoded);
    assert_eq!(decoded["scope"], "read write");
    assert_eq!(decoded["resource"], "https://x.test/a?b=c");
    assert_eq!(decoded["state"], "a+b/c");
}

// ---- a full sign-in against the fake server --------------------------------------------------- //

#[test]
fn a_full_sign_in_registers_a_client_does_pkce_and_saves_the_tokens() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Fake::start();
    let store = TempStore::new("full");
    let context = store.context();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let login_context = context.clone();
    let login_url = fake.url.clone();
    let handle = std::thread::spawn(move || {
        login_in(&login_context, "docs", &spec(&login_url), no_browser(), &mut |text| {
            let _ = tx.send(text.to_owned());
        })
    });
    let text = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the link is reported before the wait");
    assert!(text.starts_with("Sign in to docs in your browser."));
    let reply = browser_approves(&text);
    let result = handle.join().unwrap().unwrap();
    assert!(reply.contains("sign-in finished"), "{reply}");
    assert!(result.refreshable && result.expires_at.is_some());
    assert_eq!(result.scope, "mcp");
    assert_eq!(result.url, fake.url);

    let requests = fake.requests();
    let registration = requests
        .iter()
        .find(|record| record.target == "/reg")
        .expect("registration happened")
        .json();
    assert_eq!(registration["token_endpoint_auth_method"], "none");
    assert_eq!(registration["client_name"], "barehand");
    assert_eq!(
        registration["grant_types"],
        json!(["authorization_code", "refresh_token"])
    );
    assert_eq!(registration["response_types"], json!(["code"]));
    assert_eq!(registration["redirect_uris"].as_array().unwrap().len(), 1);
    assert_eq!(registration["scope"], "mcp");

    let token = requests
        .iter()
        .find(|record| record.target == "/token")
        .expect("token exchange happened");
    let form = token.form();
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["code"], "code-1");
    assert_eq!(form["resource"], fake.url);
    assert_eq!(form["client_id"], "client-1");
    let verifier = form["code_verifier"].as_str();
    assert!((43..=128).contains(&verifier.len()), "PKCE verifier length");
    assert!(
        verifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    );

    let authorize = requests
        .iter()
        .find(|record| record.target.starts_with("/authorize"))
        .expect("the browser visited the authorization endpoint");
    let query = parse_form(authorize.target.split_once('?').map(|(_, query)| query).unwrap_or(""));
    let expected_challenge = barehand_core::base64::encode_urlsafe(&sha256(verifier.as_bytes()));
    assert_eq!(
        query["code_challenge"], expected_challenge,
        "S256 of the verifier actually sent"
    );
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["resource"], fake.url);
    assert!(query["state"].len() >= 16);
    assert!(query["redirect_uri"].starts_with("http://127.0.0.1:"));
    assert!(query["redirect_uri"].ends_with("/callback"));

    let data = load(&store.path);
    let saved = &data["docs"];
    assert_eq!(saved.url, fake.url);
    assert_eq!(saved.access_token, "tok-1");
    assert_eq!(saved.refresh_token.as_deref(), Some("rt-1"));
    assert_eq!(saved.client_id, "client-1");
    assert_eq!(saved.token_endpoint, format!("{}/token", fake.base));
    assert!(entry_in(&data, "docs", &fake.url).is_some());
    assert!(entry_in(&data, "docs", &format!("{}/other", fake.url)).is_none());
    assert!(!forget_in(&context, "docs", Some("https://another.example")).unwrap());
    assert!(forget_in(&context, "docs", Some(&fake.url)).unwrap());
    assert!(!forget_in(&context, "docs", None).unwrap());
}

// ---- the callback's state and error handling ------------------------------------------------ //

fn run_login(store: &TempStore, fake: &Fake, header: Option<String>) -> Result<LoginOutcome, OAuthError> {
    let context = store.context();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let login_context = context;
    let login_url = fake.url.clone();
    let options = LoginOptions {
        open_browser: false,
        port: 0,
        timeout: Duration::from_secs(20),
        header,
        cancel: None,
    };
    let handle = std::thread::spawn(move || {
        login_in(&login_context, "docs", &spec(&login_url), options, &mut |text| {
            let _ = tx.send(text.to_owned());
        })
    });
    let text = rx.recv_timeout(Duration::from_secs(10)).expect("the link is reported");
    let link = text.split_once('\n').map(|(_, link)| link).unwrap_or(&text);
    // Take the loopback address from the authorization URL, the way a browser would.
    let rest = link.split_once("://").map(|(_, rest)| rest).unwrap_or(link);
    let authority = rest.split('/').next().unwrap_or(rest);
    let path = &rest[authority.len()..];
    let redirect = parse_form(path.split_once('?').map(|(_, query)| query).unwrap_or(""))
        .remove("redirect_uri")
        .expect("the authorization URL names its redirect");
    let authorize = http_get(link).expect("the authorization endpoint answers");
    let back = authorize
        .lines()
        .find_map(|line| line.strip_prefix("Location: ").map(str::to_owned))
        .expect("the authorization endpoint redirects");
    let state = parse_form(back.split_once('?').map(|(_, query)| query).unwrap_or(""))
        .remove("state")
        .expect("the redirect carries the state");
    let callback = format!("{redirect}?code=code-1&state={}&scope=plus+space", form_encode(&state));
    let reply = http_get(&callback).expect("the loopback listener answers");
    assert!(reply.contains("sign-in finished"), "{reply}");
    match handle.join().unwrap() {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            panic!("login failed: {error}");
        }
    }
}

#[test]
fn a_callback_with_the_wrong_state_is_refused_and_nothing_is_saved() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Fake::start();
    let store = TempStore::new("state-wrong");
    let context = store.context();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let login_context = context;
    let login_url = fake.url.clone();
    let handle = std::thread::spawn(move || {
        login_in(&login_context, "docs", &spec(&login_url), no_browser(), &mut |text| {
            let _ = tx.send(text.to_owned());
        })
    });
    let text = rx.recv_timeout(Duration::from_secs(10)).expect("the link is reported");
    let link = text.split_once('\n').map(|(_, link)| link).unwrap_or(&text);
    let rest = link.split_once("://").map(|(_, rest)| rest).unwrap_or(link);
    let authority = rest.split('/').next().unwrap_or(rest);
    let path = &rest[authority.len()..];
    let query = parse_form(path.split_once('?').map(|(_, query)| query).unwrap_or(""));
    let redirect = query
        .get("redirect_uri")
        .expect("the authorization URL names its redirect");
    // The first callback carries the wrong state: CSRF protection must refuse it.
    let wrong = format!("{redirect}?code=code-1&state=forged");
    let reply = http_get(&wrong).expect("the loopback listener answers");
    assert!(reply.contains("sign-in finished"), "{reply}");
    let result = handle.join().unwrap();
    let error = result.unwrap_err();
    assert!(error.0.contains("wrong state"), "{error}");
    assert!(load(&store.path).is_empty(), "a forged callback saved nothing");
}

#[test]
fn a_refused_sign_in_is_reported_with_the_servers_reason() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Fake::start();
    let store = TempStore::new("refused");
    let context = store.context();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let login_context = context;
    let login_url = fake.url.clone();
    let handle = std::thread::spawn(move || {
        login_in(&login_context, "docs", &spec(&login_url), no_browser(), &mut |text| {
            let _ = tx.send(text.to_owned());
        })
    });
    let text = rx.recv_timeout(Duration::from_secs(10)).expect("the link is reported");
    let link = text.split_once('\n').map(|(_, link)| link).unwrap_or(&text);
    let rest = link.split_once("://").map(|(_, rest)| rest).unwrap_or(link);
    let authority = rest.split('/').next().unwrap_or(rest);
    let path = &rest[authority.len()..];
    let query = parse_form(path.split_once('?').map(|(_, query)| query).unwrap_or(""));
    let redirect = query.get("redirect_uri").unwrap();
    let state = query.get("state").unwrap();
    // The person declined on the provider's page, which redirects with error=access_denied.
    let back = format!(
        "{redirect}?error=access_denied&error_description={}&state={}",
        form_encode("the user said no"),
        form_encode(state)
    );
    let reply = http_get(&back).expect("the loopback listener answers");
    assert!(reply.contains("sign-in finished"), "{reply}");
    let error = handle.join().unwrap().unwrap_err();
    assert!(error.0.contains("the server refused the sign-in"), "{error}");
    assert!(error.0.contains("access_denied"), "{error}");
    assert!(load(&store.path).is_empty());
}

// ---- renewal --------------------------------------------------------------------------------- //

#[test]
fn an_expired_token_is_renewed_and_the_refresh_token_is_rotated_or_kept() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Fake::start();
    let store = TempStore::new("refresh");
    let context = store.context();
    run_login(&store, &fake, None).unwrap();
    let before = load(&store.path);
    let stale = before["docs"].access_token.clone();
    assert_eq!(stale, "tok-1");

    // Mark the token as about to expire (inside the 60-second renewal window).
    let mut data = load(&store.path);
    data.get_mut("docs").unwrap().expires_at = Some(context.now() + 30.0);
    save(&store.path, &data).unwrap();
    fake.change(|behavior| behavior.rotate_refresh = true);

    let token = access_token_in(&context, "docs", &fake.url, &spec(&fake.url))
        .unwrap()
        .expect("a renewed token");
    assert_eq!(token, "tok-r1");
    assert_eq!(fake.refreshes(), 1);
    let after = load(&store.path);
    assert_eq!(after["docs"].access_token, "tok-r1");
    assert_eq!(after["docs"].refresh_token.as_deref(), Some("rt-1"));
    // Rotating the refresh token is stored too.
    let mut data = load(&store.path);
    data.get_mut("docs").unwrap().expires_at = Some(context.now() + 1.0);
    save(&store.path, &data).unwrap();
    let next = access_token_in(&context, "docs", &fake.url, &spec(&fake.url))
        .unwrap()
        .expect("another renewed token");
    assert_eq!(next, "tok-r2");
    assert_eq!(load(&store.path)["docs"].refresh_token.as_deref(), Some("rt-2"));
    assert_eq!(fake.refreshes(), 2);

    // A refresh answer without refresh_token keeps the old one.
    fake.change(|behavior| {
        behavior.rotate_refresh = false;
        behavior.refresh_omits_refresh = true;
    });
    let mut data = load(&store.path);
    data.get_mut("docs").unwrap().expires_at = Some(context.now() + 1.0);
    save(&store.path, &data).unwrap();
    let kept = access_token_in(&context, "docs", &fake.url, &spec(&fake.url))
        .unwrap()
        .expect("a third renewed token");
    assert_eq!(kept, "tok-r3");
    assert_eq!(load(&store.path)["docs"].refresh_token.as_deref(), Some("rt-2"));
}

#[test]
fn a_failed_proactive_refresh_keeps_the_current_login_until_expiry() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Fake::start();
    let store = TempStore::new("proactive");
    let now = Arc::new(std::sync::atomic::AtomicU64::new(1_000));
    let clock = {
        let now = Arc::clone(&now);
        move || now.load(AtomicOrdering::SeqCst) as f64
    };
    let context = Context::with_clock(store.path.clone(), clock);
    run_login(&store, &fake, None).unwrap();
    fake.change(|behavior| behavior.refresh_ok = false);
    assert_eq!(fake.refreshes(), 0);

    // 30 seconds left: inside the renewal window, but still valid.
    let mut data = load(&store.path);
    data.get_mut("docs").unwrap().expires_at = Some(1_030.0);
    save(&store.path, &data).unwrap();
    let still = access_token_in(&context, "docs", &fake.url, &spec(&fake.url))
        .unwrap()
        .expect("the still-valid token is kept when renewal fails");
    assert_eq!(still, "tok-1");
    assert_eq!(fake.refreshes(), 1);

    // With no refresh token, the same fallback applies without any request at all.
    let mut data = load(&store.path);
    data.get_mut("docs").unwrap().refresh_token = None;
    save(&store.path, &data).unwrap();
    let still = access_token_in(&context, "docs", &fake.url, &spec(&fake.url))
        .unwrap()
        .expect("a token with no refresh stays usable until it expires");
    assert_eq!(still, "tok-1");
    assert_eq!(fake.refreshes(), 1);

    // Once it has expired, there is nothing to return.
    now.store(1_030, AtomicOrdering::SeqCst);
    assert_eq!(
        access_token_in(&context, "docs", &fake.url, &spec(&fake.url)).unwrap(),
        None
    );
}

#[test]
fn a_token_another_call_just_saved_is_used_instead_of_a_second_refresh() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Fake::start();
    let store = TempStore::new("newer");
    let context = store.context();
    run_login(&store, &fake, None).unwrap();
    // Another call's token is already newer than the stale one this caller sent.
    let token = renew_in(
        &context,
        "docs",
        &spec(&fake.url),
        Some("an-older-token"),
        None,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(token.as_deref(), Some("tok-1"));
    assert_eq!(fake.refreshes(), 0, "no refresh: the saved token was already newer");

    // An expired token is never "newer", whatever it is.
    let mut data = load(&store.path);
    data.get_mut("docs").unwrap().expires_at = Some(1.0);
    data.get_mut("docs").unwrap().refresh_token = Some("refused".into());
    save(&store.path, &data).unwrap();
    fake.change(|behavior| behavior.refresh_ok = false);
    let none = renew_in(&context, "docs", &spec(&fake.url), None, None, &mut |_| {}).unwrap();
    assert_eq!(none, None);
}

#[test]
fn renew_with_auto_signin_logs_in_again_when_the_refresh_is_refused() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Fake::start();
    let store = TempStore::new("renew-login");
    let context = store.context();
    run_login(&store, &fake, None).unwrap();
    // Both the token and the refresh token are refused.
    fake.revoke_all();
    fake.change(|behavior| behavior.refresh_ok = false);
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let renew_context = context;
    let renew_url = fake.url.clone();
    let handle = std::thread::spawn(move || {
        renew_in(
            &renew_context,
            "docs",
            &spec(&renew_url),
            Some("tok-1"),
            Some(LoginOptions {
                header: Some(fake.challenge()),
                ..no_browser()
            }),
            &mut |text| {
                let _ = tx.send(text.to_owned());
            },
        )
    });
    // A second request to sign in must not open a browser until the first finishes; this test's
    // "browser" answers the link itself.
    let text = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(text) => text,
        Err(_) => {
            panic!(
                "the sign-in link was not reported; login errored: {:?}",
                handle.join().unwrap()
            );
        }
    };
    let reply = browser_approves(&text);
    assert!(reply.contains("sign-in finished"), "{reply}");
    let token = handle.join().unwrap().unwrap();
    assert_eq!(token.as_deref(), Some("tok-2"), "the new sign-in's token");
    assert_eq!(load(&store.path)["docs"].access_token, "tok-2");
}

#[test]
fn two_threads_need_only_one_sign_in_when_both_find_no_login() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Fake::start();
    let store = TempStore::new("once");
    let context = store.context();
    let links = Arc::new(Mutex::new(Vec::<String>::new()));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<String>();
    let spawn = |links: Arc<Mutex<Vec<String>>>| {
        let context = context.clone();
        let url = fake.url.clone();
        let done = done_tx.clone();
        std::thread::spawn(move || {
            let _ = renew_in(
                &context,
                "docs",
                &spec(&url),
                None,
                Some(LoginOptions {
                    header: Some("Bearer".into()),
                    ..no_browser()
                }),
                &mut |text| {
                    links.lock().unwrap().push(text.to_owned());
                },
            );
            let _ = done.send("done".to_owned());
        })
    };
    let first = spawn(Arc::clone(&links));
    let wait = || {
        for _ in 0..200 {
            if !links.lock().unwrap().is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    assert!(wait(), "the first sign-in started");
    // Start the second call only after the first has printed its link, so it contends for the
    // lock while the first waits for the browser.
    let second = spawn(Arc::clone(&links));
    std::thread::sleep(Duration::from_millis(50));
    let text = links.lock().unwrap()[0].clone();
    let reply = browser_approves(&text);
    assert!(reply.contains("sign-in finished"), "{reply}");
    let mut finished = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while finished < 2 && std::time::Instant::now() < deadline {
        if done_rx.recv_timeout(Duration::from_millis(200)).is_ok() {
            finished += 1;
        }
    }
    let _ = (first.join(), second.join());
    assert_eq!(finished, 2, "both calls returned");
    assert_eq!(links.lock().unwrap().len(), 1, "only one sign-in link was shown");
    let tokens = fake.requests();
    let exchanges = tokens
        .iter()
        .filter(|record| {
            record.target == "/token"
                && record.form().get("grant_type").map(String::as_str) == Some("authorization_code")
        })
        .count();
    assert_eq!(exchanges, 1, "one token exchange for two calls");
    assert_eq!(load(&store.path)["docs"].access_token, "tok-1");
}
