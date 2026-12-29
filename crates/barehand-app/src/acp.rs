//! The `barehand --acp` agent: the Agent Client Protocol over stdin and stdout.
//!
//! ACP is JSON-RPC 2.0 with one message per line. This module owns no GUI and no approval UI: a
//! client (an editor) sends `initialize`, `session/new` and `session/prompt`, and the agent streams
//! `session/update` notifications, asks for tool permission with `session/request_permission` and
//! answers the prompt with a stop reason. Stdout carries protocol messages only; diagnostics go to
//! stderr.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use barehand_agent::{AgentEvent, Start, TurnConfig, TurnStatus, UserImage, prompt_cache_key, run_turn, shell_tool};
use barehand_core::CancelToken;
use barehand_core::config::{Config, McpServerConfig};
use barehand_core::models::{ApiStyle, ModelRef, efforts_for_model, fit_effort_choice};
use barehand_core::paths::Paths;
use barehand_core::session::{MediaFolder, SessionMeta, SessionStore, TitleSource, title_from_message};
use barehand_core::transcript;
use barehand_http::{RetryPolicy, Transport, WinHttpTransport};
use barehand_mcp::{Client, result_text};
use barehand_platform::console::Console;
use barehand_provider::ToolSpec;
use serde_json::{Value, json};

use crate::connections::{
    ModelChoice, ResolvedConnection, capture_connection, connection_default_effort, default_model, resolve_connections,
    resolve_model, turn_wire,
};
use crate::shells;

/// The ACP protocol version this agent speaks.
pub(crate) const PROTOCOL_VERSION: i64 = 1;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// JSON-RPC code for a session id the client does not have.
const RESOURCE_NOT_FOUND: i64 = -32002;
const INTERNAL_ERROR: i64 = -32603;

/// How long one permission request may wait before the turn treats it as refused.
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(3600);

/// Sessions returned by one `session/list` page.
const SESSION_PAGE_SIZE: usize = 50;

const NEW_SESSION_TITLE: &str = "ACP session";

type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

/// Outbound writer, response inbox and request-id counter for calls the agent makes to the client.
#[derive(Clone)]
struct ClientLink {
    writer: Writer,
    responses: Arc<Mutex<Receiver<Value>>>,
    next_id: Arc<AtomicU64>,
}

/// A tool served by a session's MCP servers, or by the client's own filesystem and terminals.
type McpHandler = Arc<dyn Fn(&str, &Value) -> String + Send + Sync>;

/// One live ACP session: its working folder and transcript.
#[derive(Debug)]
struct Session {
    id: String,
    cwd: PathBuf,
    transcript: PathBuf,
    /// The model chosen through `session/set_config_option`, restored from `session.json`, when it
    /// differs from the process default.
    choice: Option<ModelChoice>,
    /// The effort chosen for this session through `session/set_config_option` or restored from
    /// `session.json`, if any.
    effort: Option<String>,
    /// Tools contributed by the servers this session asked for.
    mcp: Arc<SessionMcp>,
}

/// The MCP servers a session asked for and the tools they offer. Like the settings page, each
/// call opens its own connection, so nothing needs to be kept alive between turns.
#[derive(Default)]
struct SessionMcp {
    /// The tool specs appended to the shell tool for every turn of this session.
    tools: Vec<ToolSpec>,
    /// Exposed tool name → (index into `servers`, the server's own tool name).
    lookup: BTreeMap<String, (usize, String)>,
    /// The server name and configuration to reopen for a call.
    servers: Vec<(String, McpServerConfig)>,
}

impl std::fmt::Debug for SessionMcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionMcp").field("tools", &self.tools.len()).finish()
    }
}

/// What a client advertised in `initialize`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ClientCapabilities {
    read_text_file: bool,
    write_text_file: bool,
    terminal: bool,
}

impl ClientCapabilities {
    /// Whether the client offers any of the tools that call back into it.
    fn any(self) -> bool {
        self.read_text_file || self.write_text_file || self.terminal
    }

