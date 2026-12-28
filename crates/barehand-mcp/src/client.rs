//! The JSON-RPC client shared by the stdio and HTTP transports.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use barehand_core::config::McpServerConfig;
use serde_json::{Value, json};

use crate::{McpError, http::Http, stdio::Stdio};

/// The protocol version sent in `initialize`.
pub const PROTOCOL: &str = "2025-06-18";

/// One message pipe to a server.
pub trait Transport {
    /// Send one JSON-RPC message.
    fn send(&mut self, message: &Value) -> Result<(), McpError>;
    /// Receive the next JSON-RPC message, waiting at most `timeout`.
    fn receive(&mut self, timeout: Duration) -> Result<Value, McpError>;
    /// Bound the next send by the remaining request budget, including replies to server pings.
    fn set_send_timeout(&mut self, _timeout: Duration) {}
    /// Record the protocol version negotiated by `initialize`.
    fn set_protocol_version(&mut self, _version: &str) {}
    /// Close the pipe.
    fn close(&mut self) {}
}

/// One initialized MCP connection.
pub struct Client {
    transport: Box<dyn Transport>,
    timeout: Duration,
    next_id: u64,
}

impl Client {
    /// Open and initialize one server, without a name for its sign-in record. An HTTP server that
    /// asks for OAuth is then refused with the command that signs in; use [`Client::open_named`]
    /// to let the call sign in by itself.
    pub fn open(spec: &McpServerConfig, timeout: Duration) -> Result<Self, McpError> {
        Self::open_named("", spec, timeout)
    }

    /// Open and initialize the server called `name`, whose OAuth sign-in is kept and renewed
    /// under that name.
    pub fn open_named(name: &str, spec: &McpServerConfig, timeout: Duration) -> Result<Self, McpError> {
        let transport: Box<dyn Transport> = if spec.url.as_deref().is_some_and(|url| !url.trim().is_empty()) {
            Box::new(Http::new(name, spec, timeout))
        } else if spec
            .command
            .as_deref()
            .is_some_and(|command| !command.trim().is_empty())
        {
            Box::new(Stdio::spawn(spec, timeout)?)
        } else {
            return Err(McpError::new("The server has neither a command nor a URL."));
        };
        let mut client = Self {
            transport,
            timeout,
            next_id: 0,
        };
        client.initialize()?;
        Ok(client)
    }

    #[cfg(test)]
    pub(crate) fn with_transport(transport: Box<dyn Transport>, timeout: Duration) -> Self {
        Self {
            transport,
            timeout,
            next_id: 0,
        }
    }

