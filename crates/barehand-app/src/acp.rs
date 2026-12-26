//! The `barehand --acp` agent: the Agent Client Protocol over stdin and stdout.
//!
//! ACP is JSON-RPC 2.0 with one message per line. This module owns no GUI and no approval UI: a
//! client (an editor) sends `initialize`, `session/new` and `session/prompt`, and the agent streams
//! `session/update` notifications, asks for tool permission with `session/request_permission` and
//! answers the prompt with a stop reason. Stdout carries protocol messages only; diagnostics go to
//! stderr.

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
use barehand_core::models::ModelRef;
use barehand_core::paths::Paths;
use barehand_core::session::{SessionMeta, SessionStore, store_image, title_from_message};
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

type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

/// A tool served by a session's MCP servers, or by the client's own filesystem and terminals.
type McpHandler = Arc<dyn Fn(&str, &Value) -> String + Send + Sync>;

/// One live ACP session: its working folder and transcript.
#[derive(Debug, Clone)]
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
struct SessionMcp {
    /// The tool specs appended to the shell tool for every turn of this session.
    tools: Vec<ToolSpec>,
    /// Exposed tool name → (index into `servers`, the server's own tool name).
    lookup: BTreeMap<String, (usize, String)>,
    /// The server name and configuration to reopen for a call.
    servers: Arc<Vec<(String, McpServerConfig)>>,
}

impl Default for SessionMcp {
    fn default() -> Self {
        Self {
            tools: Vec::new(),
            lookup: BTreeMap::new(),
            servers: Arc::new(Vec::new()),
        }
    }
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
    denied_commands: HashSet<String>,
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
    writer: Writer,
    sessions: BTreeMap<String, Session>,
    /// The MCP worker thread each session owns, keyed like `sessions`.
    mcp: BTreeMap<String, Arc<SessionMcp>>,
    cancels: Arc<Mutex<BTreeMap<String, CancelToken>>>,
    responses: Arc<Mutex<Receiver<Value>>>,
    next_request_id: Arc<AtomicU64>,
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
    if let Some(text) = model.as_deref()
        && resolve_choice(config, &connections, Some(text)).is_none()
    {
        report(&format!(
            "barehand: `{text}` is not a usable model; run `barehand -h` for the local model list\n"
        ));
        return crate::delegate::EXIT_CONFIG;
    }
    let choice = resolve_choice(config, &connections, model.as_deref());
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
        writer,
        sessions: BTreeMap::new(),
        mcp: BTreeMap::new(),
        cancels,
        responses: Arc::new(Mutex::new(response_rx)),
        next_request_id: Arc::new(AtomicU64::new(0)),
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
        Some(text) => ModelRef::parse(text.trim()).and_then(|reference| resolve_model(connections, &reference).ok()),
        None => default_model(connections, config),
    }
}