    fn parse(params: &Value) -> Self {
        let caps = params.get("clientCapabilities");
        let flag = |name: &str| {
            caps.and_then(|caps| caps.get("fs"))
                .and_then(|fs| fs.get(name))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        Self {
            read_text_file: flag("readTextFile"),
            write_text_file: flag("writeTextFile"),
            terminal: caps
                .and_then(|caps| caps.get("terminal"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

/// The client's answers for one turn's tool calls.
#[derive(Debug, Default)]
struct Permissions {
    allow_all: bool,
    deny_all: bool,
    /// Whether the latest `ToolCall` was refused. Tools run sequentially after their `ToolCall`
    /// event on the turn thread, so hooks and the custom-tool wrapper read this before running.
    current_denied: bool,
}

fn call_denied(permissions: &Mutex<Permissions>) -> bool {
    permissions.lock().map_or(true, |state| state.current_denied)
}

/// Everything the agent loop needs besides the transcript.
struct Runtime {
    config: Config,
    connections: Vec<ResolvedConnection>,
    choice: Option<ModelChoice>,
    effort: Option<String>,
    client_caps: ClientCapabilities,
    engine: Option<barehand_core::script::ShellInstance>,
    transport: Arc<dyn Transport>,
    /// The one session store this process writes to.
    store: SessionStore,
    link: ClientLink,
    sessions: BTreeMap<String, Session>,
    cancels: Arc<Mutex<BTreeMap<String, CancelToken>>>,
}

/// Run the agent until stdin closes. Returns the process exit code.
///
/// Stdout carries ACP JSON-RPC messages only. The one exception is a process that is about to exit
/// non-zero before any protocol traffic happened (a missing model or PowerShell): the user asked
/// for one short diagnostic line on stdout before the exit code, so `-a`, `-d` and `-u` report
/// startup failures the same way. Nothing is written to stdout for a run that reaches the server.
pub fn run(config: &Config, paths: &Paths, model: Option<String>, effort: Option<String>) -> i32 {
    let mut console = Console::attach();
    let mut report = |message: &str| {
        // Only reached on a failure that exits before the JSON-RPC loop; a normal session never
        // touches this, so stdout stays protocol-only.
        console.ensure_output();
        let _ = console.write_stderr(message);
        let _ = console.write_stdout(message);
    };
    run_reporting(config, paths, model, effort, &mut report)
}

/// The body of `run`, with the startup-failure report abstracted so tests can capture the line
/// without a console. `report` receives one short plain-text line (already newline-terminated).
fn run_reporting(
    config: &Config,
    paths: &Paths,
    model: Option<String>,
    effort: Option<String>,
    report: &mut dyn FnMut(&str),
) -> i32 {
    let connections = resolve_connections(config);
    let choice = resolve_choice(config, &connections, model.as_deref());
    if let Some(text) = model.as_deref()
        && choice.is_none()
    {
        report(&format!(
            "barehand: `{text}` is not a usable model; run `barehand -h` for the local model list\n"
        ));
        return crate::delegate::EXIT_CONFIG;
    }
    let engine = shells::default_engine();
    if engine.is_none() {
        report("barehand: PowerShell 7 or Windows PowerShell 5.1 was not found\n");
        return crate::delegate::EXIT_CONFIG;
    }
    let writer: Writer = Arc::new(Mutex::new(Box::new(std::io::stdout())));
    let (request_tx, request_rx) = mpsc::channel::<Incoming>();
    let (response_tx, response_rx) = mpsc::channel::<Value>();
    let cancels = Arc::new(Mutex::new(BTreeMap::<String, CancelToken>::new()));
    let reader_cancels = cancels.clone();
    let reader_writer = writer.clone();
    std::thread::Builder::new()
        .name("barehand-acp-stdin".into())
        .spawn(move || read_stdin(&request_tx, &response_tx, &reader_cancels, &reader_writer))
        .ok();
    let mut runtime = Runtime {
        config: config.clone(),
        connections,
        choice,
        effort,
        client_caps: ClientCapabilities::default(),
        engine,
        transport: Arc::new(WinHttpTransport::default()),
        store: SessionStore::new(paths.clone()),
        link: ClientLink {
            writer,
            responses: Arc::new(Mutex::new(response_rx)),
            next_id: Arc::new(AtomicU64::new(0)),
        },
        sessions: BTreeMap::new(),
        cancels,
    };
    let code = runtime.serve(&request_rx);
    if code != crate::delegate::EXIT_OK {
        report(&format!("barehand: the ACP session ended with code {code}\n"));
    }
    code
}

/// Choose the model a session runs: `-m`, else the configured default, else the first usable one.
fn resolve_choice(config: &Config, connections: &[ResolvedConnection], model: Option<&str>) -> Option<ModelChoice> {
    match model {
        Some(text) => ModelRef::parse(text).and_then(|reference| resolve_model(connections, &reference).ok()),
        None => default_model(connections, config),
    }
}

enum Incoming {
    Request(Value, Option<CancelToken>),
    Eof,
}

/// Bind a prompt to the cancellation generation that was active when stdin received
/// it, not when the serial request loop eventually gets to it. A late cancel must not
/// poison the next prompt; a cancel while waiting in the channel must still be seen.
fn route_input(message: Value, cancels: &Mutex<BTreeMap<String, CancelToken>>) -> Option<Incoming> {
    let method = message.get("method").and_then(Value::as_str)?;
    let session = || message.get("params")?.get("sessionId")?.as_str();
    if matches!(method, "session/cancel" | "session/close")
        && let Some(id) = session()
        && let Ok(mut map) = cancels.lock()
        && let Some(token) = map.get_mut(id)
    {
        std::mem::take(token).cancel();
    }
    message.get("id")?;
    let token = if method == "session/prompt" {
        session().and_then(|id| cancels.lock().ok()?.get(id).cloned())
    } else {
        None
    };
    Some(Incoming::Request(message, token))
}

/// Read stdin: route requests to the agent loop, responses to the awaiting turn, and apply
/// cancellation notifications immediately so a running turn stops.
fn read_stdin(
    requests: &Sender<Incoming>,
    responses: &Sender<Value>,
    cancels: &Arc<Mutex<BTreeMap<String, CancelToken>>>,
    writer: &Writer,
) {
    let stdin = std::io::stdin();
    for line in BufReader::new(stdin.lock()).lines() {
        let Ok(line) = line else { break };
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(text) {
            Ok(message) => message,
            Err(error) => {
                send(
                    writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": {"code": PARSE_ERROR, "message": format!("could not parse the message: {error}")},
                    }),
                );
                continue;
            }
        };
        if message.get("method").and_then(Value::as_str).is_none() {
            // A response to a request this agent made (a permission answer).
            if message.get("id").is_some() && responses.send(message).is_err() {
                break;
            }
            continue;
        }
        if let Some(incoming) = route_input(message, cancels)
            && requests.send(incoming).is_err()
        {
            break;
        }
    }
    let _ = requests.send(Incoming::Eof);
}

fn send(writer: &Writer, message: &Value) {
    if let Ok(mut out) = writer.lock() {
        let text = serde_json::to_string(message).unwrap_or_else(|_| "{}".to_owned());
        let _ = writeln!(out, "{text}");
        let _ = out.flush();
    }
}

impl Runtime {
    fn serve(&mut self, requests: &Receiver<Incoming>) -> i32 {
        loop {
            match requests.recv() {
                Ok(Incoming::Request(message, cancel)) => self.handle_request(message, cancel),
                Ok(Incoming::Eof) | Err(_) => return crate::delegate::EXIT_OK,
            }
        }
    }

    fn handle_request(&mut self, message: Value, cancel: Option<CancelToken>) {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            self.error(id, INVALID_REQUEST, "the message has no method");
            return;
        };
        let params = &message["params"];
        match method {
            "initialize" => {
                self.client_caps = ClientCapabilities::parse(params);
                self.ok(id, initialize_result());
            }
            "authenticate" => self.ok(id, json!({})),
            "session/prompt" => self.handle_prompt(id, params, cancel),
            _ => match self.session_request(method, params) {
                Ok(result) => self.ok(id, result),
                Err((code, message)) => self.error(id, code, &message),
            },
        }
    }

    fn session_request(&mut self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            "session/new" => {
                let session_id = self.new_session(params)?;
                Ok(self.session_state(&session_id))
            }
            "session/set_mode" => self.set_mode(params),
            "session/set_config_option" => self.set_config_option(params),
            "session/list" => {
                let (sessions, next) = list_sessions(&self.store, params)?;
                let mut result = json!({});
                result["sessions"] = Value::Array(sessions);
                if let Some(next) = next {
                    result["nextCursor"] = Value::String(next);
                }
                Ok(result)
            }
            "session/resume" | "session/load" => {
                let (session_id, replayed) = self.load_session(params, method == "session/load")?;
                for payload in replayed {
                    update(&self.link.writer, &session_id, payload);
                }
                Ok(self.session_state(&session_id))
            }
            "session/close" => {
                let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
                    return Err((INVALID_PARAMS, "session/close needs a `sessionId`".into()));
                };
                self.close_session(session_id);
                Ok(json!({}))
            }
            "session/set_title" => {
                let (title, active) = self.rename_session(params)?;
                if let Some(session_id) = active {
                    update(
                        &self.link.writer,
                        &session_id,
                        json!({"sessionUpdate": "session_info_update", "title": title}),
                    );
                }
                Ok(json!({"title": title}))
            }
            "session/delete" => self.delete_session(params).map(|()| json!({})),
            other => Err((METHOD_NOT_FOUND, format!("`{other}` is not supported by this agent"))),
        }
    }

    fn new_session(&mut self, params: &Value) -> Result<String, (i64, String)> {
        let Some(cwd) = params.get("cwd").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "session/new needs a working directory `cwd`".into()));
        };
        if !Path::new(cwd).is_absolute() {
            return Err((INVALID_PARAMS, "`cwd` must be an absolute path".into()));
        }
        if !Path::new(cwd).is_dir() {
            return Err((INVALID_PARAMS, format!("`cwd` does not exist: {cwd}")));
        }
        // The model a new session runs: the request's `model`, else the process default.
        let requested_choice = params
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| resolve_request_choice(&self.connections, text))
            .transpose()?;
        let Some(choice) = requested_choice.as_ref().or(self.choice.as_ref()) else {
            return Err((
                INTERNAL_ERROR,
                "no model is connected; save a connection and a model in Barehand's Settings, or pass `-m`".into(),
            ));
        };
        // The effort a new session starts with: the request's `effort` when the model takes it,
        // then the connection's default effort, then the process default, then the model default.
        let requested_effort = params
            .get("effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|effort| !effort.is_empty());
        let connection = self
            .connections
            .get(choice.connection_index)
            .ok_or_else(|| (INTERNAL_ERROR, "the selected model is no longer available".to_owned()))?;
        let offered = efforts_for_model(connection.style, &choice.model.efforts);
        let effort = if let Some(effort) = requested_effort {
            if !offered.iter().any(|option| option == effort) {
                return Err((
                    INVALID_PARAMS,
                    format!("unknown effort `{effort}`; choose one of the model's levels"),
                ));
            }
            Some(effort.to_owned())
        } else {
            let default = connection_default_effort(connection, &choice.reference.model);
            fit_effort_choice(
                default
                    .as_deref()
                    .or(self.effort.as_deref())
                    .or(self.config.default_effort.as_deref()),
                &offered,
            )
        };
        let meta = self
            .store
            .create_interactive(cwd, |meta| {
                meta.title = NEW_SESSION_TITLE.into();
                meta.title_source = TitleSource::Fallback;
                set_session_model(meta, choice, connection, effort);
                Ok(())
            })
            .map_err(|error| (INTERNAL_ERROR, format!("the session could not be created: {error}")))?;
        let files = self
            .store
            .files(&meta.id)
            .map_err(|error| (INTERNAL_ERROR, format!("the session folder is missing: {error}")))?;
        let session_id = meta.id;
        let mcp = start_mcp(params);
        if !mcp.tools.is_empty() {
            eprintln!("barehand: session {session_id} offers {} MCP tool(s)", mcp.tools.len());
        }
        self.open_session(Session {
            id: session_id.clone(),
            cwd: PathBuf::from(cwd),
            transcript: files.transcript(),
            choice: requested_choice,
            effort: meta.effort,
            mcp,
        });
        Ok(session_id)
    }

    /// The model a session runs: its own config-option choice, else the process default.
    fn session_choice(&self, session_id: &str) -> Option<&ModelChoice> {
        self.sessions
            .get(session_id)
            .and_then(|session| session.choice.as_ref())
            .or(self.choice.as_ref())
    }

    /// The session's `model` and `effort` select options.
    fn config_options_for(&self, session_id: &str) -> Value {
        let models = available_models(&self.connections);
        let choice = self.session_choice(session_id);
        let current_model = choice.map(|choice| choice.reference.to_string()).unwrap_or_default();
        let efforts = choice
            .map(|choice| efforts_for(&self.connections, choice))
            .unwrap_or_default();
        // The editor's current value is the level actually in effect, but only when the model
        // offers it as a choice; an effort a model with no picker carries over shows `default`.
        let current_effort = self
            .effective_effort(session_id, choice)
            .filter(|effort| efforts.iter().any(|option| option == effort));
        config_options(&models, &current_model, &efforts, current_effort.as_deref())
    }

    /// The effort a turn of this session runs with, the same chain the GUI's `current_effort`
    /// uses: the session's own choice, then the connection's default for the model, then the
    /// process `-e` default, then the config default. The chain ends at `None` (the model's own
    /// default) when none of them names a level.
    fn effective_effort(&self, session_id: &str, choice: Option<&ModelChoice>) -> Option<String> {
        if let Some(effort) = self.sessions.get(session_id).and_then(|session| session.effort.clone()) {
            return Some(effort);
        }
        let choice = choice?;
        let connection = self.connections.get(choice.connection_index)?;
        let default = connection_default_effort(connection, &choice.reference.model);
        let requested = default
            .as_deref()
            .or(self.effort.as_deref())
            .or(self.config.default_effort.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())?;
        fit_effort_choice(Some(requested), &efforts_for(&self.connections, choice))
    }

    /// The `session/new`, `session/resume` and `session/load` result: id, modes and config options.
    fn session_state(&self, session_id: &str) -> Value {
        let mut result = json!({"sessionId": session_id, "modes": modes_json()});
        result["configOptions"] = self.config_options_for(session_id);
        result
    }

    /// `session/set_mode`: Barehand has one mode, `agent`.
    fn set_mode(&self, params: &Value) -> Result<Value, (i64, String)> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| (INVALID_PARAMS, "session/set_mode needs a `sessionId`".to_owned()))?;
        if !self.sessions.contains_key(session_id) {
            return Err((INVALID_PARAMS, format!("unknown session `{session_id}`")));
        }
        let mode = params
            .get("modeId")
            .and_then(Value::as_str)
            .ok_or_else(|| (INVALID_PARAMS, "session/set_mode needs a `modeId`".to_owned()))?;
        if mode != "agent" {
            return Err((
                INVALID_PARAMS,
                format!("unknown mode `{mode}`; the only mode is `agent`"),
            ));
        }
        Ok(json!({"modes": modes_json()}))
    }

    /// `session/set_config_option`: `model` picks a connected model, `effort` a level of the
    /// current model; `default` clears the effort choice. Every choice is written back to
    /// `session.json` so a later `session/load` or `session/resume` runs the same model and effort
    /// the picker showed, like the GUI's conversation metadata.
    fn set_config_option(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "session/set_config_option needs a `sessionId`".into()));
        };
        let Some(config_id) = params.get("configId").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "session/set_config_option needs a `configId`".into()));
        };
        if !matches!(config_id, "model" | "effort") {
            return Err((
                INVALID_PARAMS,
                format!("unknown config option `{config_id}`; the options are `model` and `effort`"),
            ));
        }
        let Some(value) = params.get("value").and_then(Value::as_str) else {
            return Err((
                INVALID_PARAMS,
                "session/set_config_option needs a string `value`".into(),
            ));
        };
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| (INVALID_PARAMS, format!("unknown session `{session_id}`")))?;
        let (new_choice, effort) = if config_id == "model" {
            let choice = resolve_request_choice(&self.connections, value)?;
            let connection = self
                .connections
                .get(choice.connection_index)
                .ok_or_else(|| (INVALID_PARAMS, "the selected model is no longer available".to_owned()))?;
            // The effort the session had is fitted to the new model's levels; a session with no
            // explicit effort keeps following its connection/config defaults.
            let offered = efforts_for_model(connection.style, &choice.model.efforts);
            let effort = fit_effort_choice(session.effort.as_deref(), &offered);
            (Some((choice, connection)), effort)
        } else {
            let choice = session.choice.as_ref().or(self.choice.as_ref());
            if value != "default"
                && !choice.is_some_and(|choice| {
                    efforts_for(&self.connections, choice)
                        .iter()
                        .any(|effort| effort == value)
                })
            {
                return Err((
                    INVALID_PARAMS,
                    format!("unknown effort `{value}`; choose default or one of the model's levels"),
                ));
            }
            (None, (value != "default").then(|| value.to_owned()))
        };
        // Publish and notify only after the metadata is durable.
        self.store
            .update_meta(session_id, |meta| {
                let Some((choice, connection)) = &new_choice else {
                    return meta.set_effort(&effort);
                };
                meta.connection = None;
                set_session_model(meta, choice, connection, effort.clone());
                true
            })
            .map_err(|error| session_edit_error(session_id, config_id, error))?;
        if let Some((choice, _)) = new_choice {
            session.choice = Some(choice);
        }
        session.effort = effort;
        let options = self.config_options_for(session_id);
        update(
            &self.link.writer,
            session_id,
            json!({"sessionUpdate": "config_option_update", "configOptions": options}),
        );
        let mut result = json!({});
        result["configOptions"] = options;
        Ok(result)
    }

    fn handle_prompt(&self, id: Value, params: &Value, cancel: Option<CancelToken>) {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            self.error(id, INVALID_PARAMS, "session/prompt needs a `sessionId`");
            return;
        };
        let Some(session) = self.sessions.get(session_id) else {
            self.error(id, INVALID_PARAMS, &format!("unknown session `{session_id}`"));
            return;
        };
        let Some(blocks) = params.get("prompt").and_then(Value::as_array) else {
            self.error(id, INVALID_PARAMS, "session/prompt needs a `prompt` array");
            return;
        };
        let (text, images) = prompt_content(blocks);
        if text.trim().is_empty() && images.is_empty() {
            self.error(id, INVALID_PARAMS, "the prompt is empty");
            return;
        }
        let cancel = cancel
            .or_else(|| self.cancels.lock().ok()?.get(session_id).cloned())
            .unwrap_or_default();
        if cancel.is_cancelled() {
            self.ok(id, json!({"stopReason": "cancelled"}));
            return;
        }
        let Some(choice) = self.session_choice(session_id) else {
            self.error(id, INTERNAL_ERROR, "no model is connected");
            return;
        };
        let Some(engine) = self.engine.clone() else {
            self.error(
                id,
                INTERNAL_ERROR,
                "PowerShell 7 or Windows PowerShell 5.1 was not found",
            );
            return;
        };
        let Some(connection) = self.connections.get(choice.connection_index) else {
            self.error(id, INTERNAL_ERROR, "the selected model is no longer available");
            return;
        };
        let effort = self.effective_effort(session_id, Some(choice));
        let meta = match self.store.load(session_id) {
            Ok(meta) => Some(meta),
            Err(error) => {
                eprintln!("barehand: the session metadata could not be read: {error}");
                None
            }
        };
        // A conversation keeps the connection settings it started with, as the GUI does: the
        // snapshot in `session.json` pins address, wire API and extra request fields until the
        // model is picked again.
        let snapshot = meta.as_ref().and_then(|meta| meta.connection.as_ref());
        let (style, base_url, extra_body) = turn_wire(snapshot, connection);
        let update_model = meta.as_ref().is_some_and(|meta| {
            meta.provider.as_ref() != Some(&choice.reference.provider)
                || meta.model.as_ref() != Some(&choice.reference.model)
                || meta.effort != effort
                || snapshot.is_none_or(|snapshot| !snapshot.matches(&connection.id, connection.service.id))
        });
        let update_title =
            meta.is_some_and(|meta| meta.title_source == TitleSource::Fallback && meta.title == NEW_SESSION_TITLE);
        let (cache_keepalive_s, cache_keepalive_max) = connection.cache_keepalive(&self.config);
        let mut turn = TurnConfig::base(
            session.transcript.clone(),
            session.cwd.clone(),
            session.id.clone(),
            style,
            base_url,
            choice.reference.model.clone(),
            self.transport.clone(),
        );
        turn.service_id = connection.service.id.to_owned();
        turn.context_window = choice.model.context_window;
        turn.input_type = choice.model.input_type();
        turn.api_key = connection.api_key.clone();
        turn.effort = effort;
        turn.extra_body = extra_body;
        turn.supports_websockets = connection.websockets(style, &turn.base_url);
        turn.max_output_tokens = choice.model.max_output;
        turn.prompt_cache_key = Some(prompt_cache_key(&session.id));
        if let Err(error) = connection.authenticate(&mut turn, &cancel) {
            if cancel.is_cancelled() {
                self.ok(id, json!({"stopReason": "cancelled"}));
            } else {
                self.error(
                    id,
                    INTERNAL_ERROR,
                    &format!("{} sign-in: {error}", connection.sign_in_name()),
                );
            }
            return;
        }
        turn.tools = vec![shell_tool(&session.cwd)];
        let mut mcp_handler: Option<McpHandler> = None;
        if !session.mcp.tools.is_empty() {
            turn.tools.extend_from_slice(&session.mcp.tools);
            let mcp = session.mcp.clone();
            mcp_handler = Some(Arc::new(move |name: &str, args: &Value| {
                let Some((index, original)) = mcp.lookup.get(name) else {
                    return format!("unknown MCP tool `{name}`");
                };
                let Some((server, spec)) = mcp.servers.get(*index) else {
                    return "The MCP server for this session is no longer configured.".to_owned();
                };
                match Client::open_named(server, spec, Duration::from_secs(60)) {
                    Ok(mut client) => match client.call(original, args.clone()) {
                        Ok(value) => {
                            let text = result_text(&value);
                            if text.trim().is_empty() {
                                "The MCP tool returned no text.".to_owned()
                            } else {
                                text
                            }
                        }
                        Err(error) => format!("MCP server {server} failed: {error}"),
                    },
                    Err(error) => format!("MCP server {server} could not start: {error}"),
                }
            }));
        }
        let caps = self.client_caps;
        if caps.read_text_file {
            turn.tools.push(fs_read_tool());
        }
        if caps.write_text_file {
            turn.tools.push(fs_write_tool());
        }
        if caps.terminal {
            turn.tools.push(client_terminal_tool());
        }
        let permissions = Arc::new(Mutex::new(Permissions::default()));
        if caps.any() || mcp_handler.is_some() {
            let link = self.link.clone();
            let cancel_for_tools = cancel.clone();
            let tool_permissions = permissions.clone();
            let session_id = session.id.clone();
            turn.custom_tool = Some(Arc::new(move |name: &str, args: &Value| {
                if call_denied(&tool_permissions) {
                    return "Permission denied by the client.".to_owned();
                }
                match name {
                    "read_file" if caps.read_text_file => client_read_file(&link, &cancel_for_tools, &session_id, args),
                    "write_file" if caps.write_text_file => {
                        client_write_file(&link, &cancel_for_tools, &session_id, args)
                    }
                    "terminal" if caps.terminal => client_terminal(&link, &cancel_for_tools, &session_id, args),
                    _ => match &mcp_handler {
                        Some(handler) => handler(name, args),
                        None => format!("unknown tool `{name}`"),
                    },
                }
            }));
        }
        turn.engine = Some(engine);
        turn.retry = RetryPolicy::default();
        turn.set_network_limits(
            self.config.request_max_retries,
            self.config.stream_max_retries,
            self.config.stream_idle_timeout_ms,
            self.config.retry_budget_s,
            self.config.unbounded_connection_retries,
        );
        turn.cache_keepalive_s = cache_keepalive_s;
        turn.cache_keepalive_max = cache_keepalive_max;
        turn.shell_env_policy = self.config.shell_environment_policy.clone();

        let hook_permissions = permissions.clone();
        turn.pre_bash_hook = Some(Arc::new(move |_: &str| {
            call_denied(&hook_permissions).then(|| "Permission denied by the ACP client.".to_owned())
        }));

        let user_images = self.store_prompt_images(session, &images);
        if update_model || update_title {
            let saved = self.store.update_meta(session_id, |meta| {
                if update_model {
                    set_session_model(meta, choice, connection, turn.effort.clone());
                }
                if update_title && meta.title_source == TitleSource::Fallback && meta.title == NEW_SESSION_TITLE {
                    meta.title = title_from_message(if text.trim().is_empty() { "Image" } else { &text });
                    meta.title_source = TitleSource::Manual;
                    return true;
                }
                update_model
            });
            if let Err(error) = saved {
                eprintln!("barehand: the session metadata could not be saved: {error}");
            }
        }
        let context_window = choice.model.context_window;
        let sink = &mut |event: AgentEvent| {
            emit_event(&self.link, &session.id, context_window, event, &cancel, &permissions);
        };
        let outcome = run_turn(
            turn,
            Start::NewUser {
                text,
                images: user_images,
            },
            &cancel,
            sink,
        );
        let (code, payload) = prompt_result(&outcome);
        match code {
            Some(code) => self.error(id, code, payload.as_str().unwrap_or("the turn failed")),
            None => self.ok(id, payload),
        }
    }

    /// Store a client-chosen title, replacing the automatic one. Returns the stored title and the
    /// session id when that session is active on this connection.
    fn rename_session(&self, params: &Value) -> Result<(String, Option<String>), (i64, String)> {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "session/set_title needs a `sessionId`".into()));
        };
        let Some(title) = params.get("title").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "session/set_title needs a `title`".into()));
        };
        let Some(title) = normalize_title(title) else {
            return Err((INVALID_PARAMS, "the title is empty after trimming".into()));
        };
        let now = barehand_core::time::now_unix();
        self.store
            .update_meta(session_id, |meta| meta.rename(&title, now))
            .map_err(|error| session_edit_error(session_id, "title", error))?;
        let active = self.sessions.contains_key(session_id).then(|| session_id.to_owned());
        Ok((title, active))
    }

    /// Remove a session from future listings by moving it to the Trash, as the window's delete
    /// does. Unknown sessions succeed silently. A failed move leaves the live session open.
    fn delete_session(&mut self, params: &Value) -> Result<(), (i64, String)> {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "session/delete needs a `sessionId`".into()));
        };
        if self.store.load(session_id).is_ok() {
            self.store
                .trash(session_id)
                .map_err(|error| (INTERNAL_ERROR, format!("the session could not be deleted: {error}")))?;
        }
        self.close_session(session_id);
        Ok(())
    }

    /// Register a session and give it its own cancel token.
    fn open_session(&mut self, session: Session) {
        if let Ok(mut cancels) = self.cancels.lock() {
            cancels.entry(session.id.clone()).or_default();
        }
        self.sessions.insert(session.id.clone(), session);
    }

    /// Forget an active session and cancel its running work; its messages can no longer be answered.
    fn close_session(&mut self, session_id: &str) {
        if let Ok(mut cancels) = self.cancels.lock()
            && let Some(token) = cancels.remove(session_id)
        {
            token.cancel();
        }
        self.sessions.remove(session_id);
    }

    /// Write the prompt's images into the session's `images/` folder and keep their `data:` URIs.
    /// Images the client encoded badly are skipped with a note on stderr.
    fn store_prompt_images(&self, session: &Session, images: &[(&str, &str)]) -> Vec<UserImage> {
        if images.is_empty() {
            return Vec::new();
        }
        let Ok(files) = self.store.files(&session.id) else {
            eprintln!("barehand: the session's images folder is unavailable");
            return Vec::new();
        };
        let mut out = Vec::with_capacity(images.len());
        let mut folder = MediaFolder::images(&files);
        for &(mime, data) in images {
            let Some(bytes) = base64_decode(data) else {
                eprintln!("barehand: skipping an image whose base64 data could not be decoded");
                continue;
            };
            let extension = image_extension(mime);
            match folder.store(&bytes, extension) {
                Ok(file_name) => out.push(UserImage {
                    file_name,
                    data_uri: format!("data:{mime};base64,{data}"),
                    detail: "auto".to_owned(),
                }),
                Err(error) => eprintln!("barehand: skipping an image that could not be stored: {error}"),
            }
        }
        out
    }

    /// Reopen a stored session for prompts. `replay` also returns the transcript's messages as
    /// `session/update` payloads for `session/load`.
    fn load_session(&mut self, params: &Value, replay: bool) -> Result<(String, Vec<Value>), (i64, String)> {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "the session methods need a `sessionId`".into()));
        };
        let Some(cwd) = params.get("cwd").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "the session methods need a `cwd`".into()));
        };
        if !Path::new(cwd).is_absolute() {
            return Err((INVALID_PARAMS, "`cwd` must be an absolute path".into()));
        }
        let meta = self
            .store
            .load(session_id)
            .map_err(|_| (INVALID_PARAMS, format!("unknown session `{session_id}`")))?;
        if !paths_match(&meta.cwd, cwd) {
            return Err((
                INVALID_PARAMS,
                "the session's working directory does not match `cwd`".into(),
            ));
        }
        let files = self
            .store
            .files(&meta.id)
            .map_err(|error| (INTERNAL_ERROR, format!("the session folder is missing: {error}")))?;
        let transcript_path = files.transcript();
        let updates = if replay {
            let document = transcript::load(&transcript_path)
                .map_err(|error| (INTERNAL_ERROR, format!("the transcript could not be read: {error}")))?;
            replay_updates(&document.items)
        } else {
            Vec::new()
        };
        // The model the session last ran, so a resumed session continues where it left off. A
        // model whose connection was removed or disabled falls back to the process default.
        let choice = meta
            .model_ref()
            .and_then(|reference| resolve_model(&self.connections, &reference).ok());
        let effort = meta
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|effort| !effort.is_empty());
        // A stored level the model no longer offers is fitted to the model this session runs, as a
        // model switch is: the picker hides a level the model does not offer, so a turn must not
        // run one either.
        let Some(running) = choice.as_ref().or(self.choice.as_ref()) else {
            return Err((
                INTERNAL_ERROR,
                "no model is connected; save a connection and a model in Barehand's Settings, or pass `-m`".into(),
            ));
        };
        let effort = effort.and_then(|level| fit_effort_choice(Some(level), &efforts_for(&self.connections, running)));
        // MCP servers the load request names are tried first; without them the session keeps the
        // tools of the session's earlier `session/new` for this process.
        let mcp = if params
            .get("mcpServers")
            .and_then(Value::as_array)
            .is_some_and(|entries| !entries.is_empty())
        {
            start_mcp(params)
        } else {
            self.sessions
                .get(&meta.id)
                .map(|session| Arc::clone(&session.mcp))
                .unwrap_or_default()
        };
        self.open_session(Session {
            id: meta.id.clone(),
            cwd: PathBuf::from(meta.cwd),
            transcript: transcript_path,
            choice,
            effort,
            mcp,
        });
        Ok((meta.id, updates))
    }

    fn ok(&self, id: Value, result: Value) {
        let mut message = json!({"jsonrpc": "2.0", "id": id});
        message["result"] = result;
        send(&self.link.writer, &message);
    }

    fn error(&self, id: Value, code: i64, message: &str) {
        send(
            &self.link.writer,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": code, "message": message},
            }),
        );
    }
}

