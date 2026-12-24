//! Test-only doubles shared by the app's unit tests.

use std::collections::VecDeque;
use std::sync::Mutex;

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
        let seen = self.requests();
        assert_eq!(seen.len(), 1, "{seen:?}");
        seen[0].clone()
    }
}

impl Transport for ScriptedTransport {
    fn send(
        &self,
        request: &HttpRequest,
        _cancel: &CancelToken,
        sink: &mut dyn ResponseSink,
    ) -> Result<(), HttpError> {
        let headers: Vec<String> = request
            .headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect();
        let body = request
            .body
            .as_ref()
            .map(|body| String::from_utf8_lossy(body).to_string())
            .unwrap_or_default();
        let mut line = format!("{} {}", request.method, request.url);
        for header in headers {
            line.push('\n');
            line.push_str(&header);
        }
        line.push('\n');
        line.push_str(&body);
        self.seen.lock().unwrap().push(line);
        let (status, body) = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or((500, "no scripted reply".to_owned()));
        sink.on_head(status, &[])?;
        sink.on_data(body.as_bytes())?;
        sink.on_end()
    }
}

/// A fresh, empty session folder that removes itself when dropped.
pub(crate) struct TempSession {
    pub(crate) files: SessionFiles,
    root: std::path::PathBuf,
}

impl TempSession {
    pub(crate) fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "barehand-test-{}-{}",
            std::process::id(),
            barehand_core::time::now_unix().to_bits()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("images")).unwrap();
        std::fs::create_dir_all(root.join("log").join("outputs")).unwrap();
        Self {
            files: SessionFiles::new(root.clone()),
            root,
        }
    }
}

impl Drop for TempSession {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