enum Incoming {
    Request(Value),
    Eof,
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
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // A response to a request this agent made (a permission answer).
            if message.get("id").is_some() && responses.send(message).is_err() {
                break;
            }
            continue;
        };
        if message.get("id").is_none() {
            if method == "session/cancel"
                && let Some(session_id) = message
                    .get("params")
                    .and_then(|params| params.get("sessionId"))
                    .and_then(Value::as_str)
                && let Ok(map) = cancels.lock()
                && let Some(token) = map.get(session_id)
            {
                token.cancel();
            }
            continue;
        }
        if requests.send(Incoming::Request(message)).is_err() {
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
            let message = match requests.recv() {
                Ok(Incoming::Request(message)) => message,
                Ok(Incoming::Eof) | Err(_) => return crate::delegate::EXIT_OK,
            };
            self.handle_request(message);
        }
    }

    fn handle_request(&mut self, message: Value) {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = message.get("method").and_then(Value::as_str).map(str::to_owned) else {
            self.error(id, INVALID_REQUEST, "the message has no method");
            return;
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match method.as_str() {
            "initialize" => {
                self.client_caps = ClientCapabilities::parse(&params);
                self.ok(id, initialize_result());
            }
            "authenticate" => self.ok(id, json!({})),
            "session/new" => match self.new_session(&params) {
                Ok(session_id) => {
                    let state = self.session_state(&session_id);
                    self.ok(id, state)
                }
                Err((code, message)) => self.error(id, code, &message),
            },
            "session/set_mode" => match self.set_mode(&params) {
                Ok(result) => self.ok(id, result),
                Err((code, message)) => self.error(id, code, &message),
            },
            "session/set_config_option" => match self.set_config_option(&params) {
                Ok(result) => self.ok(id, result),
                Err((code, message)) => self.error(id, code, &message),
            },
            "session/list" => match list_sessions(self.store(), &params) {
                Ok((sessions, next)) => {
                    let mut result = json!({"sessions": sessions});
                    if let Some(next) = next {
                        result["nextCursor"] = json!(next);
                    }
                    self.ok(id, result);
                }
                Err((code, message)) => self.error(id, code, &message),
            },
            "session/resume" => match self.load_session(&params, false) {
                Ok((session_id, _)) => {
                    let state = self.session_state(&session_id);
                    self.ok(id, state)
                }
                Err((code, message)) => self.error(id, code, &message),
            },
            "session/load" => match self.load_session(&params, true) {
                Ok((session_id, replayed)) => {
                    for payload in replayed {
                        update(&self.writer, &session_id, payload);
                    }
                    let state = self.session_state(&session_id);
                    self.ok(id, state);
                }
                Err((code, message)) => self.error(id, code, &message),
            },
            "session/close" => {
                let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
                    self.error(id, INVALID_PARAMS, "session/close needs a `sessionId`");
                    return;
                };
                self.close_session(session_id);
                self.ok(id, json!({}));
            }
            "session/set_title" => match self.rename_session(&params) {
                Ok((title, active)) => {
                    if let Some(session_id) = active {
                        update(
                            &self.writer,
                            &session_id,
                            json!({"sessionUpdate": "session_info_update", "title": title}),
                        );
                    }
                    self.ok(id, json!({"title": title}));
                }
                Err((code, message)) => self.error(id, code, &message),
            },
            "session/delete" => match self.delete_session(&params) {
                Ok(()) => self.ok(id, json!({})),
                Err((code, message)) => self.error(id, code, &message),
            },
            "session/prompt" => self.handle_prompt(id, &params),
            other => self.error(
                id,
                METHOD_NOT_FOUND,
                &format!("`{other}` is not supported by this agent"),
            ),
        }
    }

    fn new_session(&mut self, params: &Value) -> Result<String, (i64, String)> {
        let Some(cwd) = params.get("cwd").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "session/new needs a working directory `cwd`".into()));
        };
        let cwd = PathBuf::from(cwd);
        if !cwd.is_absolute() {
            return Err((INVALID_PARAMS, "`cwd` must be an absolute path".into()));
        }
        if !cwd.is_dir() {
            return Err((INVALID_PARAMS, format!("`cwd` does not exist: {}", cwd.display())));
        }
        // The model a new session runs: the request's `model`, else the process default.
        let choice = match params
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            Some(text) => match resolve_request_choice(&self.connections, text) {
                Ok(choice) => Some(choice),
                Err((code, message)) => return Err((code, message)),
            },
            None => self.choice.clone(),
        };
        let Some(choice) = choice else {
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
            .ok_or((INTERNAL_ERROR, "the selected model is no longer available".to_owned()))?;
        let offered = self.efforts_for(&choice);
        if let Some(effort) = requested_effort
            && !offered.iter().any(|option| option == effort)
        {
            return Err((
                INVALID_PARAMS,
                format!("unknown effort `{effort}`; choose one of the model's levels"),
            ));
        }
        let effort = requested_effort
            .map(str::to_owned)
            .or_else(|| connection_default_effort(connection, &choice.reference.model))
            .or_else(|| self.effort.clone())
            .or_else(|| self.config.default_effort.clone())
            .and_then(|value| fit_effort_local(Some(&value), &offered));
        let store = self.store.clone();
        let mut meta = store
            .create(&cwd.to_string_lossy())
            .map_err(|error| (INTERNAL_ERROR, format!("the session could not be created: {error}")))?;
        meta.title = "ACP session".into();
        meta.title_auto = true;
        meta.provider = Some(choice.reference.provider.clone());
        meta.model = Some(choice.reference.model.clone());
        meta.effort = effort.clone();
        capture_connection(&mut meta, connection);
        store
            .save_meta(&meta)
            .map_err(|error| (INTERNAL_ERROR, format!("the session could not be saved: {error}")))?;
        let files = store
            .files(&meta.id)
            .map_err(|error| (INTERNAL_ERROR, format!("the session folder is missing: {error}")))?;
        let session_id = meta.id.clone();
        let mcp = start_mcp(params);
        if !mcp.tools.is_empty() {
            eprintln!("barehand: session {session_id} offers {} MCP tool(s)", mcp.tools.len());
        }
        self.open_session(Session {
            id: session_id.clone(),
            cwd,
            transcript: files.transcript(),
            choice: Some(choice),
            effort,
            mcp,
        });
        Ok(session_id)
    }

    /// The model a session runs: its own config-option choice, else the process default.
    fn session_choice(&self, session_id: &str) -> Option<ModelChoice> {
        self.sessions
            .get(session_id)
            .and_then(|session| session.choice.clone())
            .or_else(|| self.choice.clone())
    }

    /// Every connected model as `(reference, label)`, for the `model` config option.
    fn available_models(&self) -> Vec<(String, String)> {
        available_models(&self.connections)
    }

    /// The session's `model` and `effort` select options.
    fn config_options_for(&self, session_id: &str) -> Value {
        let models = self.available_models();
        let choice = self.session_choice(session_id);
        let current_model = choice
            .as_ref()
            .map(|choice| format!("{}/{}", choice.reference.provider, choice.reference.model))
            .unwrap_or_default();
        let efforts = choice
            .as_ref()
            .map(|choice| self.efforts_for(choice))
            .unwrap_or_default();
        // The editor's current value is the level actually in effect, but only when the model
        // offers it as a choice; an effort a model with no picker carries over shows `default`.
        let current_effort = self
            .effective_effort(session_id, choice.as_ref())
            .filter(|effort| efforts.iter().any(|option| option == effort));
        config_options(&models, &current_model, &efforts, current_effort.as_deref())
    }

    /// The effort levels a model offers on its connection, exactly as the GUI picker lists them:
    /// the catalogue's list with `persistent` appended when the connection offers it. An empty
    /// list means the model has no effort picker.
    fn efforts_for(&self, choice: &ModelChoice) -> Vec<String> {
        let connection = self.connections.get(choice.connection_index);
        barehand_core::models::efforts_for_model(
            connection.map_or(barehand_core::models::ApiStyle::Responses, |connection| {
                connection.style
            }),
            &choice.model.efforts,
        )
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
        connection_default_effort(connection, &choice.reference.model)
            .or_else(|| self.effort.clone())
            .or_else(|| self.config.default_effort.clone())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    /// The `session/new`, `session/resume` and `session/load` result: id, modes and config options.
    fn session_state(&self, session_id: &str) -> Value {
        json!({
            "sessionId": session_id,
            "modes": modes_json(),
            "configOptions": self.config_options_for(session_id),
        })
    }

    /// `session/set_mode`: Barehand has one mode, `agent`.
    fn set_mode(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or((INVALID_PARAMS, "session/set_mode needs a `sessionId`".to_owned()))?;
        if !self.sessions.contains_key(session_id) {
            return Err((INVALID_PARAMS, format!("unknown session `{session_id}`")));
        }
        let mode = params
            .get("modeId")
            .and_then(Value::as_str)
            .ok_or((INVALID_PARAMS, "session/set_mode needs a `modeId`".to_owned()))?;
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
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or((
                INVALID_PARAMS,
                "session/set_config_option needs a `sessionId`".to_owned(),
            ))?
            .to_owned();
        let config_id = params.get("configId").and_then(Value::as_str).ok_or((
            INVALID_PARAMS,
            "session/set_config_option needs a `configId`".to_owned(),
        ))?;
        if !matches!(config_id, "model" | "effort") {
            return Err((
                INVALID_PARAMS,
                format!("unknown config option `{config_id}`; the options are `model` and `effort`"),
            ));
        }
        let value = params
            .get("value")
            .and_then(Value::as_str)
            .ok_or((
                INVALID_PARAMS,
                "session/set_config_option needs a string `value`".to_owned(),
            ))?
            .to_owned();
        let session = self
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or((INVALID_PARAMS, format!("unknown session `{session_id}`")))?;
        let previous = self.session_choice(&session_id);
        let mut meta = self
            .store()
            .load(&session_id)
            .map_err(|_| (RESOURCE_NOT_FOUND, format!("unknown session `{session_id}`")))?;
        if config_id == "model" {
            let choice = resolve_request_choice(&self.connections, &value)?;
            let connection = self
                .connections
                .get(choice.connection_index)
                .ok_or((INVALID_PARAMS, "the selected model is no longer available".to_owned()))?;
            // The effort the session had is fitted to the new model's levels; a session with no
            // explicit effort keeps following its connection/config defaults.
            let offered = self.efforts_for(&choice);
            meta.provider = Some(choice.reference.provider.clone());
            meta.model = Some(choice.reference.model.clone());
            meta.effort = match session.effort.as_deref() {
                Some(effort) => fit_effort_local(Some(effort), &offered),
                None => None,
            };
            // Picking a model again takes a fresh snapshot of the connection's settings.
            meta.connection = None;
            capture_connection(&mut meta, connection);
            self.store()
                .save_meta(&meta)
                .map_err(|error| (INTERNAL_ERROR, format!("the model could not be saved: {error}")))?;
            if let Some(slot) = self.sessions.get_mut(&session_id) {
                slot.choice = Some(choice);
                slot.effort = meta.effort.clone();
            }
            self.emit_config_update(&session_id);
            return Ok(json!({"configOptions": self.config_options_for(&session_id)}));
        }
        let offered = previous
            .as_ref()
            .map(|choice| self.efforts_for(choice))
            .unwrap_or_default();
        if value != "default" && !offered.iter().any(|effort| effort == &value) {
            return Err((
                INVALID_PARAMS,
                format!("unknown effort `{value}`; choose default or one of the model's levels"),
            ));
        }
        let effort = (value != "default").then_some(value);
        meta.effort = effort.clone();
        self.store()
            .save_meta(&meta)
            .map_err(|error| (INTERNAL_ERROR, format!("the effort could not be saved: {error}")))?;
        if let Some(slot) = self.sessions.get_mut(&session_id) {
            slot.effort = effort;
        }
        self.emit_config_update(&session_id);
        Ok(json!({"configOptions": self.config_options_for(&session_id)}))
    }

    /// Tell the client its select values changed, so an editor that opened the session before the
    /// change keeps showing the model and effort actually in effect.
    fn emit_config_update(&self, session_id: &str) {
        update(
            &self.writer,
            session_id,
            json!({"sessionUpdate": "config_option_update", "configOptions": self.config_options_for(session_id)}),
        );
    }

    fn handle_prompt(&mut self, id: Value, params: &Value) {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str).map(str::to_owned) else {
            self.error(id, INVALID_PARAMS, "session/prompt needs a `sessionId`");
            return;
        };
        let Some(session) = self.sessions.get(&session_id).cloned() else {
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
        let user_images = self.store_prompt_images(&session, &images);
        let cancel = self
            .cancels
            .lock()
            .ok()
            .and_then(|cancels| cancels.get(&session_id).cloned())
            .unwrap_or_default();
        let Some(choice) = self.session_choice(&session_id) else {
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
        let effort = self.effective_effort(&session_id, Some(&choice));
        // As the GUI does when a message is sent, record the model and effort this turn runs and
        // pin the connection snapshot when the conversation has none, so a later connection edit
        // only affects conversations started afterwards.
        let meta_connection = match self.store().load(&session_id) {
            Ok(mut meta) => {
                meta.provider = Some(choice.reference.provider.clone());
                meta.model = Some(choice.reference.model.clone());
                meta.effort = effort.clone();
                capture_connection(&mut meta, connection);
                if let Err(error) = self.store().save_meta(&meta) {
                    eprintln!("barehand: the session metadata could not be saved: {error}");
                }
                meta.connection
            }
            Err(error) => {
                eprintln!("barehand: the session metadata could not be read: {error}");
                None
            }
        };
        // A conversation keeps the connection settings it started with, as the GUI does: the
        // snapshot in `session.json` pins address, wire API and extra request fields until the
        // model is picked again.
        let (style, base_url, extra_body) = turn_wire(meta_connection.as_ref(), connection);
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
        turn.max_output_tokens = choice.model.max_output;
        turn.prompt_cache_key = Some(prompt_cache_key(&session.id));
        if let Err(error) = connection.authenticate(&mut turn, &cancel) {
            self.error(
                id.clone(),
                INTERNAL_ERROR,
                &format!("{} sign-in: {error}", connection.sign_in_name()),
            );
            return;
        }
        turn.tools = vec![shell_tool(&session.cwd)];
        let mut mcp_handler: Option<McpHandler> = None;
        if !session.mcp.tools.is_empty() {
            turn.tools.extend(session.mcp.tools.clone());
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
        if caps.any() {
            if caps.read_text_file {
                turn.tools.push(fs_read_tool());
            }
            if caps.write_text_file {
                turn.tools.push(fs_write_tool());
            }
            if caps.terminal {
                turn.tools.push(client_terminal_tool());
            }
            let writer = self.writer.clone();
            let responses = self.responses.clone();
            let next_id = self.next_request_id.clone();
            let cancel_for_tools = cancel.clone();
            let session_id = session.id.clone();
            turn.custom_tool = Some(Arc::new(move |name: &str, args: &Value| match name {
                "read_file" => client_read_file(&writer, &responses, &next_id, &cancel_for_tools, &session_id, args),
                "write_file" => client_write_file(&writer, &responses, &next_id, &cancel_for_tools, &session_id, args),
                "terminal" if caps.terminal => {
                    client_terminal(&writer, &responses, &next_id, &cancel_for_tools, &session_id, args)
                }
                _ => match &mcp_handler {
                    Some(handler) => handler(name, args),
                    None => format!("unknown tool `{name}`"),
                },
            }));
        } else if mcp_handler.is_some() {
            turn.custom_tool = mcp_handler;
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

        let permissions = Arc::new(Mutex::new(Permissions::default()));
        let hook_permissions = permissions.clone();
        turn.pre_bash_hook = Some(Arc::new(move |command: &str| {
            let permissions = match hook_permissions.lock() {
                Ok(permissions) => permissions,
                Err(_) => return None,
            };
            if permissions.deny_all || permissions.denied_commands.contains(command) {
                Some("Permission denied by the ACP client.".to_owned())
            } else {
                None
            }
        }));

        let writer = self.writer.clone();
        let title_text = if text.trim().is_empty() {
            "Image".to_owned()
        } else {
            text.clone()
        };
        if let Err(error) = title_session(self.store(), &session, &title_text) {
            eprintln!("barehand: {error}");
        }
        let responses = self.responses.clone();
        let next_id = self.next_request_id.clone();
        let context_window = choice.model.context_window;
        let sink = &mut |event: AgentEvent| {
            emit_event(
                &writer,
                &session.id,
                context_window,
                event,
                &responses,
                &cancel,
                &permissions,
                &next_id,
            );
        };
        let outcome = run_turn(
            &turn,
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

    /// The session store under the current data folder.
    fn store(&self) -> &SessionStore {
        &self.store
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
        let store = self.store();
        let mut meta = store
            .load(session_id)
            .map_err(|_| (RESOURCE_NOT_FOUND, format!("unknown session `{session_id}`")))?;
        meta.title = title.clone();
        meta.title_auto = false;
        store
            .save_meta(&meta)
            .map_err(|error| (INTERNAL_ERROR, format!("the title could not be stored: {error}")))?;
        let active = self.sessions.contains_key(session_id).then(|| session_id.to_owned());
        Ok((title, active))
    }

    /// Remove a session from future listings by moving it to the Trash, as the window's delete
    /// does. Unknown sessions succeed silently, and an active session is closed first.
    fn delete_session(&mut self, params: &Value) -> Result<(), (i64, String)> {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return Err((INVALID_PARAMS, "session/delete needs a `sessionId`".into()));
        };
        if self.store().load(session_id).is_ok() {
            self.store()
                .trash(session_id)
                .map_err(|error| (INTERNAL_ERROR, format!("the session could not be deleted: {error}")))?;
        }
        self.close_session(session_id);
        Ok(())
    }

    /// Register a session and give it its own cancel token.
    fn open_session(&mut self, session: Session) {
        let session_id = session.id.clone();
        self.mcp.insert(session_id.clone(), Arc::clone(&session.mcp));
        self.sessions.insert(session_id.clone(), session);
        if let Ok(mut cancels) = self.cancels.lock() {
            cancels.insert(session_id, CancelToken::new());
        }
    }
    /// Forget an active session and cancel its running work; its messages can no longer be answered.
    fn close_session(&mut self, session_id: &str) {
        if let Ok(cancels) = self.cancels.lock()
            && let Some(token) = cancels.get(session_id)
        {
            token.cancel();
        }
        self.sessions.remove(session_id);
        self.mcp.remove(session_id);
    }

    /// Write the prompt's images into the session's `images/` folder and keep their `data:` URIs.
    /// Images the client encoded badly are skipped with a note on stderr.
    fn store_prompt_images(&self, session: &Session, images: &[(String, String)]) -> Vec<UserImage> {
        if images.is_empty() {
            return Vec::new();
        }
        let Ok(files) = self.store().files(&session.id) else {
            eprintln!("barehand: the session's images folder is unavailable");
            return Vec::new();
        };
        let mut out = Vec::with_capacity(images.len());
        for (mime, data) in images {
            let Some(bytes) = base64_decode(data) else {
                eprintln!("barehand: skipping an image whose base64 data could not be decoded");
                continue;
            };
            let extension = image_extension(mime);
            match store_image(&files, &bytes, extension) {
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
        let store = self.store();
        let meta = store
            .load(session_id)
            .map_err(|_| (INVALID_PARAMS, format!("unknown session `{session_id}`")))?;
        if !paths_match(&meta.cwd, cwd) {
            return Err((
                INVALID_PARAMS,
                "the session's working directory does not match `cwd`".into(),
            ));
        }
        if self.choice.is_none() {
            return Err((
                INTERNAL_ERROR,
                "no model is connected; save a connection and a model in Barehand's Settings, or pass `-m`".into(),
            ));
        }
        let files = store
            .files(&meta.id)
            .map_err(|error| (INTERNAL_ERROR, format!("the session folder is missing: {error}")))?;
        let updates = if replay {
            let document = transcript::load(&files.transcript())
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
            .filter(|effort| !effort.is_empty())
            .map(str::to_owned);
        // A stored level the model no longer offers is fitted to the model this session runs, as a
        // model switch is: the picker hides a level the model does not offer, so a turn must not
        // run one either.
        let effort = match (choice.as_ref().or(self.choice.as_ref()), effort) {
            (Some(running), Some(effort)) => fit_effort_local(Some(&effort), &self.efforts_for(running)),
            (_, effort) => effort,
        };
        // MCP servers the load request names are tried first; without them the session keeps the
        // tools of the session's earlier `session/new` for this process.
        let mcp = if params
            .get("mcpServers")
            .and_then(Value::as_array)
            .is_some_and(|entries| !entries.is_empty())
        {
            start_mcp(params)
        } else {
            self.mcp
                .get(&meta.id)
                .cloned()
                .unwrap_or_else(|| Arc::new(SessionMcp::default()))
        };
        self.open_session(Session {
            id: meta.id.clone(),
            cwd: PathBuf::from(&meta.cwd),
            transcript: files.transcript(),
            choice,
            effort,
            mcp,
        });
        Ok((meta.id, updates))
    }

    fn ok(&self, id: Value, result: Value) {
        send(&self.writer, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn error(&self, id: Value, code: i64, message: &str) {
        send(
            &self.writer,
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
    let metas = store.list();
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
    let filtered: Vec<&SessionMeta> = metas
        .iter()
        .filter(|meta| cwd.is_none_or(|cwd| paths_match(&meta.cwd, cwd)))
        .collect();
    let sessions: Vec<Value> = filtered
        .iter()
        .skip(start)
        .take(SESSION_PAGE_SIZE)
        .map(|meta| session_info(meta))
        .collect();
    let next = (start + sessions.len() < filtered.len()).then(|| (start + sessions.len()).to_string());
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
    let normal = |path: &str| path.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase();
    normal(left) == normal(right)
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
        let text = transcript::text_of(item);
        if !text.trim().is_empty() {
            updates.push(json!({
                "sessionUpdate": kind,
                "content": {"type": "text", "text": text},
            }));
        }
        if !user {
            continue;
        }
        for (url, _detail) in transcript::images_of(item) {
            let Some((mime, data)) = data_uri_parts(&url) else {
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
fn data_uri_parts(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    if mime.trim().is_empty() || data.is_empty() {
        return None;
    }
    Some((mime.to_owned(), data.to_owned()))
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
    Arc::new(SessionMcp {
        tools,
        lookup,
        servers: Arc::new(servers),
    })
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
fn client_request(
    writer: &Writer,
    responses: &Arc<Mutex<Receiver<Value>>>,
    next_id: &Arc<AtomicU64>,
    cancel: &CancelToken,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let id = next_id.fetch_add(1, Ordering::Relaxed) + 1;
    send(
        writer,
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    );
    let started = std::time::Instant::now();
    loop {
        if cancel.is_cancelled() {
            return Err("the turn was cancelled".to_owned());
        }
        if started.elapsed() > Duration::from_secs(60) {
            return Err("the client did not answer within 60 s".to_owned());
        }
        let receiver = responses.lock().map_err(|_| "the ACP channel is closed".to_owned())?;
        match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(response) => {
                if response.get("id") != Some(&Value::from(id)) {
                    continue;
                }
                if let Some(error) = response.get("error") {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown client error");
                    return Err(message.to_owned());
                }
                return Ok(response.get("result").cloned().unwrap_or(Value::Null));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("the ACP connection closed".to_owned());
            }
        }
    }
}

/// `read_file`: ask the client for the text and return it as the tool result.
fn client_read_file(
    writer: &Writer,
    responses: &Arc<Mutex<Receiver<Value>>>,
    next_id: &Arc<AtomicU64>,
    cancel: &CancelToken,
    session_id: &str,
    args: &Value,
) -> String {
    let Some(path) = args.get("path").and_then(Value::as_str).filter(|path| !path.is_empty()) else {
        return "read_file: `path` must be a non-empty string; nothing was read.".to_owned();
    };
    let mut params = json!({"sessionId": session_id, "path": path});
    for key in ["line", "limit"] {
        if let Some(number) = args.get(key).and_then(Value::as_i64) {
            params[key] = json!(number);
        }
    }
    match client_request(writer, responses, next_id, cancel, "fs/read_text_file", params) {
        Ok(result) => result
            .get("content")
            .and_then(Value::as_str)
            .filter(|content| !content.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("read_file: {path} is empty.")),
        Err(error) => format!("read_file: {error}"),
    }
}

/// `write_file`: hand the text to the client and report what happened.
fn client_write_file(
    writer: &Writer,
    responses: &Arc<Mutex<Receiver<Value>>>,
    next_id: &Arc<AtomicU64>,
    cancel: &CancelToken,
    session_id: &str,
    args: &Value,
) -> String {
    let Some(path) = args.get("path").and_then(Value::as_str).filter(|path| !path.is_empty()) else {
        return "write_file: `path` must be a non-empty string; nothing was written.".to_owned();
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return "write_file: `content` must be a string; nothing was written.".to_owned();
    };
    let params = json!({"sessionId": session_id, "path": path, "content": content});
    match client_request(writer, responses, next_id, cancel, "fs/write_text_file", params) {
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
fn client_terminal(
    writer: &Writer,
    responses: &Arc<Mutex<Receiver<Value>>>,
    next_id: &Arc<AtomicU64>,
    cancel: &CancelToken,
    session_id: &str,
    args: &Value,
) -> String {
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
        "args": args.get("args").and_then(Value::as_array).cloned().unwrap_or_default(),
    });
    if let Some(cwd) = args.get("cwd").and_then(Value::as_str) {
        params["cwd"] = json!(cwd);
    }
    let env = mcp_pairs(args.get("env"));
    if !env.is_empty() {
        params["env"] = json!(
            env.into_iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect::<Vec<_>>()
        );
    }
    let created = match client_request(writer, responses, next_id, cancel, "terminal/create", params) {
        Ok(result) => result,
        Err(error) => return format!("terminal: {error}"),
    };
    let Some(terminal_id) = created.get("terminalId").and_then(Value::as_str) else {
        return "terminal: the client returned no terminal id.".to_owned();
    };
    let terminal_id = terminal_id.to_owned();
    let exit = client_request(
        writer,
        responses,
        next_id,
        cancel,
        "terminal/wait_for_exit",
        json!({"sessionId": session_id, "terminalId": terminal_id}),
    );
    if let Err(error) = &exit {
        let _ = client_request(
            writer,
            responses,
            next_id,
            cancel,
            "terminal/kill",
            json!({"sessionId": session_id, "terminalId": terminal_id}),
        );
        let _ = client_request(
            writer,
            responses,
            next_id,
            cancel,
            "terminal/release",
            json!({"sessionId": session_id, "terminalId": terminal_id}),
        );
        return format!("terminal: {error}");
    }
    let output = client_request(
        writer,
        responses,
        next_id,
        cancel,
        "terminal/output",
        json!({"sessionId": session_id, "terminalId": terminal_id}),
    )
    .ok()
    .and_then(|value| {
        value.get("output").and_then(Value::as_str).map(|output| {
            (
                output.to_owned(),
                value.get("truncated").and_then(Value::as_bool).unwrap_or(false),
            )
        })
    })
    .unwrap_or_default();
    let status = exit
        .as_ref()
        .ok()
        .and_then(|value| value.get("exitCode").and_then(Value::as_i64))
        .map(|code| format!("[exit {code}]"))
        .unwrap_or_else(|| "[exit status unknown]".to_owned());
    let _ = client_request(
        writer,
        responses,
        next_id,
        cancel,
        "terminal/release",
        json!({"sessionId": session_id, "terminalId": terminal_id}),
    );
    let (text, truncated) = output;
    let mut result = text;
    if truncated {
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
    let Some(reference) = ModelRef::parse(value.trim()) else {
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

/// Fit the effort a session already chose to the levels the new model offers, using the shared
/// rule the GUI's picker uses: an offered level stays; `persistent` stays when the model offers it
/// and otherwise falls back to the closest fixed level; `none` is avoided while another level
/// exists; an empty choice list means the model has no effort picker. A session with no explicit
/// effort (`None`) keeps following its connection and config defaults.
fn fit_effort_local(current: Option<&str>, offered: &[String]) -> Option<String> {
    barehand_core::models::fit_effort_choice(current, offered)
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

/// Give the session the short title of its first prompt, once.
fn title_session(store: &SessionStore, session: &Session, text: &str) -> Result<(), String> {
    let mut meta = store
        .load(&session.id)
        .map_err(|error| format!("the session metadata could not be read: {error}"))?;
    if meta.title != "ACP session" {
        return Ok(());
    }
    meta.title = title_from_message(text);
    meta.title_auto = false;
    store
        .save_meta(&meta)
        .map_err(|error| format!("the session title could not be saved: {error}"))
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
fn prompt_content(blocks: &[Value]) -> (String, Vec<(String, String)>) {
    let mut parts = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    parts.push(text.to_owned());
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
                    parts.push(format!("{uri}:\n{text}"));
                }
            }
            Some("resource_link") => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                let uri = block.get("uri").and_then(Value::as_str).unwrap_or("");
                parts.push(format!("{name} ({uri})"));
            }
            Some("image") => {
                let data = block.get("data").and_then(Value::as_str).unwrap_or("");
                if !data.is_empty() {
                    let mime = block.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
                    images.push((mime.to_owned(), data.to_owned()));
                }
            }
            _ => {}
        }
    }
    (parts.join("\n\n"), images)
}

/// Collapse whitespace, reject empty titles and cap the stored title at 120 characters.
fn normalize_title(raw: &str) -> Option<String> {
    let title = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        return None;
    }
    Some(title.chars().take(120).collect::<String>().trim_end().to_owned())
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
    let mut out = Vec::new();
    let mut chunk = [0u8; 4];
    let mut count = 0;
    let mut padding = 0;
    for byte in text.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        if byte == b'=' {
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
            padding = 0;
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
        TurnStatus::Error => (Some(INTERNAL_ERROR), json!(outcome.summary.clone())),
    }
}

/// Turn one agent event into the matching `session/update` notification, asking for tool
/// permission first when the client has not already allowed everything.
#[allow(clippy::too_many_arguments)]
fn emit_event(
    writer: &Writer,
    session_id: &str,
    context_window: Option<u32>,
    event: AgentEvent,
    responses: &Arc<Mutex<Receiver<Value>>>,
    cancel: &CancelToken,
    permissions: &Arc<Mutex<Permissions>>,
    next_id: &Arc<AtomicU64>,
) {
    match event {
        AgentEvent::TextDelta { text } => {
            update(
                writer,
                session_id,
                json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
            );
        }
        AgentEvent::ReasoningDelta { text } | AgentEvent::ReasoningSummaryDelta { text } => {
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
            let allowed = request_permission(
                writer,
                session_id,
                &title,
                &command,
                responses,
                cancel,
                permissions,
                next_id,
            );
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
        AgentEvent::ToolOutput { id, text } => {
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
        | AgentEvent::TurnStarted { .. }
        | AgentEvent::Retrying { .. }
        | AgentEvent::UserSteer { .. }
        | AgentEvent::TurnEnd { .. } => {}
    }
}

/// Ask the client for permission for one tool call. Returns whether the call may run.
#[allow(clippy::too_many_arguments)]
fn request_permission(
    writer: &Writer,
    session_id: &str,
    title: &str,
    command: &str,
    responses: &Arc<Mutex<Receiver<Value>>>,
    cancel: &CancelToken,
    permissions: &Arc<Mutex<Permissions>>,
    next_id: &Arc<AtomicU64>,
) -> bool {
    {
        let permissions = match permissions.lock() {
            Ok(permissions) => permissions,
            Err(_) => return false,
        };
        if permissions.deny_all || permissions.denied_commands.contains(command) {
            return false;
        }
        if permissions.allow_all {
            return true;
        }
    }
    if cancel.is_cancelled() {
        return false;
    }
    let id = next_id.fetch_add(1, Ordering::Relaxed) + 1;
    let options: Vec<Value> = [
        ("allow_once", "Allow once", "allow_once"),
        ("allow_always", "Always allow", "allow_always"),
        ("reject_once", "Reject", "reject_once"),
        ("reject_always", "Always reject", "reject_always"),
    ]
    .iter()
    .map(|(option_id, name, kind)| json!({"optionId": option_id, "name": name, "kind": kind}))
    .collect();
    send(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": format!("perm-{id}"),
                    "title": title,
                    "kind": "execute",
                    "status": "pending",
                    "content": [{"type": "content", "content": {"type": "text", "text": command}}],
                },
                "options": options,
            },
        }),
    );
    let started = std::time::Instant::now();
    loop {
        if cancel.is_cancelled() || started.elapsed() > PERMISSION_TIMEOUT {
            return false;
        }
        let Ok(receiver) = responses.lock() else {
            return false;
        };
        match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(response) => {
                if response.get("id") != Some(&Value::from(id)) {
                    continue;
                }
                let outcome = response.get("result").and_then(|result| result.get("outcome"));
                let selected = outcome
                    .and_then(|outcome| outcome.get("outcome"))
                    .and_then(Value::as_str)
                    == Some("selected");
                let option = outcome
                    .and_then(|outcome| outcome.get("optionId"))
                    .and_then(Value::as_str);
                if !selected {
                    return false;
                }
                match option {
                    Some("allow_always") => {
                        if let Ok(mut permissions) = permissions.lock() {
                            permissions.allow_all = true;
                        }
                        return true;
                    }
                    Some("allow_once") => return true,
                    Some("reject_always") => {
                        if let Ok(mut permissions) = permissions.lock() {
                            permissions.deny_all = true;
                        }
                        return false;
                    }
                    Some("reject_once") | None => {
                        if let Ok(mut permissions) = permissions.lock() {
                            permissions.denied_commands.insert(command.to_owned());
                        }
                        return false;
                    }
                    _ => return false,
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

fn update(writer: &Writer, session_id: &str, update: Value) {
    send(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session_id, "update": update},
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let (writer, buffer) = buffer_writer();
        let (reply, responses) = mpsc::channel();
        let responses = Arc::new(Mutex::new(responses));
        let next_id = Arc::new(AtomicU64::new(0));
        let seen = buffer.clone();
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
            &writer,
            &responses,
            &next_id,
            &cancel,
            "fs/read_text_file",
            json!({"sessionId": "s1", "path": "C:/work/a.txt"}),
        );
        let result = result.expect("the client answers");
        assert_eq!(result["content"], "line one\nline two");
        responder.join().unwrap();

        let empty = client_read_file(&writer, &responses, &next_id, &cancel, "s1", &json!({}));
        assert!(empty.contains("`path` must be a non-empty string"), "{empty}");
    }

    #[test]
    fn a_terminal_runs_to_exit_and_returns_its_output() {
        let (writer, buffer) = buffer_writer();
        let (reply, responses) = mpsc::channel();
        let responses = Arc::new(Mutex::new(responses));
        let next_id = Arc::new(AtomicU64::new(0));
        let seen = buffer.clone();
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
        let result = client_terminal(
            &writer,
            &responses,
            &next_id,
            &cancel,
            "s1",
            &json!({"command": "echo", "args": ["hi"]}),
        );
        assert!(result.contains("hello"), "{result}");
        assert!(result.contains("[exit 3]"), "{result}");
        assert!(result.contains("[output truncated by the client]"), "{result}");
        responder.join().unwrap();

        let missing = client_terminal(&writer, &responses, &next_id, &cancel, "s1", &json!({}));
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
        assert_eq!(images[0], ("image/png".to_owned(), "AAAA".to_owned()));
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
            transcript::developer_note("[harness] turn 1"),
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
            writer,
            sessions: BTreeMap::new(),
            mcp: BTreeMap::new(),
            cancels: Arc::new(Mutex::new(BTreeMap::new())),
            responses: Arc::new(Mutex::new(response_rx)),
            next_request_id: Arc::new(AtomicU64::new(0)),
        }
    }

    fn test_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "barehand-acp-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).expect("create the test root");
        root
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
        assert_eq!(fit_effort_local(Some("high"), &full), Some("high".into()));
        // A level it does not offer moves to the closest level, preferring the higher on a tie.
        assert_eq!(
            fit_effort_local(Some("medium"), &["low".into(), "high".into()]),
            Some("high".into())
        );
        assert_eq!(fit_effort_local(Some("xhigh"), &basic), Some("max".into()));
        assert_eq!(fit_effort_local(Some("xhigh"), &full), Some("xhigh".into()));
        // `none`/`minimal` are not fitting targets while another level exists.
        assert_eq!(
            fit_effort_local(Some("medium"), &["none".into(), "low".into()]),
            Some("low".into())
        );
        // `persistent` stays while offered and falls back to a fixed level when not.
        assert_eq!(
            fit_effort_local(Some("persistent"), &with_persistent),
            Some("persistent".into())
        );
        assert_eq!(fit_effort_local(Some("persistent"), &full), Some("max".into()));
        // No current effort has nothing to fit; an empty list keeps the choice as typed.
        assert_eq!(fit_effort_local(None, &full), None);
        assert_eq!(fit_effort_local(Some("xhigh"), &[]), Some("xhigh".into()));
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
        let session_id = runtime
            .new_session(&json!({"cwd": work.to_string_lossy(), "effort": "max"}))
            .expect("a session starts");
        let meta = runtime.store().load(&session_id).unwrap();
        assert_eq!(meta.provider.as_deref(), Some("ollama"));
        assert_eq!(meta.model.as_deref(), Some("m1"));
        assert_eq!(meta.effort.as_deref(), Some("max"), "the requested effort is stored");
        assert!(meta.connection.is_some(), "the connection snapshot is captured");
        let state = runtime.session_state(&session_id);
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
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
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
        let store = SessionStore::new(Paths::rooted(&root));
        let mut meta = store.create(&work.to_string_lossy()).unwrap();
        meta.provider = Some("ollama".into());
        meta.model = Some("m2".into());
        meta.effort = Some("medium".into());
        store.save_meta(&meta).unwrap();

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
        let store = SessionStore::new(Paths::rooted(&root));
        let mut meta = store.create(&work.to_string_lossy()).unwrap();
        meta.provider = Some("removed-connection".into());
        meta.model = Some("gone-model".into());
        meta.effort = Some("high".into());
        store.save_meta(&meta).unwrap();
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
        let store = SessionStore::new(Paths::rooted(&root));
        let mut meta = store.create(&work.to_string_lossy()).unwrap();
        meta.provider = Some("ollama".into());
        meta.model = Some("m1".into());
        meta.effort = Some("xhigh".into());
        store.save_meta(&meta).unwrap();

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
        let meta = runtime.store().load(&session_id).unwrap();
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
        let meta = runtime.store().load(&session_id).unwrap();
        assert_eq!(meta.model.as_deref(), Some("m1"));
        assert_eq!(meta.effort.as_deref(), Some("medium"));

        // Choose an explicit level, then switch to a model with no effort levels: an empty offered
        // list keeps the chosen level as typed, as the shared fit rule does, while the editor's
        // select shows `default` because the model has no picker.
        runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "effort", "value": "xhigh"}))
            .expect("the effort is chosen");
        assert_eq!(
            runtime.store().load(&session_id).unwrap().effort.as_deref(),
            Some("xhigh")
        );
        runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "model", "value": "ollama/m3"}))
            .expect("the model switches to one without effort levels");
        let meta = runtime.store().load(&session_id).unwrap();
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
        let mut connections = runtime.connections.clone();
        connections[0].models.push(test_model("no-window", None, &["low"]));
        runtime.connections = connections;
        let error = runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "model", "value": "ollama/no-window"}))
            .unwrap_err();
        assert_eq!(error.0, INVALID_PARAMS);
        assert!(error.1.contains("context window"), "{}", error.1);
        assert_eq!(runtime.store().load(&session_id).unwrap().model.as_deref(), Some("m3"));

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
        assert_eq!(
            runtime.store().load(&session_id).unwrap().effort.as_deref(),
            Some("high")
        );
        runtime
            .set_config_option(&json!({"sessionId": session_id, "configId": "effort", "value": "default"}))
            .unwrap();
        assert_eq!(runtime.store().load(&session_id).unwrap().effort, None);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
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
        let text_chunks: Vec<&Value> = updates
            .iter()
            .filter(|update| update["content"]["type"] == json!("text"))
            .collect();
        assert_eq!(
            text_chunks.len(),
            2,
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
        let store = SessionStore::new(Paths::rooted(&root));
        let meta = store.create(&work.to_string_lossy()).unwrap();
        let mut runtime = test_runtime(&root, connections, Some(default_choice));
        // A session already open in this process with MCP tools cached by its `session/new`.
        let cached = Arc::new(SessionMcp {
            tools: vec![ToolSpec {
                name: "mcp_mock_echo".into(),
                description: "Echo".into(),
                parameters: json!({"type": "object"}),
            }],
            lookup: BTreeMap::from([("mcp_mock_echo".to_owned(), (0usize, "echo".to_owned()))]),
            servers: Arc::new(Vec::new()),
        });
        runtime.mcp.insert(meta.id.clone(), cached.clone());
        let params = json!({"sessionId": meta.id, "cwd": work.to_string_lossy(), "mcpServers": []});
        let (session_id, _) = runtime.load_session(&params, false).expect("the session loads");
        let loaded = runtime.sessions.get(&session_id).unwrap();
        assert_eq!(loaded.mcp.tools.len(), 1, "the cached MCP tools are restored");
        assert_eq!(loaded.mcp.tools[0].name, "mcp_mock_echo");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(work);
    }
}