/// One page of stored sessions for `session/list`, filtered by `cwd` and paged by an opaque cursor.
fn list_sessions(store: &SessionStore, params: &Value) -> Result<(Vec<Value>, Option<String>), (i64, String)> {
    let metas = store.list().map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
    page_sessions(
        &metas,
        params.get("cwd").and_then(Value::as_str),
        params.get("cursor").and_then(Value::as_str),
    )
}

/// Filter and page stored sessions for `session/list`.
fn page_sessions(
    metas: &[SessionMeta],
    cwd: Option<&str>,
    cursor: Option<&str>,
) -> Result<(Vec<Value>, Option<String>), (i64, String)> {
    if let Some(cwd) = cwd
        && !Path::new(cwd).is_absolute()
    {
        return Err((INVALID_PARAMS, "`cwd` must be an absolute path".into()));
    }
    let start = match cursor {
        None => 0,
        Some(text) => text
            .trim()
            .parse::<usize>()
            .map_err(|_| (INVALID_PARAMS, "the pagination cursor is not valid".to_owned()))?,
    };
    let mut filtered = metas
        .iter()
        .filter(|meta| cwd.is_none_or(|cwd| paths_match(&meta.cwd, cwd)))
        .skip(start);
    let sessions: Vec<Value> = filtered.by_ref().take(SESSION_PAGE_SIZE).map(session_info).collect();
    let next = filtered.next().map(|_| (start + sessions.len()).to_string());
    Ok((sessions, next))
}

fn session_info(meta: &SessionMeta) -> Value {
    let updated = if meta.updated > 0.0 { meta.updated as u64 } else { 0 };
    json!({
        "sessionId": meta.id,
        "cwd": meta.cwd,
        "title": meta.title,
        "updatedAt": barehand_core::time::rfc3339(updated),
    })
}

/// Two spellings of the same working folder: case- and trailing-separator-insensitive, as Windows
/// paths are.
fn paths_match(left: &str, right: &str) -> bool {
    fn normal(path: &str) -> &str {
        path.trim().trim_end_matches(['\\', '/'])
    }
    normal(left).eq_ignore_ascii_case(normal(right))
}

/// The transcript's user and assistant messages as `session/update` payloads, in order. A user
/// message's images are replayed as ACP image content next to its text, so a restored conversation
/// keeps the pictures it sent. A purely visual message still produces its image chunks.
fn replay_updates(items: &[Value]) -> Vec<Value> {
    let mut updates = Vec::new();
    for item in items {
        let user = transcript::is_message(item, "user");
        let kind = if user {
            "user_message_chunk"
        } else if transcript::is_message(item, "assistant") {
            "agent_message_chunk"
        } else {
            continue;
        };
        let text = transcript::message_text(item);
        if !text.trim().is_empty() {
            updates.push(json!({
                "sessionUpdate": kind,
                "content": {"type": "text", "text": text},
            }));
        }
        if !user {
            continue;
        }
        for (url, _) in transcript::image_parts(item) {
            let Some((mime, data)) = data_uri_parts(url) else {
                continue;
            };
            updates.push(json!({
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "image", "mimeType": mime, "data": data},
            }));
        }
    }
    updates
}

/// Split a `data:<mime>;base64,<data>` URI into its MIME type and base64 payload. None for any
/// other URI (a local path or an `https:` URL), which ACP image content cannot carry.
fn data_uri_parts(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    if mime.trim().is_empty() || data.is_empty() {
        return None;
    }
    Some((mime, data))
}

/// Start the MCP servers a `session/new` request asked for and collect the tools they offer. A
/// server that fails to start is reported on stderr and skipped.
fn start_mcp(params: &Value) -> Arc<SessionMcp> {
    let Some(entries) = params.get("mcpServers").and_then(Value::as_array) else {
        return Arc::new(SessionMcp::default());
    };
    let mut servers: Vec<(String, McpServerConfig)> = Vec::new();
    let mut lookup = BTreeMap::new();
    let mut tools = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let Some((server, spec)) = mcp_server_spec(entry) else {
            eprintln!("barehand: skipping an MCP server entry without a command or URL");
            continue;
        };
        let index = servers.len();
        let mut client = match Client::open_named(&server, &spec, Duration::from_secs(30)) {
            Ok(client) => client,
            Err(error) => {
                eprintln!("barehand: MCP server {server} could not start: {error}");
                continue;
            }
        };
        let list = match client.tools() {
            Ok(list) => list,
            Err(error) => {
                eprintln!("barehand: MCP server {server} could not list its tools: {error}");
                continue;
            }
        };
        for tool in list {
            let Some(original) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let exposed = mcp_tool_name(&server, original, &mut seen);
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("An MCP tool")
                .to_owned();
            let parameters = tool
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            tools.push(ToolSpec {
                name: exposed.clone(),
                description,
                parameters,
            });
            lookup.insert(exposed, (index, original.to_owned()));
        }
        servers.push((server, spec));
    }
    if tools.is_empty() {
        return Arc::new(SessionMcp::default());
    }
    Arc::new(SessionMcp { tools, lookup, servers })
}

/// The ACP `mcpServers` entry as the store's server config, with its name.
fn mcp_server_spec(entry: &Value) -> Option<(String, McpServerConfig)> {
    let name = entry.get("name").and_then(Value::as_str)?.trim().to_owned();
    if name.is_empty() {
        return None;
    }
    let text = |key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    // A streamable-HTTP server is addressed by its URL; anything else runs a command.
    let spec = if let Some(url) = text("url") {
        McpServerConfig {
            url: Some(url),
            headers: mcp_pairs(entry.get("headers")),
            ..McpServerConfig::default()
        }
    } else {
        McpServerConfig {
            command: Some(text("command")?),
            args: entry
                .get("args")
                .and_then(Value::as_array)
                .map(|args| args.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default(),
            env: mcp_pairs(entry.get("env")),
            cwd: text("cwd"),
            ..McpServerConfig::default()
        }
    };
    Some((name, spec))
}

/// Environment or header pairs: ACP sends `[{"name","value"}]`, settings use an object.
fn mcp_pairs(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut pairs = BTreeMap::new();
    match value {
        Some(Value::Array(items)) => {
            for item in items {
                let name = item.get("name").and_then(Value::as_str);
                let value = item.get("value").and_then(Value::as_str);
                if let (Some(name), Some(value)) = (name, value) {
                    pairs.insert(name.to_owned(), value.to_owned());
                }
            }
        }
        Some(Value::Object(map)) => {
            for (name, value) in map {
                if let Some(value) = value.as_str() {
                    pairs.insert(name.clone(), value.to_owned());
                }
            }
        }
        _ => {}
    }
    pairs
}

/// A tool name for the model: `mcp_<server>_<tool>`, unique within the session.
fn mcp_tool_name(server: &str, tool: &str, seen: &mut HashSet<String>) -> String {
    let clean = |text: &str| {
        text.chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    let base = format!("mcp_{}_{}", clean(server), clean(tool));
    let mut name = base.clone();
    let mut suffix = 1;
    while !seen.insert(name.clone()) {
        name = format!("{base}_{suffix}");
        suffix += 1;
    }
    name
}

/// The `read_file` tool, offered when the client advertises `fs/readTextFile`.
fn fs_read_tool() -> ToolSpec {
    ToolSpec {
        name: "read_file".into(),
        description: "Read a UTF-8 text file through the ACP client's file system.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file to read."},
                "line": {"type": "integer", "minimum": 1, "description": "The first line to read, counting from 1."},
                "limit": {"type": "integer", "minimum": 1, "description": "How many lines to read."}
            },
            "required": ["path"],
            "additionalProperties": false
        }),
    }
}