    fn initialize(&mut self) -> Result<(), McpError> {
        let result = self.request(
            "initialize",
            Some(json!({
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": {"name": "barehand", "version": env!("CARGO_PKG_VERSION")}
            })),
        )?;
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL);
        self.transport.set_protocol_version(version);
        self.transport.set_send_timeout(self.timeout);
        self.transport.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))?;
        Ok(())
    }

    /// Send a request and return its result.
    pub fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value, McpError> {
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| McpError::new("MCP request ids exhausted"))?;
        let id = self.next_id;
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        let started = Instant::now();
        let remaining = self.remaining_time(started)?;
        self.transport.set_send_timeout(remaining);
        self.transport.send(&message)?;
        drop(message);
        loop {
            let remaining = self.remaining_time(started)?;
            let message = self.transport.receive(remaining)?;
            // A queued reply can win recv_timeout even when the deadline
            // passed while this thread was suspended. Check before using it.
            self.remaining_time(started)?;
            if let Some(server_method) = message.get("method").and_then(Value::as_str) {
                if let Some(server_id) = message.get("id") {
                    let reply = if server_method == "ping" {
                        json!({"jsonrpc": "2.0", "id": server_id, "result": {}})
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": server_id,
                            "error": {"code": -32601, "message": "not supported by this client"}
                        })
                    };
                    let remaining = self.remaining_time(started)?;
                    self.transport.set_send_timeout(remaining);
                    self.transport.send(&reply)?;
                }
                continue;
            }
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if message.get("result").is_some() == message.get("error").is_some() {
                return Err(McpError::new("the server's reply must contain either result or error"));
            }
            if let Some(error) = message.get("error") {
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| error.to_string());
                return Err(McpError::new(text));
            }
            let mut message = message;
            return Ok(message.get_mut("result").map(Value::take).expect("validated result"));
        }
    }

    fn remaining_time(&mut self, started: Instant) -> Result<Duration, McpError> {
        let remaining = self.timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            // Expiry between notifications or while answering a ping does not
            // enter receive's timeout path. Don't leave its transaction running.
            self.transport.close();
            return Err(McpError::new(format!(
                "no answer from the server in {} seconds",
                self.timeout.as_secs_f64()
            )));
        }
        Ok(remaining)
    }

    /// Every tool the server offers, following `nextCursor`.
    pub fn tools(&mut self) -> Result<Vec<Value>, McpError> {
        let mut found: Vec<Value> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut cursors: HashSet<String> = HashSet::new();
        for _ in 0..50 {
            let params = cursor.as_ref().map(|cursor| json!({"cursor": cursor}));
            let mut page = self.request("tools/list", params)?;
            let Some(Value::Array(tools)) = page.get_mut("tools").map(Value::take) else {
                return Err(McpError::new("the server's tools/list page has no tools array"));
            };
            for tool in tools {
                if tool.get("name").and_then(Value::as_str).is_none_or(str::is_empty) {
                    return Err(McpError::new("the server's tools/list page contains an unnamed tool"));
                }
                if found.len() >= 10_000 {
                    return Err(McpError::new("the server's tool list exceeds 10000 tools"));
                }
                found.push(tool);
            }
            let next = match page.get_mut("nextCursor").map(Value::take) {
                Some(Value::String(next)) => next,
                None | Some(Value::Null) => return Ok(found),
                _ => return Err(McpError::new("the server returned an invalid tools/list cursor")),
            };
            if !cursors.insert(next.clone()) {
                return Err(McpError::new("the server returned a repeated tools/list cursor"));
            }
            cursor = Some(next);
        }
        Err(McpError::new(
            "the server's tool list exceeded 50 pages; the list is incomplete",
        ))
    }

    /// Call one tool.
    pub fn call(&mut self, tool: &str, arguments: Value) -> Result<Value, McpError> {
        let mut params = json!({"name": tool});
        params["arguments"] = arguments;
        self.request("tools/call", Some(params))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct Mock {
        sent: Vec<Value>,
        replies: VecDeque<Value>,
    }

    impl Mock {
        fn new() -> Self {
            Self {
                sent: Vec::new(),
                replies: VecDeque::new(),
            }
        }
    }

    impl Transport for Mock {
        fn send(&mut self, message: &Value) -> Result<(), McpError> {
            self.sent.push(message.clone());
            let Some(method) = message.get("method").and_then(Value::as_str) else {
                return Ok(());
            };
            let Some(id) = message.get("id").cloned() else {
                return Ok(());
            };
            let result = match method {
                "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
                "tools/list" => {
                    if message.pointer("/params/cursor").is_some() {
                        json!({"tools": [{"name": "second", "description": "two"}]})
                    } else {
                        json!({
                            "tools": [{"name": "echo", "description": "one"}],
                            "nextCursor": "page-2"
                        })
                    }
                }
                "tools/call" => json!({"content": [{"type": "text", "text": "called"}]}),
                _ => json!({}),
            };
            self.replies
                .push_back(json!({"jsonrpc": "2.0", "id": id, "result": result}));
            Ok(())
        }

        fn receive(&mut self, _timeout: Duration) -> Result<Value, McpError> {
            self.replies.pop_front().ok_or_else(|| McpError::new("no reply"))
        }
    }

    #[test]
    fn malformed_second_pages_do_not_publish_incomplete_catalogues() {
        for page in [
            json!({}),
            json!({"tools":{}}),
            json!({"tools":[{}]}),
            json!({"tools":[],"nextCursor":42}),
        ] {
            let mut mock = Mock::new();
            mock.replies
                .push_back(json!({"id": 1, "result": {"tools":[{"name":"first"}], "nextCursor":"next"}}));
            mock.replies.push_back(json!({"id": 2, "result": page}));
            let mut client = Client::with_transport(Box::new(mock), Duration::from_secs(2));
            assert!(client.tools().unwrap_err().0.contains("tools/list"));
        }
    }

    #[test]
    fn expiring_between_messages_closes_the_live_transport() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct Open(Arc<AtomicBool>);
        impl Transport for Open {
            fn send(&mut self, _: &Value) -> Result<(), McpError> {
                Ok(())
            }
            fn receive(&mut self, _: Duration) -> Result<Value, McpError> {
                unreachable!()
            }
            fn close(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let active = Arc::new(AtomicBool::new(true));
        let timeout = Duration::from_secs(1);
        let mut client = Client::with_transport(Box::new(Open(active.clone())), timeout);
        assert!(client.remaining_time(Instant::now() - timeout).is_err());
        assert!(!active.load(Ordering::SeqCst));
    }

    #[test]
    fn a_client_initializes_lists_pages_and_calls() {
        let mut client = Client::with_transport(Box::new(Mock::new()), Duration::from_secs(2));
        client.initialize().unwrap();
        let tools = client.tools().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "echo");
        assert_eq!(tools[1]["name"], "second");
        let result = client.call("echo", json!({"text": "hello"})).unwrap();
        assert_eq!(result["content"][0]["text"], "called");
    }

    #[test]
    fn server_requests_are_answered_while_waiting_for_a_reply() {
        let mut client = Client::with_transport(Box::new(Mock::new()), Duration::from_secs(2));
        client.initialize().unwrap();
        drop(client);
    }
    struct Notifications;
    impl Transport for Notifications {
        fn send(&mut self, _: &Value) -> Result<(), McpError> {
            Ok(())
        }
        fn receive(&mut self, _: Duration) -> Result<Value, McpError> {
            std::thread::sleep(Duration::from_millis(2));
            Ok(json!({"jsonrpc": "2.0", "method": "notifications/progress"}))
        }
    }

    #[test]
    fn notifications_do_not_reset_the_request_deadline() {
        let mut client = Client::with_transport(Box::new(Notifications), Duration::from_millis(20));
        let started = Instant::now();
        let error = client.request("tools/list", None).unwrap_err();
        assert!(error.0.contains("no answer"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    struct EndlessTools;
    impl Transport for EndlessTools {
        fn send(&mut self, _: &Value) -> Result<(), McpError> {
            Ok(())
        }
        fn receive(&mut self, _: Duration) -> Result<Value, McpError> {
            Ok(json!({"id": 1, "result": {"tools": vec![json!({"name": "echo"}); 10_001]}}))
        }
    }

    #[test]
    fn huge_tool_catalogues_fail_instead_of_growing_across_pages() {
        let mut client = Client::with_transport(Box::new(EndlessTools), Duration::from_secs(2));
        assert!(client.tools().unwrap_err().0.contains("10000 tools"));
    }

    #[test]
    fn ping_replies_use_only_the_remaining_send_budget_and_next_request_resets_it() {
        use std::sync::{Arc, Mutex};
        struct Pings {
            timeouts: Arc<Mutex<Vec<Duration>>>,
            id: u64,
            received: u32,
        }
        impl Transport for Pings {
            fn set_send_timeout(&mut self, timeout: Duration) {
                self.timeouts.lock().unwrap().push(timeout);
            }
            fn send(&mut self, message: &Value) -> Result<(), McpError> {
                if message.get("method").is_some() {
                    self.id = message["id"].as_u64().unwrap();
                    self.received = 0;
                } else {
                    assert_eq!(message["id"], "ping");
                    assert_eq!(message["result"], json!({}));
                }
                Ok(())
            }
            fn receive(&mut self, _: Duration) -> Result<Value, McpError> {
                self.received += 1;
                if self.received == 1 {
                    std::thread::sleep(Duration::from_millis(30));
                    Ok(json!({"id":"ping", "method":"ping"}))
                } else {
                    Ok(json!({"id":self.id, "result":{"ok":true}}))
                }
            }
        }
        let timeouts = Arc::new(Mutex::new(Vec::new()));
        let mut client = Client::with_transport(
            Box::new(Pings {
                timeouts: timeouts.clone(),
                id: 0,
                received: 0,
            }),
            Duration::from_secs(2),
        );
        for _ in 0..2 {
            assert_eq!(client.request("tools/list", None).unwrap()["ok"], true);
        }
        let timeouts = timeouts.lock().unwrap();
        assert_eq!(timeouts.len(), 4);
        assert!(timeouts[0] - timeouts[1] >= Duration::from_millis(20));
        assert!(timeouts[2] > timeouts[1]);
        assert!(timeouts[2] - timeouts[3] >= Duration::from_millis(20));
    }

    #[test]
    fn malformed_matching_replies_are_not_empty_successes() {
        struct Reply(Value);
        impl Transport for Reply {
            fn send(&mut self, _: &Value) -> Result<(), McpError> {
                Ok(())
            }
            fn receive(&mut self, _: Duration) -> Result<Value, McpError> {
                Ok(self.0.take())
            }
        }
        for reply in [json!({"id":1}), json!({"id":1,"result":{},"error":{}})] {
            let mut client = Client::with_transport(Box::new(Reply(reply)), Duration::from_secs(1));
            assert!(
                client
                    .request("tools/list", None)
                    .unwrap_err()
                    .0
                    .contains("either result or error")
            );
        }
    }
}
