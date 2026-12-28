//! Test-only doubles shared by the app's unit tests.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use barehand_core::CancelToken;
use barehand_core::session::SessionFiles;
use barehand_http::{HttpError, HttpRequest, ResponseSink, Transport};

/// A [`Transport`] that answers each request from a scripted list and records what was sent.
///
/// Tests use this instead of a network or a per-module copy of the same fake. The recorded line
/// is `METHOD URL`, the request headers and the body, separated by newlines.
#[derive(Default)]
pub(crate) struct ScriptedTransport {
    replies: Mutex<VecDeque<(u16, String)>>,
    seen: Mutex<Vec<String>>,
}

impl ScriptedTransport {
    pub(crate) fn new(replies: Vec<(u16, &str)>) -> Self {
        Self {
            replies: Mutex::new(
                replies
                    .into_iter()
                    .map(|(status, body)| (status, body.to_owned()))
                    .collect(),
            ),
            seen: Mutex::new(Vec::new()),
        }
    }

    /// The requests sent so far, oldest first.
    pub(crate) fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// The only request sent; fails when none or several were.
    pub(crate) fn only_request(&self) -> String {
        let seen = self.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        seen[0].clone()
    }
}

impl Transport for ScriptedTransport {
    fn send(&self, request: &HttpRequest, _cancel: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
        use std::fmt::Write;
        let mut line = format!("{} {}", request.method, request.url);
        for (name, value) in &request.headers {
            write!(line, "\n{name}: {value}").unwrap();
        }
        line.push('\n');
        if let Some(body) = &request.body {
            line.push_str(&String::from_utf8_lossy(body));
        }
        self.seen.lock().unwrap().push(line);
        let (status, body) = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| (500, "no scripted reply".to_owned()));
        sink.on_head(status, &[])?;
        sink.on_data(body.as_bytes())?;
        sink.on_end()
    }
}

/// Reserve a fresh fixture without deleting a previous test process's files.
pub(crate) fn temp_dir(tag: &str) -> std::path::PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let parent = std::env::temp_dir();
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("barehand-{tag}-{}-{id}", std::process::id()));
        match std::fs::create_dir(&path) {
            Ok(()) => return path,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("could not create test directory: {error}"),
        }
    }
}

/// A fresh, empty session folder that removes itself when dropped.
pub(crate) struct TempSession {
    pub(crate) files: SessionFiles,
}

impl TempSession {
    pub(crate) fn new() -> Self {
        let files = SessionFiles::new(temp_dir("session"));
        std::fs::create_dir(files.images()).unwrap();
        std::fs::create_dir_all(files.outputs()).unwrap();
        Self { files }
    }
}

impl Drop for TempSession {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.files.dir);
    }
}