/// The `write_file` tool, offered when the client advertises `fs/writeTextFile`.
fn fs_write_tool() -> ToolSpec {
    ToolSpec {
        name: "write_file".into(),
        description: "Write UTF-8 text to a file through the ACP client's file system.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file to write."},
                "content": {"type": "string", "description": "The complete new contents."}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        }),
    }
}

/// Send one JSON-RPC request to the client and wait for its response with the same id.
fn client_request(link: &ClientLink, cancel: &CancelToken, method: &str, params: Value) -> Result<Value, String> {
    client_request_with_budget(link, cancel, method, params, Duration::from_secs(60))
}

fn client_request_with_budget(
    link: &ClientLink,
    cancel: &CancelToken,
    method: &str,
    params: Value,
    budget: Duration,
) -> Result<Value, String> {
    if cancel.is_cancelled() {
        return Err("the turn was cancelled".into());
    }
    let id = link.next_id.fetch_add(1, Ordering::Relaxed) + 1;
    let mut request = json!({"jsonrpc": "2.0", "id": id, "method": method});
    request["params"] = params;
    send(&link.writer, &request);
    drop(request);
    let started = std::time::Instant::now();
    let receiver = link
        .responses
        .lock()
        .map_err(|_| "the ACP channel is closed".to_owned())?;
    let mut cancelled_at = None;
    loop {
        let remaining = budget.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(format!("the client did not answer within {} s", budget.as_secs()));
        }
        let wait = if cancel.is_cancelled() {
            // A terminal may already exist. Allow a late id to reach kill/release, never
            // resend the command or wait for its exit with a cancelled turn.
            let elapsed = cancelled_at.get_or_insert_with(std::time::Instant::now).elapsed();
            let grace = Duration::from_millis(250).saturating_sub(elapsed);
            if method != "terminal/create" || grace.is_zero() {
                return Err("the turn was cancelled".to_owned());
            }
            remaining.min(grace)
        } else {
            cancel.limit_wait(remaining.min(Duration::from_millis(100)))
        };
        match receiver.recv_timeout(wait) {
            Ok(mut response) => {
                if response.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                if let Some(error) = response.get("error") {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown client error");
                    return Err(message.to_owned());
                }
                return Ok(response.get_mut("result").map(Value::take).unwrap_or_default());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err("the ACP connection closed".to_owned());
            }
        }
    }
}

/// `read_file`: ask the client for the text and return it as the tool result.
fn client_read_file(link: &ClientLink, cancel: &CancelToken, session_id: &str, args: &Value) -> String {
    let Some(path) = args.get("path").and_then(Value::as_str).filter(|path| !path.is_empty()) else {
        return "read_file: `path` must be a non-empty string; nothing was read.".to_owned();
    };
    let mut params = json!({"sessionId": session_id, "path": path});
    for key in ["line", "limit"] {
        if let Some(number) = args.get(key).and_then(Value::as_i64) {
            params[key] = json!(number);
        }
    }
    match client_request(link, cancel, "fs/read_text_file", params) {
        Ok(mut result) => match result.get_mut("content").map(Value::take) {
            Some(Value::String(content)) if !content.is_empty() => content,
            _ => format!("read_file: {path} is empty."),
        },
        Err(error) => format!("read_file: {error}"),
    }
}

/// `write_file`: hand the text to the client and report what happened.
fn client_write_file(link: &ClientLink, cancel: &CancelToken, session_id: &str, args: &Value) -> String {
    let Some(path) = args.get("path").and_then(Value::as_str).filter(|path| !path.is_empty()) else {
        return "write_file: `path` must be a non-empty string; nothing was written.".to_owned();
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return "write_file: `content` must be a string; nothing was written.".to_owned();
    };
    let params = json!({"sessionId": session_id, "path": path, "content": content});
    match client_request(link, cancel, "fs/write_text_file", params) {
        Ok(_) => format!("write_file: wrote {path}."),
        Err(error) => format!("write_file: {error}"),
    }
}

/// The `terminal` tool, offered when the client advertises `clientCapabilities.terminal`.
fn client_terminal_tool() -> ToolSpec {
    ToolSpec {
        name: "terminal".into(),
        description: "Run one command in a terminal owned by the ACP client. The client decides the shell and \
             sandbox; arguments are passed without a shell."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The executable to run."},
                "args": {"type": "array", "items": {"type": "string"}, "description": "Arguments for the executable."},
                "cwd": {"type": "string", "description": "Working folder for the command."},
                "env": {
                    "type": "array",
                    "items": {"type": "object", "properties": {"name": {"type": "string"}, "value": {"type": "string"}}, "required": ["name", "value"], "additionalProperties": false},
                    "description": "Extra environment entries."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }),
    }
}

/// Run one command through the client's terminal: create, wait for its exit, collect the output,
/// then release it. A cancelled or timed-out wait kills the terminal before releasing it.
fn client_terminal(link: &ClientLink, cancel: &CancelToken, session_id: &str, args: &Value) -> String {
    let Some(command) = args
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| !command.trim().is_empty())
    else {
        return "terminal: `command` must be a non-empty string; nothing was run.".to_owned();
    };
    let mut params = json!({
        "sessionId": session_id,
        "command": command,
        "args": args.get("args").and_then(Value::as_array).map_or(&[][..], Vec::as_slice),
    });
    if let Some(cwd) = args.get("cwd").and_then(Value::as_str) {
        params["cwd"] = json!(cwd);
    }
    let env = mcp_pairs(args.get("env"));
    if !env.is_empty() {
        params["env"] = Value::Array(
            env.into_iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect(),
        );
    }
    let created = match client_request(link, cancel, "terminal/create", params) {
        Ok(result) => result,
        Err(error) => return format!("terminal: {error}"),
    };
    let Some(terminal_id) = created.get("terminalId").and_then(Value::as_str) else {
        return "terminal: the client returned no terminal id.".to_owned();
    };
    let params = || json!({"sessionId": session_id, "terminalId": terminal_id});
    // Never reuse the cancelled turn for cleanup. A client that stops answering
    // must not stall the entire request loop for two more 60-second timeouts.
    let cleanup = |method| {
        let _ = client_request_with_budget(link, &CancelToken::new(), method, params(), Duration::from_secs(1));
    };
    let exit = match client_request(link, cancel, "terminal/wait_for_exit", params()) {
        Ok(exit) => exit,
        Err(error) => {
            cleanup("terminal/kill");
            cleanup("terminal/release");
            return format!("terminal: {error}");
        }
    };
    let output = client_request(link, cancel, "terminal/output", params());
    cleanup("terminal/release");
    let mut output = match output {
        Ok(output) => output,
        Err(error) => return format!("terminal: {error}"),
    };
    let mut result = match output.get_mut("output").map(Value::take) {
        Some(Value::String(text)) => text,
        _ => String::new(),
    };
    let status = exit
        .get("exitCode")
        .and_then(Value::as_i64)
        .map(|code| format!("[exit {code}]"))
        .unwrap_or_else(|| "[exit status unknown]".to_owned());
    if output.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
        result.push_str("\n[output truncated by the client]");
    }
    if !result.is_empty() && !result.ends_with('\n') {
        result.push('\n');
    }
    result.push_str(&status);
    result
}

/// Every connected model as `(reference, label)`; disconnected connections are skipped because a
/// selected model must be callable.
fn available_models(connections: &[ResolvedConnection]) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    for connection in connections.iter().filter(|connection| connection.connected) {
        for model in &connection.models {
            rows.push((
                format!("{}/{}", connection.id, model.id),
                format!("{} · {}", connection.label, model.label),
            ));
        }
    }
    rows
}

/// Resolve a `session/new` or `session/set_config_option` model reference. The returned error is
/// the JSON-RPC code and message the client sees: a malformed reference or a connection that is
/// gone is `INVALID_PARAMS`, while a model that cannot be turned on (no context window, missing
/// key, no base URL) names the setting to fix, as the GUI's `validate_turnable` does.
fn resolve_request_choice(connections: &[ResolvedConnection], value: &str) -> Result<ModelChoice, (i64, String)> {
    let Some(reference) = ModelRef::parse(value) else {
        return Err((
            INVALID_PARAMS,
            format!("invalid model reference `{value}`; use <connection>/<model>"),
        ));
    };
    let choice = resolve_model(connections, &reference).map_err(|error| (INVALID_PARAMS, error.to_string()))?;
    let connection = &connections[choice.connection_index];
    if choice.model.context_window.is_none_or(|window| window == 0) {
        return Err((
            INVALID_PARAMS,
            format!(
                "{} has no context window. Add one in Settings → Models.",
                connection.service.name
            ),
        ));
    }
    Ok(choice)
}

/// Keep the same picker levels as the window, including `persistent` when supported.
fn efforts_for(connections: &[ResolvedConnection], choice: &ModelChoice) -> Vec<String> {
    let style = connections
        .get(choice.connection_index)
        .map_or(ApiStyle::Responses, |connection| connection.style);
    efforts_for_model(style, &choice.model.efforts)
}

/// Pin a connection on first use, keeping its snapshot until the model is picked again.
fn set_session_model(
    meta: &mut SessionMeta,
    choice: &ModelChoice,
    connection: &ResolvedConnection,
    effort: Option<String>,
) {
    meta.provider = Some(choice.reference.provider.clone());
    meta.model = Some(choice.reference.model.clone());
    meta.effort = effort;
    capture_connection(meta, connection);
}

fn session_edit_error(id: &str, field: &str, error: barehand_core::Error) -> (i64, String) {
    match error {
        barehand_core::Error::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound => {
            (RESOURCE_NOT_FOUND, format!("unknown session `{id}`"))
        }
        _ => (INTERNAL_ERROR, format!("the {field} could not be saved: {error}")),
    }
}

/// The single mode Barehand offers to ACP clients.
fn modes_json() -> Value {
    json!({
        "availableModes": [{
            "id": "agent",
            "name": "Agent",
            "description": "Run turns with the shell tool and any extra tools the session offers.",
        }],
        "currentModeId": "agent",
    })
}

/// The session's `effort` select option, built from the selected model's levels.
fn config_options(
    models: &[(String, String)],
    current_model: &str,
    efforts: &[String],
    current_effort: Option<&str>,
) -> Value {
    let model_options: Vec<Value> = models
        .iter()
        .map(|(reference, label)| json!({"value": reference, "name": label}))
        .collect();
    let mut options = vec![json!({"value": "default", "name": "Default"})];
    for effort in efforts {
        let mut name = effort.clone();
        if let Some(first) = name.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        options.push(json!({"value": effort, "name": name}));
    }
    json!([
        {
            "id": "model",
            "name": "Model",
            "type": "select",
            "currentValue": current_model,
            "options": model_options,
        },
        {
            "id": "effort",
            "name": "Reasoning effort",
            "type": "select",
            "currentValue": current_effort.unwrap_or("default"),
            "options": options,
        }
    ])
}

/// The `initialize` result: ACP v1 with the capabilities this agent really supports.
fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
            "mcpCapabilities": {"http": true, "sse": false},
            "sessionCapabilities": {"list": {}, "resume": {}, "close": {}, "title": {}, "delete": {}},
        },
        "agentInfo": {"name": "Barehand", "version": env!("CARGO_PKG_VERSION")},
    })
}

/// Flatten ACP prompt blocks into the transcript text and image parts. Text blocks and embedded
/// text resources become text; image blocks become `data:` URLs; audio is not offered and is
/// ignored.
fn prompt_content(blocks: &[Value]) -> (String, Vec<(&str, &str)>) {
    let mut parts: Vec<Cow<'_, str>> = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    parts.push(Cow::Borrowed(text));
                }
            }
            Some("resource") => {
                let resource = block.get("resource");
                let uri = resource
                    .and_then(|resource| resource.get("uri"))
                    .and_then(Value::as_str)
                    .unwrap_or("resource");
                if let Some(text) = resource
                    .and_then(|resource| resource.get("text"))
                    .and_then(Value::as_str)
                {
                    parts.push(Cow::Owned(format!("{uri}:\n{text}")));
                }
            }
            Some("resource_link") => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                let uri = block.get("uri").and_then(Value::as_str).unwrap_or("");
                parts.push(Cow::Owned(format!("{name} ({uri})")));
            }
            Some("image") => {
                let data = block.get("data").and_then(Value::as_str).unwrap_or("");
                if !data.is_empty() {
                    let mime = block.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
                    images.push((mime, data));
                }
            }
            _ => {}
        }
    }
    (parts.join("\n\n"), images)
}

/// Collapse whitespace, reject empty titles and cap the stored title at 120 characters.
fn normalize_title(raw: &str) -> Option<String> {
    let mut title: String = crate::compact_chars(raw).take(120).collect();
    title.truncate(title.trim_end().len());
    (!title.is_empty()).then_some(title)
}

/// The file extension for an image's MIME type; unknown types are stored as PNG.
fn image_extension(mime: &str) -> &'static str {
    let mime = mime.to_ascii_lowercase();
    if mime.ends_with("jpeg") || mime.ends_with("jpg") {
        "jpg"
    } else if mime.ends_with("gif") {
        "gif"
    } else if mime.ends_with("webp") {
        "webp"
    } else {
        "png"
    }
}

/// Decode standard base64, ignoring surrounding whitespace. None when the text is not base64.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let table = |byte: u8| -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut chunk = [0u8; 4];
    let mut count = 0;
    let mut padding = 0;
    for byte in text.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        if count == 0 && padding != 0 {
            return None;
        }
        if byte == b'=' {
            if count < 2 || padding >= 2 {
                return None;
            }
            padding += 1;
            chunk[count] = 0;
            count += 1;
        } else {
            if padding > 0 {
                return None;
            }
            chunk[count] = table(byte)?;
            count += 1;
        }
        if count == 4 {
            out.push((chunk[0] << 2) | (chunk[1] >> 4));
            if padding < 2 {
                out.push((chunk[1] << 4) | (chunk[2] >> 2));
            }
            if padding == 0 {
                out.push((chunk[2] << 6) | chunk[3]);
            }
            count = 0;
        }
    }
    (count == 0).then_some(out)
}

/// The `session/prompt` result, or an error code and message when the turn failed.
fn prompt_result(outcome: &barehand_agent::TurnOutcome) -> (Option<i64>, Value) {
    match outcome.status {
        TurnStatus::Replied => (None, json!({"stopReason": "end_turn"})),
        TurnStatus::Interrupted => (None, json!({"stopReason": "cancelled"})),
        TurnStatus::Refused => (None, json!({"stopReason": "refusal"})),
        TurnStatus::ContextFull => (None, json!({"stopReason": "max_tokens"})),
        TurnStatus::Error => (Some(INTERNAL_ERROR), json!(outcome.summary)),
    }
}

/// Turn one agent event into the matching `session/update` notification, asking for tool
/// permission first when the client has not already allowed everything.
fn emit_event(
    link: &ClientLink,
    session_id: &str,
    context_window: Option<u32>,
    event: AgentEvent,
    cancel: &CancelToken,
    permissions: &Arc<Mutex<Permissions>>,
) {
    let writer = &link.writer;
    match event {
        AgentEvent::TextDelta { text } => {
            update(
                writer,
                session_id,
                json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
            );
        }
        AgentEvent::ReasoningDelta { text } | AgentEvent::ReasoningSummaryDelta { text, .. } => {
            update(
                writer,
                session_id,
                json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}}),
            );
        }
        AgentEvent::ToolCall { id, name, args, .. } => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let title = args
                .get("description")
                .and_then(Value::as_str)
                .filter(|description| !description.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{name}: {command}"));
            update(
                writer,
                session_id,
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": title,
                    "kind": "execute",
                    "status": "pending",
                }),
            );
            let allowed = request_permission(link, session_id, &id, &title, &command, cancel, permissions);
            if let Ok(mut state) = permissions.lock() {
                state.current_denied = !allowed;
            }
            let status = if allowed { "in_progress" } else { "failed" };
            let mut payload = json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": status,
            });
            if !allowed {
                payload["content"] = json!([{
                    "type": "content",
                    "content": {"type": "text", "text": "Permission denied by the client."},
                }]);
            }
            update(writer, session_id, payload);
        }
        AgentEvent::ToolOutput { id, text, .. } => {
            if call_denied(permissions) {
                return;
            }
            update(
                writer,
                session_id,
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": "in_progress",
                    "content": [{"type": "content", "content": {"type": "text", "text": text}}],
                }),
            );
        }
        AgentEvent::ToolEnd {
            id,
            exit_code,
            killed,
            cancelled,
            result,
            ..
        } => {
            if call_denied(permissions) {
                return;
            }
            let failed = cancelled || killed || exit_code.is_some_and(|code| code != 0);
            let status = if failed { "failed" } else { "completed" };
            update(
                writer,
                session_id,
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": status,
                    "content": [{"type": "content", "content": {"type": "text", "text": result}}],
                }),
            );
        }
        AgentEvent::Step {
            cumulative_input,
            cumulative_output,
            ..
        } => {
            let Some(size) = context_window else {
                return;
            };
            let payload = json!({
                "sessionUpdate": "usage_update",
                "used": cumulative_input + cumulative_output,
                "size": size,
            });
            update(writer, session_id, payload);
        }
        AgentEvent::Notice { text } => {
            eprintln!("barehand: {text}");
        }
        AgentEvent::InputAccepted
        | AgentEvent::OutputTokens { .. }
        | AgentEvent::ToolPreparing { .. }
        | AgentEvent::TurnStarted { .. }
        | AgentEvent::Retrying { .. }
        | AgentEvent::ContextTrimmed(_)
        | AgentEvent::UserSteer { .. }
        | AgentEvent::TurnEnd { .. } => {}
    }
}

/// Ask the client for permission for one tool call. Returns whether the call may run.
fn request_permission(
    link: &ClientLink,
    session_id: &str,
    tool_call_id: &str,
    title: &str,
    command: &str,
    cancel: &CancelToken,
    permissions: &Arc<Mutex<Permissions>>,
) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    {
        let permissions = match permissions.lock() {
            Ok(permissions) => permissions,
            Err(_) => return false,
        };
        if permissions.deny_all {
            return false;
        }
        if permissions.allow_all {
            return true;
        }
    }
    let mut params = json!({
        "sessionId": session_id,
        "toolCall": {
            "toolCallId": tool_call_id,
            "title": title,
            "kind": "execute",
            "status": "pending",
            "content": [{"type": "content", "content": {"type": "text", "text": command}}],
        },
    });
    params["options"] = Value::Array(
        [
            ("allow_once", "Allow once"),
            ("allow_always", "Always allow"),
            ("reject_once", "Reject"),
            ("reject_always", "Always reject"),
        ]
        .into_iter()
        .map(|(kind, name)| json!({"optionId": kind, "name": name, "kind": kind}))
        .collect(),
    );
    let Ok(result) = client_request_with_budget(link, cancel, "session/request_permission", params, PERMISSION_TIMEOUT)
    else {
        return false;
    };
    let outcome = &result["outcome"];
    if cancel.is_cancelled() || outcome["outcome"] != "selected" {
        return false;
    }
    match outcome["optionId"].as_str() {
        Some("allow_once") => true,
        Some(option @ ("allow_always" | "reject_always")) => {
            let Ok(mut state) = permissions.lock() else {
                return false;
            };
            let allow = option == "allow_always";
            state.allow_all = allow;
            state.deny_all = !allow;
            allow
        }
        _ => false,
    }
}

fn update(writer: &Writer, session_id: &str, update: Value) {
    let mut message = json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session_id},
    });
    // Move the payload directly: a replayed update may contain an entire base64 image.
    message["params"]["update"] = update;
    send(writer, &message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir as test_root;

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn buffer_writer() -> (Writer, Arc<Mutex<Vec<u8>>>) {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer: Writer = Arc::new(Mutex::new(Box::new(SharedWriter(buffer.clone()))));

        (writer, buffer)
    }

    #[test]
    fn acp_mcp_entries_become_stdio_or_http_configs() {
        let stdio = mcp_server_spec(&json!({
            "name": "mock",
            "command": "node",
            "args": ["server.js", "--flag"],
            "env": [{"name": "TOKEN", "value": "abc"}],
            "cwd": "C:/work"
        }))
        .expect("stdio entry");
        assert_eq!(stdio.0, "mock");
        assert_eq!(stdio.1.command.as_deref(), Some("node"));
        assert_eq!(stdio.1.args, ["server.js", "--flag"]);
        assert_eq!(stdio.1.env.get("TOKEN").map(String::as_str), Some("abc"));
        assert_eq!(stdio.1.cwd.as_deref(), Some("C:/work"));
        assert!(stdio.1.url.is_none());

        let http = mcp_server_spec(&json!({
            "name": "web",
            "type": "http",
            "url": "https://example.test/mcp",
            "headers": {"Authorization": "Bearer t"}
        }))
        .expect("http entry");
        assert_eq!(http.1.url.as_deref(), Some("https://example.test/mcp"));
        assert_eq!(
            http.1.headers.get("Authorization").map(String::as_str),
            Some("Bearer t")
        );
        assert!(http.1.command.is_none());

        assert!(mcp_server_spec(&json!({"name": "empty"})).is_none());
        assert!(mcp_server_spec(&json!({"command": "node"})).is_none());
    }

    #[test]
    fn mcp_tool_names_are_clean_and_unique() {
        let mut seen = HashSet::new();
        let first = mcp_tool_name("my server", "read/file", &mut seen);
        assert_eq!(first, "mcp_my_server_read_file");
        let same = mcp_tool_name("my server", "read/file", &mut seen);
        assert_eq!(same, "mcp_my_server_read_file_1");
        let shell_like = mcp_tool_name("s", "shell", &mut seen);
        assert_ne!(shell_like, "shell");
        assert!(first.starts_with("mcp_"));
    }

    #[test]
    fn a_client_request_round_trips_through_the_acp_channel() {
        let (writer, seen) = buffer_writer();
        let (reply, responses) = mpsc::channel();
        let responses = Arc::new(Mutex::new(responses));
        let next_id = Arc::new(AtomicU64::new(0));
        let link = ClientLink {
            writer,
            responses,
            next_id,
        };
        let responder = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            loop {
                let text = {
                    let buffer = seen.lock().unwrap();
                    String::from_utf8_lossy(&buffer).to_string()
                };
                if let Some(line) = text.lines().next()
                    && let Ok(request) = serde_json::from_str::<Value>(line)
                {
                    let id = request["id"].clone();
                    reply
                        .send(json!({"jsonrpc": "2.0", "id": id, "result": {"content": "line one\nline two"}}))
                        .unwrap();
                    return;
                }
                if started.elapsed() > std::time::Duration::from_secs(2) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let cancel = CancelToken::new();
        let result = client_request(
            &link,
            &cancel,
            "fs/read_text_file",
            json!({"sessionId": "s1", "path": "C:/work/a.txt"}),
        );
        let result = result.expect("the client answers");
        assert_eq!(result["content"], "line one\nline two");
        responder.join().unwrap();

        let empty = client_read_file(&link, &cancel, "s1", &json!({}));
        assert!(empty.contains("`path` must be a non-empty string"), "{empty}");
    }

    #[test]
    fn a_terminal_runs_to_exit_and_returns_its_output() {
        let (writer, seen) = buffer_writer();
        let (reply, responses) = mpsc::channel();
        let responses = Arc::new(Mutex::new(responses));
        let next_id = Arc::new(AtomicU64::new(0));
        let link = ClientLink {
            writer,
            responses,
            next_id,
        };
        let responder = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let mut processed = 0usize;
            let mut released = false;
            loop {
                let text = {
                    let buffer = seen.lock().unwrap();
                    String::from_utf8_lossy(&buffer).to_string()
                };
                let lines: Vec<String> = text.lines().map(str::to_owned).collect();
                for line in lines.iter().skip(processed) {
                    let Ok(request) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let id = request["id"].clone();
                    let method = request["method"].as_str().unwrap_or_default();
                    let result = match method {
                        "terminal/create" => json!({"terminalId": "t1"}),
                        "terminal/wait_for_exit" => json!({"exitCode": 3}),
                        "terminal/output" => json!({"output": "hello\n", "truncated": true}),
                        "terminal/kill" | "terminal/release" => json!({}),
                        _ => Value::Null,
                    };
                    reply
                        .send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        .unwrap();
                    if method == "terminal/release" {
                        released = true;
                    }
                }
                processed = lines.len();
                if released || started.elapsed() > std::time::Duration::from_secs(2) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let cancel = CancelToken::new();
        let result = client_terminal(&link, &cancel, "s1", &json!({"command": "echo", "args": ["hi"]}));
        assert!(result.contains("hello"), "{result}");
        assert!(result.contains("[exit 3]"), "{result}");
        assert!(result.contains("[output truncated by the client]"), "{result}");
        responder.join().unwrap();

        let missing = client_terminal(&link, &cancel, "s1", &json!({}));
        assert!(missing.contains("`command` must be a non-empty string"), "{missing}");
    }

    #[test]
    fn a_stdio_mcp_server_is_listed_and_called() {
        let Some(engine) = barehand_shell::discover_all()
            .into_iter()
            .find(|engine| engine.category == barehand_core::script::ScriptCategory::PowerShell)
        else {
            eprintln!("skipped: no PowerShell installed");
            return;
        };
        let root = std::env::temp_dir().join(format!(
            "barehand-mcp-bridge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_millis())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&root);
        let script = root.join("server.ps1");
        let body = r#"
$ErrorActionPreference = 'Stop'
while ($null -ne ($line = [Console]::In.ReadLine())) {
  if ($line.Trim().Length -eq 0) { continue }
  $msg = $line | ConvertFrom-Json
  if ($null -eq $msg.id) { continue }
  $id = $msg.id
  switch ($msg.method) {
    'initialize' {
      $out = @{ jsonrpc='2.0'; id=$id; result=@{ protocolVersion='2024-11-05'; capabilities=@{}; serverInfo=@{ name='mock'; version='1.0' } } }
    }
    'tools/list' {
      $out = @{ jsonrpc='2.0'; id=$id; result=@{ tools=@(@{ name='echo'; description='Echo the given text.'; inputSchema=@{ type='object'; properties=@{ text=@{ type='string' } }; required=@('text') } }) } }
    }
    'tools/call' {
      $text = [string]$msg.params.arguments.text
      $out = @{ jsonrpc='2.0'; id=$id; result=@{ content=@(@{ type='text'; text="echo:$text" }) } }
    }
    default {
      $out = @{ jsonrpc='2.0'; id=$id; error=@{ code=-32601; message='method not found' } }
    }
  }
  [Console]::Out.WriteLine(($out | ConvertTo-Json -Depth 10 -Compress))
}
"#;
        std::fs::write(&script, body).expect("write the mock server");
        let params = json!({
            "mcpServers": [{
                "name": "mock",
                "command": engine.path.to_string_lossy(),
                "args": ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script.to_string_lossy()],
                "env": []
            }]
        });
        let mcp = start_mcp(&params);
        assert_eq!(mcp.tools.len(), 1, "the mock server offers one tool");
        assert_eq!(mcp.tools[0].name, "mcp_mock_echo");
        let (index, original) = mcp.lookup.get("mcp_mock_echo").expect("lookup entry");
        let (server, spec) = mcp.servers.get(*index).expect("server entry");
        let mut client = Client::open(spec, Duration::from_secs(30)).expect("reopen the server");
        let value = client.call(original, json!({"text": "hi"})).expect("call the tool");
        let text = result_text(&value);
        assert!(text.contains("echo:hi"), "{text}");
        assert_eq!(server, "mock");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_connected_connections_supply_model_options() {
        let model = |id: &str, label: &str| barehand_core::models::ModelEntry {
            id: id.to_owned(),
            label: label.to_owned(),
            ..barehand_core::models::ModelEntry::default()
        };
        let service = |id: &str| {
            barehand_core::models::SERVICES
                .iter()
                .find(|service| service.id == id)
                .expect("a built-in service")
        };
        let connection = |id: &str, connected: bool| ResolvedConnection {
            id: id.to_owned(),
            label: id.to_owned(),
            service: service(id),
            config: None,
            base_url: service(id).default_base.to_owned(),
            style: service(id).api_style,
            api_key: None,
            key_error: None,
            key_env: None,
            connected,
            models: vec![model("m", "Model")],
            default_model: None,
        };
        let rows = available_models(&[connection("anthropic", true), connection("chatgpt", false)]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "anthropic/m");
        assert_eq!(rows[0].1, "anthropic · Model");
    }

    #[test]
    fn sessions_advertise_one_mode_and_an_effort_option() {
        let modes = modes_json();
        assert_eq!(modes["currentModeId"], "agent");
        assert_eq!(modes["availableModes"].as_array().unwrap().len(), 1);

        let models = vec![("openai/gpt-6.1-sol".to_owned(), "OpenAI · GPT-6.1 Sol".to_owned())];
        let efforts = vec!["low".to_owned(), "high".to_owned()];
        let options = config_options(&models, "openai/gpt-6.1-sol", &efforts, None);
        assert_eq!(options[0]["id"], "model");
        assert_eq!(options[0]["type"], "select");
        assert_eq!(options[0]["currentValue"], "openai/gpt-6.1-sol");
        assert_eq!(options[0]["options"][0]["value"], "openai/gpt-6.1-sol");
        assert_eq!(options[1]["id"], "effort");
        assert_eq!(options[1]["type"], "select");
        assert_eq!(options[1]["currentValue"], "default");
        let values: Vec<&str> = options[1]["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|option| option["value"].as_str())
            .collect();
        assert_eq!(values, ["default", "low", "high"]);
        assert_eq!(options[1]["options"][1]["name"], "Low");

        let chosen = config_options(&models, "openai/gpt-6.1-sol", &efforts, Some("high"));
        assert_eq!(chosen[1]["currentValue"], "high");
    }

    #[test]
    fn initialize_announces_version_and_real_capabilities() {
        let result = initialize_result();
        assert_eq!(result["protocolVersion"], json!(1));
        assert_eq!(result["agentCapabilities"]["loadSession"], json!(true));
        assert_eq!(result["agentCapabilities"]["promptCapabilities"]["image"], json!(true));
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            json!(true)
        );
        assert!(result["agentCapabilities"]["sessionCapabilities"]["list"].is_object());
        assert!(result["agentCapabilities"]["sessionCapabilities"]["resume"].is_object());
        assert!(result["agentCapabilities"]["sessionCapabilities"]["close"].is_object());
        assert!(result["agentCapabilities"]["sessionCapabilities"]["title"].is_object());
        assert!(result["agentCapabilities"]["sessionCapabilities"]["delete"].is_object());
        assert_eq!(result["agentInfo"]["name"], json!("Barehand"));
        assert!(result["agentInfo"]["version"].is_string());
    }

    #[test]
    fn client_capabilities_are_read_from_initialize() {
        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {"readTextFile": true, "writeTextFile": false},
                "terminal": true,
            }
        });
        let caps = ClientCapabilities::parse(&params);
        assert!(caps.read_text_file);
        assert!(!caps.write_text_file);
        assert!(caps.terminal);
        assert_eq!(ClientCapabilities::parse(&json!({})), ClientCapabilities::default());
    }

    #[test]
    fn prompts_flatten_text_and_embedded_resources() {
        let blocks = json!([
            {"type": "text", "text": "hello"},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "body"}},
            {"type": "resource_link", "name": "notes", "uri": "file:///b.txt"},
            {"type": "image", "data": "AAAA", "mimeType": "image/png"},
            {"type": "audio", "data": "AAAA", "mimeType": "audio/wav"},
            {"type": "image", "data": ""},
        ]);
        let (text, images) = prompt_content(blocks.as_array().unwrap());
        assert_eq!(text, "hello\n\nfile:///a.txt:\nbody\n\nnotes (file:///b.txt)");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0], ("image/png", "AAAA"));
        let (text, images) = prompt_content(&[]);
        assert!(text.is_empty());
        assert!(images.is_empty());
    }

    #[test]
    fn image_prompts_default_to_png_and_keep_the_png_data_url() {
        let blocks = json!([{"type": "image", "data": "iVBORw0KGgo="}]);
        let (text, images) = prompt_content(blocks.as_array().unwrap());
        assert!(text.is_empty());
        assert_eq!(images[0].0, "image/png");
    }

    #[test]
    fn base64_decoding_matches_known_vectors_and_rejects_junk() {
        assert_eq!(base64_decode(""), Some(Vec::new()));
        assert_eq!(base64_decode("Zg=="), Some(b"f".to_vec()));
        assert_eq!(base64_decode("Zm8="), Some(b"fo".to_vec()));
        assert_eq!(base64_decode("Zm9v"), Some(b"foo".to_vec()));
        assert_eq!(base64_decode(" Z m\n9 v "), Some(b"foo".to_vec()));
        assert_eq!(base64_decode("Zm9v!"), None);
        assert_eq!(base64_decode("Zg"), None);
        assert_eq!(base64_decode("="), None);
        assert_eq!(base64_decode("===="), None);
        assert_eq!(base64_decode("A==="), None);
        assert_eq!(base64_decode("AA="), None);
        assert_eq!(base64_decode("Zg==Zg=="), None);
        assert_eq!(base64_decode("Zm8=  \n"), Some(b"fo".to_vec()));
    }

    #[test]
    fn image_mime_types_map_to_file_extensions() {
        assert_eq!(image_extension("image/png"), "png");
        assert_eq!(image_extension("image/jpeg"), "jpg");
        assert_eq!(image_extension("image/jpg"), "jpg");
        assert_eq!(image_extension("image/gif"), "gif");
        assert_eq!(image_extension("image/webp"), "webp");
        assert_eq!(image_extension("application/octet-stream"), "png");
    }

    #[test]
    fn client_titles_are_trimmed_and_capped() {
        assert_eq!(normalize_title("  Hello   world "), Some("Hello world".to_owned()));
        assert_eq!(normalize_title("\n\t "), None);
        assert_eq!(normalize_title(""), None);
        let long = "word ".repeat(40);
        let title = normalize_title(&long).unwrap();
        assert!(title.chars().count() <= 120);
        assert!(title.chars().count() >= 115);
        assert!(!title.ends_with(' '));
    }

    fn meta(id: &str, cwd: &str, title: &str, updated: f64) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            cwd: cwd.into(),
            title: title.into(),
            updated,
            ..SessionMeta::default()
        }
    }

    #[test]
    fn session_list_filters_by_working_folder_and_pages() {
        let work = "C:\\Work\\a";
        let elsewhere = "C:\\Work\\b";
        let mut metas: Vec<SessionMeta> = (0..SESSION_PAGE_SIZE + 3)
            .map(|index| {
                meta(
                    &format!("s{index}"),
                    work,
                    &format!("Session {index}"),
                    100.0 - index as f64,
                )
            })
            .collect();
        metas.push(meta("other", elsewhere, "Other", 50.0));
        let (first, next) = page_sessions(&metas, Some("C:\\Work\\a\\"), None).unwrap();
        assert_eq!(first.len(), SESSION_PAGE_SIZE);
        assert_eq!(first[0]["sessionId"], json!("s0"));
        assert_eq!(first[0]["cwd"], json!(work));
        assert_eq!(first[0]["title"], json!("Session 0"));
        assert!(first[0]["updatedAt"].is_string());
        assert!(next.is_some(), "three more sessions remain");
        let (second, next) = page_sessions(&metas, Some(work), next.as_deref()).unwrap();
        assert_eq!(second.len(), 3);
        assert!(second.iter().all(|session| session["cwd"] == json!(work)));
        assert!(next.is_none());
        // An invalid cursor and a relative folder are rejected.
        assert!(page_sessions(&metas, Some(work), Some("nope")).is_err());
        assert!(page_sessions(&metas, Some("relative"), None).is_err());
        let (all, next) = page_sessions(&metas, None, None).unwrap();
        assert_eq!(all.len(), SESSION_PAGE_SIZE);
        let (rest, next_after) = page_sessions(&metas, None, next.as_deref()).unwrap();
        assert!(next_after.is_none(), "the last page is the end");
        assert!(rest.iter().any(|session| session["sessionId"] == json!("other")));
    }

    #[test]
    fn replay_maps_transcript_messages_to_session_updates() {
        let items = vec![
            json!({"type": "message", "role": "system", "content": [{"type": "input_text", "text": "system"}]}),
            transcript::user_message("hello", &[]),
            transcript::assistant_message("hi there"),
            transcript::developer_note("[BH] turn 1"),
        ];
        let updates = replay_updates(&items);
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0]["sessionUpdate"], json!("user_message_chunk"));
        assert_eq!(updates[0]["content"]["text"], json!("hello"));
        assert_eq!(updates[1]["sessionUpdate"], json!("agent_message_chunk"));
        assert_eq!(updates[1]["content"]["text"], json!("hi there"));
    }

    #[test]
    fn working_folder_comparisons_ignore_case_and_trailing_separators() {
        assert!(paths_match("/a/b", "/a/b/"));
        assert!(paths_match("C:\\Work", "c:\\work\\"));
        assert!(!paths_match("/a/b", "/a/bc"));
    }

    #[test]
    fn stop_reasons_cover_every_turn_status() {
        let base = barehand_agent::TurnOutcome {
            status: TurnStatus::Replied,
            summary: String::new(),
            final_text: "done".into(),
            model_calls: 1,
        };
        let (code, value) = prompt_result(&base);
        assert!(code.is_none());
        assert_eq!(value["stopReason"], json!("end_turn"));
        let interrupted = barehand_agent::TurnOutcome {
            status: TurnStatus::Interrupted,
            ..base.clone()
        };
        assert_eq!(prompt_result(&interrupted).1["stopReason"], json!("cancelled"));
        let refused = barehand_agent::TurnOutcome {
            status: TurnStatus::Refused,
            ..base.clone()
        };
        assert_eq!(prompt_result(&refused).1["stopReason"], json!("refusal"));
        let full = barehand_agent::TurnOutcome {
            status: TurnStatus::ContextFull,
            ..base.clone()
        };
        assert_eq!(prompt_result(&full).1["stopReason"], json!("max_tokens"));
        let failed = barehand_agent::TurnOutcome {
            status: TurnStatus::Error,
            summary: "no route".into(),
            ..base
        };
        let (code, value) = prompt_result(&failed);
        assert_eq!(code, Some(INTERNAL_ERROR));
        assert_eq!(value, json!("no route"));
    }

    #[test]
    fn session_updates_are_json_rpc_notifications() {
        let (writer, buffer) = buffer_writer();
        update(
            &writer,
            "s1",
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}),
        );
        let line = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        let message: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(message["jsonrpc"], json!("2.0"));
        assert_eq!(message["method"], json!("session/update"));
        assert_eq!(message["params"]["sessionId"], json!("s1"));
        assert_eq!(
            message["params"]["update"]["sessionUpdate"],
            json!("agent_message_chunk")
        );
        assert!(message.get("id").is_none());
    }

    // ---- ACP model/effort persistence, replay and startup-failure tests ----

    /// A test connection on the keyless Ollama service, with an explicit model catalogue.
    fn test_connection(id: &str, models: Vec<barehand_core::models::ModelEntry>) -> ResolvedConnection {
        let service = barehand_core::models::SERVICES
            .iter()
            .find(|service| service.id == "ollama")
            .expect("the ollama service");
        ResolvedConnection {
            id: id.to_owned(),
            label: id.to_owned(),
            service,
            config: None,
            base_url: service.default_base.to_owned(),
            style: service.api_style,
            api_key: None,
            key_error: None,
            key_env: None,
            connected: true,
            models,
            default_model: None,
        }
    }

    fn test_model(id: &str, context_window: Option<u32>, efforts: &[&str]) -> barehand_core::models::ModelEntry {
        barehand_core::models::ModelEntry {
            id: id.to_owned(),
            label: id.to_owned(),
            context_window,
            efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
            ..barehand_core::models::ModelEntry::default()
        }
    }

    fn test_runtime(root: &Path, connections: Vec<ResolvedConnection>, choice: Option<ModelChoice>) -> Runtime {
        let (writer, _) = buffer_writer();
        let (_tx, response_rx) = mpsc::channel::<Value>();
        Runtime {
            config: Config::default(),
            connections,
            choice,
            effort: None,
            client_caps: ClientCapabilities::default(),
            engine: None,
            transport: Arc::new(WinHttpTransport::default()),
            store: SessionStore::new(Paths::rooted(root)),
            link: ClientLink {
                writer,
                responses: Arc::new(Mutex::new(response_rx)),
                next_id: Arc::new(AtomicU64::new(0)),
            },
            sessions: BTreeMap::new(),
            cancels: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    fn test_choice(
        connection_index: usize,
        provider: &str,
        model: &str,
        context_window: u32,
        efforts: &[&str],
    ) -> ModelChoice {
        ModelChoice {
            connection_index,
            reference: ModelRef {
                provider: provider.to_owned(),
                model: model.to_owned(),
            },
            model: test_model(model, Some(context_window), efforts),
            known: true,
        }
    }

    #[test]
    fn fitting_an_effort_matches_the_gui_picker_rule() {
        let full: Vec<String> = ["low", "medium", "high", "xhigh", "max"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let basic: Vec<String> = ["low", "high", "max"].iter().map(|s| (*s).to_owned()).collect();
        let with_persistent: Vec<String> = ["low", "high", "max", "persistent"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        // A level the model still offers is kept.
        assert_eq!(fit_effort_choice(Some("high"), &full), Some("high".into()));
        // A level it does not offer moves to the closest level, preferring the higher on a tie.
        assert_eq!(
            fit_effort_choice(Some("medium"), &["low".into(), "high".into()]),
            Some("high".into())
        );
        assert_eq!(fit_effort_choice(Some("xhigh"), &basic), Some("max".into()));
        assert_eq!(fit_effort_choice(Some("xhigh"), &full), Some("xhigh".into()));
        // `none`/`minimal` are not fitting targets while another level exists.
        assert_eq!(
            fit_effort_choice(Some("medium"), &["none".into(), "low".into()]),
            Some("low".into())
        );
        // `persistent` stays while offered and falls back to a fixed level when not.
        assert_eq!(
            fit_effort_choice(Some("persistent"), &with_persistent),
            Some("persistent".into())
        );
        assert_eq!(fit_effort_choice(Some("persistent"), &full), Some("max".into()));
        // No current effort has nothing to fit; an empty list keeps the choice as typed.
        assert_eq!(fit_effort_choice(None, &full), None);
        assert_eq!(fit_effort_choice(Some("xhigh"), &[]), Some("xhigh".into()));
    }

    #[test]
    fn new_session_persists_the_model_and_effort_it_starts_with() {
        let root = test_root("new-session");
        let work = test_root("new-session-cwd");
        let connections = vec![test_connection(
            "ollama",
            vec![test_model("m1", Some(128_000), &["low", "high", "max"])],
        )];
        let choice = test_choice(0, "ollama", "m1", 128_000, &["low", "high", "max"]);
        let mut runtime = test_runtime(&root, connections, Some(choice));
        let (writer, buffer) = buffer_writer();
        runtime.link.writer = writer;
        runtime.handle_request(
            json!({
                "id": "new", "method": "session/new", "params": {"cwd": work, "effort": "max"}
            }),
            None,
        );
        let response: Value = serde_json::from_slice(&buffer.lock().unwrap()).unwrap();
        assert_eq!(response["id"], "new");
        let state = &response["result"];
        let session_id = state["sessionId"].as_str().expect("a session starts");
        let meta = runtime.store.load(session_id).unwrap();
        assert_eq!(meta.title, "ACP session");
        assert_eq!(meta.title_source, TitleSource::Fallback);
        assert_eq!(meta.provider.as_deref(), Some("ollama"));
        assert_eq!(meta.model.as_deref(), Some("m1"));
        assert_eq!(meta.effort.as_deref(), Some("max"), "the requested effort is stored");
        assert!(meta.connection.is_some(), "the connection snapshot is captured");
        assert_eq!(state["configOptions"][0]["currentValue"], json!("ollama/m1"));
        assert_eq!(state["configOptions"][1]["currentValue"], json!("max"));
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }

    #[test]
    fn new_session_rejects_an_unusable_model_or_effort() {
        let root = test_root("new-reject");
        let work = test_root("new-reject-cwd");
        let connections = vec![test_connection(
            "ollama",
            vec![test_model("m1", Some(128_000), &["low", "high"])],
        )];
        let choice = test_choice(0, "ollama", "m1", 128_000, &["low", "high"]);
        let mut runtime = test_runtime(&root, connections, Some(choice));
        // An effort the model does not offer is refused.
        let (code, message) = runtime
            .new_session(&json!({"cwd": work.to_string_lossy(), "effort": "ultra"}))
            .unwrap_err();
        assert_eq!(code, INVALID_PARAMS);
        assert!(message.contains("ultra"), "{message}");
        // A model reference whose connection is unknown is refused.
        let (code, message) = runtime
            .new_session(&json!({"cwd": work.to_string_lossy(), "model": "nowhere/m"}))
            .unwrap_err();
        assert_eq!(code, INVALID_PARAMS);
        assert!(message.contains("nowhere"), "{message}");
        assert!(runtime.store.list().unwrap().is_empty());
        assert!(runtime.sessions.is_empty());
        assert!(runtime.cancels.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }

    #[test]
    fn cancellation_reaches_queued_prompts_without_poisoning_later_requests() {
        let tokens = Mutex::new(BTreeMap::from([("s".to_owned(), CancelToken::new())]));
        let enqueue = || {
            let request = json!({"id":1, "method":"session/prompt", "params":{"sessionId":"s"}});
            let Some(Incoming::Request(_, Some(cancel))) = route_input(request, &tokens) else {
                panic!("missing prompt token")
            };
            cancel
        };
        let first = enqueue();
        let cancel = json!({"method":"session/cancel", "params":{"sessionId":"s"}});
        assert!(route_input(cancel.clone(), &tokens).is_none());
        assert!(first.is_cancelled());
        let second = enqueue();
        assert!(!second.is_cancelled());
        assert!(route_input(cancel, &tokens).is_none());
        assert!(second.is_cancelled());
        assert!(!enqueue().is_cancelled());
    }

    #[test]
    fn rejected_prompt_does_not_store_images_or_replace_the_title() {
        let root = test_root("rejected-prompt");
        let connections = vec![test_connection("ollama", vec![test_model("m1", Some(128_000), &[])])];
        let choice = test_choice(0, "ollama", "m1", 128_000, &[]);
        let mut runtime = test_runtime(&root, connections, Some(choice));
        let id = runtime.new_session(&json!({"cwd": root})).unwrap();
        let files = runtime.store.files(&id).unwrap();
        let before = runtime.store.load(&id).unwrap();
        // The test runtime has no shell, so setup fails before any turn can start.
        let (writer, buffer) = buffer_writer();
        runtime.link.writer = writer;
        runtime.handle_request(
            json!({
                "id": 1,
                "method": "session/prompt",
                "params": {
                    "sessionId": id,
                    "prompt": [{"type": "image", "mimeType": "image/png", "data": "AAAA"}],
                },
            }),
            None,
        );
        let response: Value = serde_json::from_slice(&buffer.lock().unwrap()).unwrap();
        assert_eq!(response["error"]["code"], INTERNAL_ERROR);
        assert!(std::fs::read_dir(files.images()).unwrap().next().is_none());
        assert_eq!(runtime.store.load(&id).unwrap(), before);
        let _ = std::fs::remove_dir_all(root);
    }

    fn stored_session(root: &Path, cwd: &Path, provider: &str, model: &str, effort: &str) -> SessionMeta {
        SessionStore::new(Paths::rooted(root))
            .create_interactive(&cwd.to_string_lossy(), |meta| {
                meta.provider = Some(provider.into());
                meta.model = Some(model.into());
                meta.effort = Some(effort.into());
                Ok(())
            })
            .unwrap()
    }

    #[test]
    fn load_session_restores_the_model_and_effort_from_the_session_metadata() {
        let root = test_root("load");
        let work = test_root("load-cwd");
        let connections = vec![test_connection(
            "ollama",
            vec![
                test_model("m1", Some(128_000), &["low", "high", "max"]),
                test_model("m2", Some(256_000), &["low", "medium", "high"]),
            ],
        )];
        let default_choice = test_choice(0, "ollama", "m1", 128_000, &["low", "high", "max"]);
        // Write a stored session whose metadata names m2 at `medium`, as the picker would.
        let meta = stored_session(&root, &work, "ollama", "m2", "medium");

        let mut runtime = test_runtime(&root, connections, Some(default_choice));
        let params = json!({"sessionId": meta.id, "cwd": work.to_string_lossy()});
        let (session_id, updates) = runtime.load_session(&params, false).expect("the session loads");
        assert_eq!(session_id, meta.id);
        assert!(updates.is_empty());
        let state = runtime.session_state(&session_id);
        assert_eq!(
            state["configOptions"][0]["currentValue"],
            json!("ollama/m2"),
            "the session runs the stored model, not the process default"
        );
        assert_eq!(state["configOptions"][1]["currentValue"], json!("medium"));
        let loaded = runtime.sessions.get(&session_id).unwrap();
        assert_eq!(loaded.choice.as_ref().unwrap().reference.model, "m2");
        assert_eq!(loaded.effort.as_deref(), Some("medium"));
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }

    #[test]
    fn load_session_falls_back_to_the_default_when_the_stored_model_is_gone() {
        let root = test_root("load-gone");
        let work = test_root("load-gone-cwd");
        let connections = vec![test_connection(
            "ollama",
            vec![test_model("m1", Some(128_000), &["low", "high"])],
        )];
        let default_choice = test_choice(0, "ollama", "m1", 128_000, &["low", "high"]);
        let meta = stored_session(&root, &work, "removed-connection", "gone-model", "high");
        let mut runtime = test_runtime(&root, connections, Some(default_choice));
        let params = json!({"sessionId": meta.id, "cwd": work.to_string_lossy()});
        let (session_id, _) = runtime.load_session(&params, false).expect("the session loads");
        let state = runtime.session_state(&session_id);
        assert_eq!(state["configOptions"][0]["currentValue"], json!("ollama/m1"));
        assert_eq!(state["configOptions"][1]["currentValue"], json!("high"));
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }

    #[test]
    fn load_session_fits_a_stored_effort_the_model_no_longer_offers() {
        let root = test_root("load-stale-effort");
        let work = test_root("load-stale-effort-cwd");
        let connections = vec![test_connection(
            "ollama",
            vec![test_model("m1", Some(128_000), &["low", "high"])],
        )];
        let default_choice = test_choice(0, "ollama", "m1", 128_000, &["low", "high"]);
        // A session stored with a level the model no longer offers, as an earlier catalogue or
        // another client could have left it.
        let meta = stored_session(&root, &work, "ollama", "m1", "xhigh");

        let mut runtime = test_runtime(&root, connections, Some(default_choice));
        let params = json!({"sessionId": meta.id, "cwd": work.to_string_lossy()});
        let (session_id, _) = runtime.load_session(&params, false).expect("the session loads");
        // The picker cannot show a level the model does not offer, so the turn must not run one
        // either: the stored level is fitted to the model, as a model switch does.
        assert_eq!(
            runtime.sessions.get(&session_id).unwrap().effort.as_deref(),
            Some("high")
        );
        assert_eq!(runtime.effective_effort(&session_id, None).as_deref(), Some("high"));
        assert_eq!(
            runtime.session_state(&session_id)["configOptions"][1]["currentValue"],
            json!("high")
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }

    #[test]
    fn switching_models_keeps_or_fits_the_effort_and_writes_session_json() {
        let root = test_root("switch");
        let work = test_root("switch-cwd");
        let connections = vec![test_connection(
            "ollama",
            vec![
                test_model("m1", Some(128_000), &["low", "medium", "high", "xhigh", "max"]),
                test_model("m2", Some(256_000), &["low", "medium"]),
                test_model("m3", Some(64_000), &[]),
            ],
        )];
        let default_choice = test_choice(0, "ollama", "m1", 128_000, &["low", "medium", "high", "xhigh", "max"]);
        let mut runtime = test_runtime(&root, connections, Some(default_choice));
        let session_id = runtime
            .new_session(&json!({"cwd": work.to_string_lossy(), "effort": "high"}))
            .unwrap();

        // Switch to a model that does not offer `high`: the effort is fitted to `medium`.
        runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "model", "value": "ollama/m2"}))
            .expect("the model switches");
        let meta = runtime.store.load(&session_id).unwrap();
        assert_eq!(meta.provider.as_deref(), Some("ollama"));
        assert_eq!(meta.model.as_deref(), Some("m2"));
        assert_eq!(meta.effort.as_deref(), Some("medium"), "the effort was fitted on disk");
        assert_eq!(
            runtime.sessions.get(&session_id).unwrap().effort.as_deref(),
            Some("medium")
        );

        // Back to the original model: `medium` is offered by m1 and stays.
        runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "model", "value": "ollama/m1"}))
            .expect("the model switches back");
        let meta = runtime.store.load(&session_id).unwrap();
        assert_eq!(meta.model.as_deref(), Some("m1"));
        assert_eq!(meta.effort.as_deref(), Some("medium"));

        // Choose an explicit level, then switch to a model with no effort levels: an empty offered
        // list keeps the chosen level as typed, as the shared fit rule does, while the editor's
        // select shows `default` because the model has no picker.
        runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "effort", "value": "xhigh"}))
            .expect("the effort is chosen");
        assert_eq!(
            runtime.store.load(&session_id).unwrap().effort.as_deref(),
            Some("xhigh")
        );
        runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "model", "value": "ollama/m3"}))
            .expect("the model switches to one without effort levels");
        let meta = runtime.store.load(&session_id).unwrap();
        assert_eq!(
            meta.effort.as_deref(),
            Some("xhigh"),
            "an empty level list keeps the choice"
        );
        assert_eq!(
            runtime.session_state(&session_id)["configOptions"][1]["currentValue"],
            json!("default")
        );

        // A model without a context window is refused and the session stays unchanged.
        runtime.connections[0]
            .models
            .push(test_model("no-window", None, &["low"]));
        let error = runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "model", "value": "ollama/no-window"}))
            .unwrap_err();
        assert_eq!(error.0, INVALID_PARAMS);
        assert!(error.1.contains("context window"), "{}", error.1);
        assert_eq!(runtime.store.load(&session_id).unwrap().model.as_deref(), Some("m3"));

        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }

    #[test]
    fn an_effort_choice_must_be_offered_by_the_current_model() {
        let root = test_root("effort-valid");
        let work = test_root("effort-valid-cwd");
        let connections = vec![test_connection(
            "ollama",
            vec![test_model("m1", Some(128_000), &["low", "high"])],
        )];
        let default_choice = test_choice(0, "ollama", "m1", 128_000, &["low", "high"]);
        let mut runtime = test_runtime(&root, connections, Some(default_choice));
        let session_id = runtime.new_session(&json!({"cwd": work.to_string_lossy()})).unwrap();
        let error = runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "effort", "value": "xhigh"}))
            .unwrap_err();
        assert_eq!(error.0, INVALID_PARAMS);
        runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "effort", "value": "high"}))
            .unwrap();
        assert_eq!(runtime.store.load(&session_id).unwrap().effort.as_deref(), Some("high"));
        runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "effort", "value": "default"}))
            .unwrap();
        assert_eq!(runtime.store.load(&session_id).unwrap().effort, None);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }

    #[cfg(windows)]
    #[test]
    fn failed_config_save_keeps_the_live_choice_and_sends_no_update() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = test_root("config-save-failed");
        let connections = vec![test_connection(
            "ollama",
            vec![
                test_model("m1", Some(128_000), &["low", "high"]),
                test_model("m2", Some(128_000), &["low"]),
            ],
        )];
        let choice = test_choice(0, "ollama", "m1", 128_000, &["low", "high"]);
        let mut runtime = test_runtime(&root, connections, Some(choice));
        let id = runtime.new_session(&json!({"cwd": root, "effort": "high"})).unwrap();
        let before = runtime.session_state(&id);
        let (writer, buffer) = buffer_writer();
        runtime.link.writer = writer;
        // Permit loading session.json but deny replacement by the atomic save.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(runtime.store.files(&id).unwrap().meta())
            .unwrap();
        for (option, value) in [("model", "ollama/m2"), ("effort", "low")] {
            let error = runtime
                .set_config_option(&json!({"sessionId": id, "configId": option, "value": value}))
                .unwrap_err();
            assert_eq!(error.0, INTERNAL_ERROR);
            assert_eq!(runtime.session_state(&id), before);
            assert!(buffer.lock().unwrap().is_empty());
        }
        drop(lock);
        let result = runtime
            .set_config_option(&json!({"sessionId": id, "configId": "model", "value": "ollama/m2"}))
            .unwrap();
        let notification: Value = serde_json::from_slice(&buffer.lock().unwrap()).unwrap();
        assert_eq!(
            notification["params"]["update"]["sessionUpdate"],
            "config_option_update"
        );
        assert_eq!(
            notification["params"]["update"]["configOptions"],
            result["configOptions"]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn replay_sends_user_images_as_acp_image_content_and_skips_empty_text() {
        let items = vec![
            transcript::user_message(
                "look at this",
                &[("data:image/png;base64,AAAA".to_owned(), "auto".to_owned())],
            ),
            // A purely visual message has no text but must still produce its image chunk.
            transcript::user_message("", &[("data:image/jpeg;base64,BBBB".to_owned(), "auto".to_owned())]),
            transcript::assistant_message("I see it"),
        ];
        let updates = replay_updates(&items);
        assert_eq!(updates.len(), 4, "text, image, image and assistant text");
        assert_eq!(updates[0]["content"]["type"], json!("text"));
        assert_eq!(updates[0]["content"]["text"], json!("look at this"));
        assert_eq!(updates[1]["sessionUpdate"], json!("user_message_chunk"));
        assert_eq!(updates[1]["content"]["type"], json!("image"));
        assert_eq!(updates[1]["content"]["mimeType"], json!("image/png"));
        assert_eq!(updates[1]["content"]["data"], json!("AAAA"));
        assert_eq!(updates[2]["sessionUpdate"], json!("user_message_chunk"));
        assert_eq!(updates[2]["content"]["type"], json!("image"));
        assert_eq!(updates[2]["content"]["mimeType"], json!("image/jpeg"));
        assert_eq!(updates[2]["content"]["data"], json!("BBBB"));
        assert_eq!(updates[3]["sessionUpdate"], json!("agent_message_chunk"));
        let text_chunks = updates
            .iter()
            .filter(|update| update["content"]["type"] == json!("text"))
            .count();
        assert_eq!(
            text_chunks, 2,
            "no empty text chunk was sent for the image-only message"
        );
        // A non-data URI (a local path) is skipped rather than sent as broken base64.
        let local = transcript::user_message("see", &[("C:/work/images/a.png".to_owned(), "auto".to_owned())]);
        let updates = replay_updates(&[local]);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["content"]["type"], json!("text"));
    }

    #[test]
    fn a_startup_failure_reports_one_short_line_on_stdout_before_the_exit_code() {
        let root = test_root("startup-failure");
        let paths = Paths::rooted(&root);
        let config = Config::default();
        let mut lines: Vec<String> = Vec::new();
        let code = run_reporting(
            &config,
            &paths,
            Some("no-such-connection/model".to_owned()),
            None,
            &mut |line| lines.push(line.to_owned()),
        );
        assert_eq!(code, crate::delegate::EXIT_CONFIG);
        assert_eq!(lines.len(), 1, "exactly one diagnostic line");
        assert!(lines[0].contains("no-such-connection/model"), "{}", lines[0]);
        assert!(lines[0].starts_with("barehand: "), "{}", lines[0]);
        assert!(lines[0].ends_with('\n'));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn load_without_mcp_servers_keeps_the_sessions_cached_tools_and_never_probes() {
        // `session/load` without `mcpServers` keeps whatever the live session already offered, and
        // without a live session starts with none: no server probing is triggered.
        let root = test_root("mcp-load");
        let work = test_root("mcp-load-cwd");
        let connections = vec![test_connection(
            "ollama",
            vec![test_model("m1", Some(128_000), &["low", "high"])],
        )];
        let default_choice = test_choice(0, "ollama", "m1", 128_000, &["low", "high"]);
        let mut runtime = test_runtime(&root, connections, Some(default_choice));
        // A session already open in this process with MCP tools cached by its `session/new`.
        let id = runtime.new_session(&json!({"cwd": work})).unwrap();
        runtime.sessions.get_mut(&id).unwrap().mcp = Arc::new(SessionMcp {
            tools: vec![ToolSpec {
                name: "mcp_mock_echo".into(),
                description: "Echo".into(),
                parameters: json!({"type": "object"}),
            }],
            lookup: BTreeMap::from([("mcp_mock_echo".to_owned(), (0usize, "echo".to_owned()))]),
            servers: Vec::new(),
        });
        let params = json!({"sessionId": id, "cwd": work, "mcpServers": []});
        let (session_id, _) = runtime.load_session(&params, false).expect("the session loads");
        let loaded = runtime.sessions.get(&session_id).unwrap();
        assert_eq!(loaded.mcp.tools.len(), 1, "the cached MCP tools are restored");
        assert_eq!(loaded.mcp.tools[0].name, "mcp_mock_echo");
        let token = runtime.cancels.lock().unwrap()[&session_id].clone();
        runtime.close_session(&session_id);
        assert!(token.is_cancelled());
        assert!(runtime.cancels.lock().unwrap().is_empty());
        runtime.load_session(&params, false).unwrap();
        assert!(runtime.sessions[&session_id].mcp.tools.is_empty());
        assert!(!runtime.cancels.lock().unwrap()[&session_id].is_cancelled());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }

    #[test]
    fn a_terminal_cleans_up_when_the_turn_is_cancelled() {
        cancelled_terminal(false);
        cancelled_terminal(true);
    }

    fn cancelled_terminal(late_id: bool) {
        let (writer, seen) = buffer_writer();
        let (reply, responses) = mpsc::channel();
        let link = ClientLink {
            writer,
            responses: Arc::new(Mutex::new(responses)),
            next_id: Arc::new(AtomicU64::new(0)),
        };
        let cancel = CancelToken::new();
        let cancel_in_thread = cancel.clone();
        let responder = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let mut processed = 0usize;
            let mut methods = Vec::new();
            loop {
                let text = String::from_utf8_lossy(&seen.lock().unwrap()).to_string();
                let lines: Vec<String> = text.lines().map(str::to_owned).collect();
                for line in lines.iter().skip(processed) {
                    let Ok(request) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    methods.push(method.clone());
                    match method.as_str() {
                        "terminal/create" => {
                            if late_id {
                                cancel_in_thread.cancel();
                                std::thread::sleep(Duration::from_millis(125));
                            }
                            reply
                                .send(json!({"jsonrpc": "2.0", "id": request["id"], "result": {"terminalId": "t1"}}))
                                .unwrap();
                            cancel_in_thread.cancel();
                        }
                        "terminal/wait_for_exit" => {}
                        "terminal/kill" | "terminal/release" => {
                            reply
                                .send(json!({"jsonrpc": "2.0", "id": request["id"], "result": {}}))
                                .unwrap();
                        }
                        _ => {}
                    }
                    if method == "terminal/release" {
                        return methods;
                    }
                }
                processed = lines.len();
                if started.elapsed() > std::time::Duration::from_secs(2) {
                    return methods;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let result = client_terminal(&link, &cancel, "s1", &json!({"command": "echo", "args": ["hi"]}));
        let methods = responder.join().unwrap();
        assert!(result.contains("the turn was cancelled"), "{result}");
        if late_id {
            assert_eq!(methods, ["terminal/create", "terminal/kill", "terminal/release"]);
        }
        assert!(methods.iter().any(|m| m == "terminal/kill"), "{methods:?}");
        assert!(methods.iter().any(|m| m == "terminal/release"), "{methods:?}");
    }

    #[test]
    fn permission_refusal_blocks_this_call_only_and_keeps_failed_status() {
        let (writer, buffer) = buffer_writer();
        let (reply, responses) = mpsc::channel();
        let link = ClientLink {
            writer,
            responses: Arc::new(Mutex::new(responses)),
            next_id: Arc::new(AtomicU64::new(0)),
        };
        let permissions = Arc::new(Mutex::new(Permissions::default()));
        let cancel = CancelToken::new();
        let answer = |option: &str| json!({"jsonrpc": "2.0", "id": 0, "result": {"outcome": {"outcome": "selected", "optionId": option}}});
        let mut reject_once = answer("reject_once");
        reject_once["id"] = json!(1);
        reply.send(reject_once).unwrap();

        emit_event(
            &link,
            "s1",
            None,
            AgentEvent::ToolCall {
                started_at: std::time::Instant::now(),
                id: "call-1".into(),
                name: "write_file".into(),
                arguments: "{}".into(),
                args: json!({"command": "same"}),
            },
            &cancel,
            &permissions,
        );
        assert!(permissions.lock().unwrap().current_denied);
        emit_event(
            &link,
            "s1",
            None,
            AgentEvent::ToolOutput {
                replace_from: None,
                id: "call-1".into(),
                text: "must not appear".into(),
            },
            &cancel,
            &permissions,
        );
        emit_event(
            &link,
            "s1",
            None,
            AgentEvent::ToolEnd {
                sleep_end: None,
                id: "call-1".into(),
                name: "write_file".into(),
                exit_code: None,
                killed: false,
                cancelled: false,
                duration_s: 0.0,
                chars: 0,
                output_path: None,
                result: "must not overwrite failed".into(),
            },
            &cancel,
            &permissions,
        );

        let mut allow_once = answer("allow_once");
        allow_once["id"] = json!(2);
        reply.send(allow_once).unwrap();
        emit_event(
            &link,
            "s1",
            None,
            AgentEvent::ToolCall {
                started_at: std::time::Instant::now(),
                id: "call-2".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                args: json!({"command": "same"}),
            },
            &cancel,
            &permissions,
        );
        assert!(
            !permissions.lock().unwrap().current_denied,
            "reject_once must not deny a later identical call"
        );

        let raw = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        let messages: Vec<Value> = raw.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(
            messages.len(),
            6,
            "no tool output/end updates after refusal: {messages:?}"
        );
        assert_eq!(messages[1]["method"], "session/request_permission");
        assert_eq!(messages[1]["params"]["toolCall"]["toolCallId"], "call-1");
        assert_eq!(messages[2]["params"]["update"]["status"], "failed");
        assert_eq!(messages[4]["params"]["toolCall"]["toolCallId"], "call-2");
        assert_eq!(messages[5]["params"]["update"]["status"], "in_progress");
    }

    #[test]
    fn closing_a_session_request_cancels_its_running_turn() {
        let root = test_root("close-cancels");
        let work = test_root("close-cancels-cwd");
        let connections = vec![test_connection("ollama", vec![test_model("m1", Some(128_000), &[])])];
        let choice = test_choice(0, "ollama", "m1", 128_000, &[]);
        let mut runtime = test_runtime(&root, connections, Some(choice));
        let id = runtime.new_session(&json!({"cwd": work})).unwrap();
        let running = runtime.cancels.lock().unwrap()[&id].clone();
        assert!(!running.is_cancelled());

        let close = json!({"jsonrpc": "2.0", "id": "c1", "method": "session/close", "params": {"sessionId": id}});
        let incoming = route_input(close, &runtime.cancels).expect("close request is queued");
        assert!(matches!(incoming, Incoming::Request(ref m, _) if m["id"] == "c1"));
        assert!(running.is_cancelled(), "close cancels the running prompt on arrival");

        runtime.handle_request(
            json!({"jsonrpc": "2.0", "id": "c1", "method": "session/close", "params": {"sessionId": id}}),
            None,
        );
        assert!(runtime.sessions.is_empty());
        assert!(runtime.cancels.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }

    #[test]
    fn load_session_uses_stored_model_without_a_process_default() {
        let root = test_root("load-no-default");
        let work = test_root("load-no-default-cwd");
        let connections = vec![test_connection(
            "ollama",
            vec![test_model("m1", Some(128_000), &["low", "high"])],
        )];
        let meta = stored_session(&root, &work, "ollama", "m1", "high");
        let params = json!({"sessionId": meta.id, "cwd": work.to_string_lossy()});

        let mut runtime = test_runtime(&root, connections, None);
        let (session_id, _) = runtime.load_session(&params, false).expect("stored model is usable");
        assert_eq!(
            runtime.session_state(&session_id)["configOptions"][0]["currentValue"],
            "ollama/m1"
        );
        assert_eq!(
            runtime.session_state(&session_id)["configOptions"][1]["currentValue"],
            "high"
        );

        let mut no_model = test_runtime(&root, Vec::new(), None);
        let (code, _) = no_model.load_session(&params, false).unwrap_err();
        assert_eq!(code, INTERNAL_ERROR);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }
}
