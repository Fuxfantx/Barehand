//! `barehand -d`: validate, inject the prompt, resolve a local model, and run the same agent loop
//! the window uses.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use barehand_agent::{AgentEvent, Start, TurnConfig, TurnStatus, run_turn};
use barehand_core::CancelToken;
use barehand_core::config::{Config, Language};
use barehand_core::models::ModelRef;
use barehand_core::paths::Paths;
use barehand_core::transcript;
use barehand_http::{Transport, WinHttpTransport};
use barehand_platform::console::Console;
use barehand_platform::instance_cap::{self, DelegateLease, DelegatePhase, DelegateProgress, LeaseError};

use crate::connections::{
    ModelChoice, ModelResolveError, ResolvedConnection, connection_default_effort, extra_body_for,
    first_available_model, resolve_connections, resolve_model,
};
use crate::gui::i18n::t;
use crate::shells;

/// Exit codes of the delegate command. 1 is deliberately unused.
pub const EXIT_OK: i32 = 0;
/// The arguments are wrong.
pub const EXIT_USAGE: i32 = 2;
/// The transcript is missing, unreadable, malformed or unwritable.
pub const EXIT_TRANSCRIPT: i32 = 3;
/// Config, credential, model or interpreter is missing or unusable.
pub const EXIT_CONFIG: i32 = 4;
/// The provider, transport or run failed.
pub const EXIT_RUN: i32 = 5;
/// The headless instance cap is reached or could not be applied.
pub const EXIT_LIMIT: i32 = 6;
/// A person stopped the run.
pub const EXIT_INTERRUPTED: i32 = 130;

/// The delegate command's inputs.
#[derive(Debug, Clone)]
pub struct DelegateArgs {
    /// Transcript path as typed.
    pub transcript: String,
    /// Activity attribution; never the runtime/cache identity.
    pub parent_id: Option<String>,
    /// Explicit model, when given.
    pub model: Option<String>,
    /// Explicit effort, when given.
    pub effort: Option<String>,
}

/// The one-line, flattened form of a failure message, for the stdout summary written right before
/// a non-zero exit. Shows up to 500 characters, with line breaks and other control characters
/// folded to single spaces, so a caller reading stdout gets one plain line and no structure.
pub(crate) fn flatten_error_line(message: &str) -> String {
    let message = message.trim();
    let message = message.strip_prefix("barehand: ").unwrap_or(message);
    let mut out = String::with_capacity(message.len().min(500));
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in message.chars() {
        if ch.is_whitespace() || ch.is_control() {
            pending_space = !out.is_empty();
            continue;
        }
        if count >= 500 {
            break;
        }
        if pending_space && count + 1 < 500 {
            out.push(' ');
            count += 1;
        }
        pending_space = false;
        out.push(ch);
        count += 1;
    }
    out
}

/// Report a failure: the diagnostic line on stderr (unchanged) and its short plain-text form on
/// stdout before the process exits with `code`. stdout stays empty on success.
fn fail(console: &mut Console, code: i32, message: impl AsRef<str>) -> i32 {
    let message = message.as_ref();
    let _ = console.write_stderr(&format!("barehand: {message}\n"));
    let short = flatten_error_line(message);
    let _ = console.write_stdout(&format!("barehand: {short}\n"));
    code
}

/// Print help plus the locally available models. Never takes an instance slot.
pub fn help(console: &mut Console, config: &Config, paths: &Paths) -> i32 {
    let connections = resolve_connections(config);
    console.ensure_output();
    if console.write_stdout(&crate::cli::help_text(
        &connections,
        &paths.config_file(),
        config.language,
    )) {
        EXIT_OK
    } else {
        EXIT_CONFIG
    }
}

/// Run one headless delegation, returning the process exit code. The caller exits with it.
///
/// On success nothing is written to stdout; the final model reply is in the transcript. A failure
/// puts one diagnostic line on stderr and, just before the non-zero exit, one short plain-text
/// line on stdout; the exit code says which class of failure it was.
pub fn run(args: &DelegateArgs, config: &Config, paths: &Paths, console: &mut Console, cancel: &CancelToken) -> i32 {
    let language = config.language;

    // The cap is taken before the transcript is read or written so a refused instance touches no
    // files. Non-headless windows never register here.
    let limit = config.headless_max_instances;
    let lease = match instance_cap::acquire(paths, limit) {
        Ok(lease) => lease,
        Err(LeaseError::CapReached { limit, active }) => {
            return fail(
                console,
                EXIT_LIMIT,
                match language {
                    Language::English => format!(
                        "the headless instance limit is reached ({active} of {limit} running); raise \"Headless maximum instances\" in Settings"
                    ),
                    Language::Chinese => {
                        format!("已达到无界面实例上限（{active}/{limit} 正在运行）；请在设置中提高“无界面实例上限”")
                    }
                },
            );
        }
        Err(error) => {
            return fail(
                console,
                EXIT_LIMIT,
                format!(
                    "{} {error}",
                    t(
                        language,
                        "the headless instance limit could not be applied:",
                        "无法应用无界面实例上限：",
                    )
                ),
            );
        }
    };

    // Leave mode: a headless run keeps Windows awake the same way the window does. The guard is
    // released (restoring the normal power policy) when this function returns, on every path.
    let _power = barehand_platform::power::PowerGuard::acquire(config.leave_mode);

    let transcript_path = match resolve_transcript(&args.transcript, language) {
        Ok(path) => path,
        Err(message) => return fail(console, EXIT_TRANSCRIPT, message),
    };
    if let Err((code, message)) = prepare_transcript(&transcript_path, language) {
        return fail(console, code, message);
    }

    let report = |model| {
        ProgressReporter::new(
            lease,
            DelegateProgress {
                transcript: transcript_path.to_string_lossy().into_owned(),
                session_id: managed_session_id(paths, &transcript_path),
                parent_id: args.parent_id.clone(),
                model,
                ..DelegateProgress::default()
            },
        )
    };
    // The local alias is never a provider, custom base URL or implicit fallback.
    #[cfg(feature = "fiatlux")]
    if args.model.as_deref().is_some_and(|id| id.trim() == "fiatlux/default") {
        let _progress = match report("fiatlux/default".into()) {
            Ok(progress) => progress,
            Err(error) => return fail(console, EXIT_LIMIT, format!("delegate activity worker: {error}")),
        };
        let (code, message) = local_delegate(paths, args.effort.as_deref(), cancel, language);
        return fail(console, code, message);
    }
    let connections = resolve_connections(config);
    let choice = match resolve_choice(config, &connections, args.model.as_deref(), language) {
        Ok(choice) => choice,
        Err((code, message)) => return fail(console, code, message),
    };
    let progress = match report(choice.reference.to_string()) {
        Ok(progress) => progress,
        Err(error) => return fail(console, EXIT_LIMIT, format!("delegate activity worker: {error}")),
    };
    let connection = &connections[choice.connection_index];
    let trimmed = |value: &str| value.trim().to_owned();
    let effort = args
        .effort
        .as_deref()
        .map(trimmed)
        .or_else(|| connection_default_effort(connection, &choice.reference.model))
        .or_else(|| config.default_effort.as_deref().map(trimmed))
        .filter(|value| !value.is_empty());
    let Some(engine) = shells::default_engine() else {
        return fail(
            console,
            EXIT_CONFIG,
            t(
                language,
                "PowerShell 7 or Windows PowerShell 5.1 was not found",
                "未找到 PowerShell 7 或 Windows PowerShell 5.1",
            ),
        );
    };
    if connection.base_url.trim().is_empty() {
        return fail(
            console,
            EXIT_CONFIG,
            format!(
                "{} `{}` {}",
                t(language, "connection", "连接"),
                connection.id,
                t(language, "has no API base URL", "没有 API 地址")
            ),
        );
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| {
        transcript_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    });
    let session_id = session_id_for(&transcript_path);
    let context_journal = session_journal_for_transcript(&transcript_path);
    let transport: Arc<dyn Transport> = Arc::new(WinHttpTransport::default());
    let mut turn = TurnConfig::base(
        transcript_path,
        cwd,
        session_id,
        connection.style,
        connection.base_url.clone(),
        choice.reference.model,
        transport,
    );
    connection.configure_turn(&mut turn, config, &choice.model);
    turn.tools = crate::connections::shell_tools(config);
    crate::turn_context(config, context_journal)(&mut turn);
    turn.effort = effort;
    turn.extra_body = extra_body_for(connection);
    progress.phase(DelegatePhase::Connecting);
    if let Err(error) = connection.authenticate(&mut turn, cancel) {
        return fail(
            console,
            EXIT_CONFIG,
            format!(
                "{} {} {error}",
                connection.sign_in_name(),
                t(language, "sign-in:", "登录：")
            ),
        );
    }
    turn.engine = Some(engine);
    turn.resettable_stream = true;
    let hook_runner = turn.attach_hooks(config.hooks.clone());
    hook_runner.on_session_start();

    progress.phase(DelegatePhase::Working);
    let mut emit = |event: AgentEvent| progress.event(&event);
    let started = std::time::Instant::now();
    let outcome = run_turn(turn, Start::Existing, cancel, &mut emit);
    hook_runner.post_turn(outcome.status.as_str(), started.elapsed().as_secs_f64());
    match outcome.status {
        TurnStatus::Replied => EXIT_OK,
        TurnStatus::Interrupted => {
            let message = if outcome.summary.trim().is_empty() {
                t(language, "the run was interrupted", "运行已中断")
            } else {
                &outcome.summary
            };
            fail(console, EXIT_INTERRUPTED, message)
        }
        TurnStatus::Error | TurnStatus::ContextFull | TurnStatus::Refused => {
            let message = if outcome.summary.trim().is_empty() {
                format!(
                    "{} {}",
                    t(language, "the delegate run ended with", "委托运行以"),
                    status_text(outcome.status, language)
                )
            } else {
                outcome.summary
            };
            fail(console, EXIT_RUN, message)
        }
    }
}

#[cfg(feature = "fiatlux")]
fn local_delegate(paths: &Paths, effort: Option<&str>, cancel: &CancelToken, language: Language) -> (i32, String) {
    use crate::local::{self, Preferences};
    let prefs = match Preferences::read(paths) {
        Ok(prefs) => prefs,
        Err(error) => return (EXIT_CONFIG, format!("Fiatlux: {error}")),
    };
    let folder = local::folder(paths, &prefs.model_path, "models");
    let cancelled = || cancel.is_cancelled();
    let failure = |error: std::io::Error| {
        if cancelled() {
            (
                EXIT_INTERRUPTED,
                t(language, "Fiatlux cancelled", "Fiatlux 已取消").into(),
            )
        } else {
            (EXIT_CONFIG, format!("Fiatlux: {error}"))
        }
    };
    let catalog = match local::scan(Path::new(&folder), cancelled) {
        Ok(catalog) => catalog,
        Err(error) => return failure(error),
    };
    let Some(model) = prefs.default_in(&catalog.models) else {
        return (
            EXIT_CONFIG,
            t(
                language,
                "Fiatlux: no supported GGUF in Model path",
                "Fiatlux：模型目录中没有支持的 GGUF",
            )
            .into(),
        );
    };
    let effort = effort.map(str::trim).unwrap_or_else(|| prefs.effort_for(model));
    if !model.efforts.contains(&effort) {
        return (EXIT_USAGE, format!("Fiatlux --effort: {}", model.efforts.join(", ")));
    }
    match fiatlux::catalog::load(model, cancelled, |_| {}) {
        Err(error) => failure(error),
        Ok(loaded) => (
            EXIT_RUN,
            format!(
                "Fiatlux ({}): {}",
                loaded.model().name,
                t(
                    language,
                    "model loaded, but inference is not implemented; transcript unchanged",
                    "模型已加载，但推理尚未实现；transcript 未更改"
                )
            ),
        ),
    }
}

/// A latest-value mailbox, not an event log: deltas never allocate a queued status or cause disk
/// I/O. A separate worker publishes even if the last transition precedes a long network/tool wait.
struct ProgressReporter {
    state: Arc<(Mutex<(DelegateProgress, bool)>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl ProgressReporter {
    fn new(mut lease: DelegateLease, initial: DelegateProgress) -> std::io::Result<Self> {
        let state = Arc::new((Mutex::new((initial, false)), Condvar::new()));
        let shared = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("barehand-delegate-status".into())
            .spawn(move || {
                loop {
                    let progress = {
                        let Ok(guard) = shared.0.lock() else { break };
                        if guard.1 {
                            break;
                        }
                        guard.0.clone()
                    };
                    let _ = lease.update_progress(progress);
                    let Ok(guard) = shared.0.lock() else { break };
                    if guard.1 {
                        break;
                    }
                    let Ok((guard, _)) = shared.1.wait_timeout(guard, Duration::from_millis(500)) else {
                        break;
                    };
                    if guard.1 {
                        break;
                    }
                }
                // lease Drop removes this row on normal success, failure, cancellation or unwind.
            })?;
        Ok(Self {
            state,
            thread: Some(thread),
        })
    }

    fn phase(&self, phase: DelegatePhase) {
        if let Ok(mut state) = self.state.0.lock() {
            state.0.phase = phase;
            state.0.tool_description.clear();
            state.0.retry = 0;
            state.0.retry_at_ms = 0;
        }
    }

    fn event(&self, event: &AgentEvent) {
        if let Ok(mut state) = self.state.0.lock() {
            update_progress_event(&mut state.0, event);
        }
    }
}

impl Drop for ProgressReporter {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.0.lock() {
            state.1 = true;
        }
        self.state.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn update_progress_event(progress: &mut DelegateProgress, event: &AgentEvent) {
    let phase = match event {
        AgentEvent::TurnStarted { .. } => DelegatePhase::Working,
        AgentEvent::Retrying {
            retry,
            delay_ms,
            started_at,
            ..
        } => {
            progress.retry = *retry;
            let now = (barehand_core::time::now_unix() * 1000.0) as u64;
            let remaining = delay_ms.saturating_sub(started_at.elapsed().as_millis() as u64);
            progress.retry_at_ms = now.saturating_add(remaining);
            DelegatePhase::Retrying
        }
        AgentEvent::ReasoningDelta { .. } | AgentEvent::ReasoningSummaryDelta { .. } => DelegatePhase::Thinking,
        AgentEvent::TextDelta { .. } => DelegatePhase::Replying,
        AgentEvent::ToolCall { args, .. } => {
            progress.tool_description = args
                .get("description")
                .and_then(|value| value.as_str())
                .unwrap_or("Shell tool")
                .chars()
                .filter(|ch| !ch.is_control())
                .take(240)
                .collect();
            DelegatePhase::Tool
        }
        AgentEvent::ToolEnd { .. } => DelegatePhase::Working,
        AgentEvent::TurnEnd { .. } => DelegatePhase::Finishing,
        _ => return,
    };
    if phase != DelegatePhase::Retrying {
        progress.retry = 0;
        progress.retry_at_ms = 0;
    }
    if phase != DelegatePhase::Tool {
        progress.tool_description.clear();
    }
    progress.phase = phase;
}

/// Only a real session transcript under this Barehand home links into the GUI conversation.
/// An arbitrary external transcript's synthetic runtime id is not a session-store identity.
fn managed_session_id(paths: &Paths, transcript: &Path) -> Option<String> {
    if transcript.file_name()? != "transcript.json" {
        return None;
    }
    let parent = transcript.parent()?;
    if !crate::same_file_path(parent.parent()?, &paths.sessions_dir()) {
        return None;
    }
    let id = parent.file_name()?.to_str()?;
    barehand_core::paths::is_safe_component(id).then(|| id.to_owned())
}

fn resolve_transcript(input: &str, language: Language) -> Result<PathBuf, String> {
    if input.trim().is_empty() {
        return Err(t(language, "the transcript path is empty", "transcript 路径为空").into());
    }
    let absolute = std::path::absolute(input).map_err(|error| format!("{input}: {error}"))?;
    let metadata = std::fs::metadata(&absolute).map_err(|error| format!("{}: {error}", absolute.display()))?;
    if !metadata.is_file() {
        return Err(match language {
            Language::English => {
                format!("{}: the transcript is not a regular file", absolute.display())
            }
            Language::Chinese => {
                format!("{}：transcript 不是普通文件", absolute.display())
            }
        });
    }
    Ok(absolute)
}

/// Read the transcript, refuse a BOM/parse error, and prove the file can be written. The system
/// prompt is injected by the runtime once the resolved model's context window is known.
fn prepare_transcript(path: &Path, language: Language) -> Result<(), (i32, String)> {
    transcript::load(path).map_err(|error| (EXIT_TRANSCRIPT, error.to_string()))?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map(|_| ())
        .map_err(|error| {
            (
                EXIT_TRANSCRIPT,
                match language {
                    Language::English => format!("{}: {error} (the transcript must be writable)", path.display()),
                    Language::Chinese => {
                        format!("{}：{error}（transcript 必须可写）", path.display())
                    }
                },
            )
        })
}

fn resolve_choice(
    config: &Config,
    connections: &[ResolvedConnection],
    explicit: Option<&str>,
    language: Language,
) -> Result<ModelChoice, (i32, String)> {
    // Do not filter the catalogue before resolving: unknown provider ids are legal.
    let allowed = |choice: ModelChoice| {
        if choice.reference.provider == "fiatlux" {
            Err((
                EXIT_CONFIG,
                t(
                    language,
                    "Fiatlux requires an enabled build and explicit -m fiatlux/default",
                    "Fiatlux 需要启用此功能的构建并显式传入 -m fiatlux/default",
                )
                .into(),
            ))
        } else if choice.model.delegate_allowed {
            Ok(choice)
        } else {
            Err((
                EXIT_CONFIG,
                match language {
                    Language::English => format!("delegation is disabled for `{}` in Settings", choice.reference),
                    Language::Chinese => format!("设置中已禁止委派使用 `{}`", choice.reference),
                },
            ))
        }
    };
    if let Some(explicit) = explicit {
        let Some(reference) = ModelRef::parse(explicit) else {
            return Err((
                EXIT_USAGE,
                match language {
                    Language::English => {
                        format!("--model must be <CONNECTION>/<MODEL>, got `{explicit}`")
                    }
                    Language::Chinese => {
                        format!("--model 必须是 <CONNECTION>/<MODEL>，收到 `{explicit}`")
                    }
                },
            ));
        };
        return resolve_model(connections, &reference)
            .map_err(|error| (exit_for_model_error(&error), model_error_text(&error, language)))
            .and_then(allowed);
    }
    if let Some(configured) = config.default_model.as_deref() {
        let Some(reference) = ModelRef::parse(configured) else {
            return Err((
                EXIT_CONFIG,
                match language {
                    Language::English => {
                        format!("config.json default_model `{configured}` is not <CONNECTION>/<MODEL>")
                    }
                    Language::Chinese => {
                        format!("config.json 的 default_model `{configured}` 不是 <CONNECTION>/<MODEL>")
                    }
                },
            ));
        };
        return resolve_model(connections, &reference)
            .map_err(|error| {
                (
                    EXIT_CONFIG,
                    format!(
                        "{} {}",
                        t(language, "config.json default_model:", "config.json default_model：",),
                        model_error_text(&error, language)
                    ),
                )
            })
            .and_then(allowed);
    }
    first_available_model(connections).ok_or_else(|| {
        (
            EXIT_CONFIG,
            t(
                language,
                "no local model is connected; add an API key in Settings or pass an API-key environment variable, then run `barehand -h` to see the list",
                "没有可用的本地模型；请在设置中添加 API 密钥或设置 API 密钥环境变量，然后运行 `barehand -h` 查看列表",
            )
            .into(),
        )
    }).and_then(allowed)
}

fn model_error_text(error: &ModelResolveError, language: Language) -> String {
    match error {
        ModelResolveError::UnknownConnection(connection) => match language {
            Language::English => {
                format!("unknown connection `{connection}`; run `barehand -h` for the local model list")
            }
            Language::Chinese => format!("未知连接 `{connection}`；运行 `barehand -h` 查看本地模型列表"),
        },
        ModelResolveError::NotConnected { connection, reason } => {
            let reason = match (language, reason.as_str()) {
                (Language::Chinese, "this sign-in is not available in this build") => "此版本不提供该登录方式",
                (Language::Chinese, "this connection is disabled") => "此连接已停用",
                (Language::Chinese, "this connection has no API base URL") => "此连接没有 API 地址",
                (Language::Chinese, "this connection needs an API key") => "此连接需要 API 密钥",
                (Language::Chinese, "this connection is not ready") => "此连接尚未就绪",
                (_, other) => other,
            };
            match language {
                Language::English => format!("connection `{connection}` is not ready: {reason}"),
                Language::Chinese => format!("连接 `{connection}` 未就绪：{reason}"),
            }
        }
        ModelResolveError::Empty => match language {
            Language::English => "no model was named".to_owned(),
            Language::Chinese => "未指定模型".to_owned(),
        },
    }
}

fn status_text(status: TurnStatus, language: Language) -> &'static str {
    match (status, language) {
        (TurnStatus::Replied, Language::English) => "replied",
        (TurnStatus::Replied, Language::Chinese) => "成功回复",
        (TurnStatus::Error, Language::English) => "error",
        (TurnStatus::Error, Language::Chinese) => "错误",
        (TurnStatus::Interrupted, Language::English) => "interrupted",
        (TurnStatus::Interrupted, Language::Chinese) => "已中断",
        (TurnStatus::ContextFull, Language::English) => "context full",
        (TurnStatus::ContextFull, Language::Chinese) => "上下文已满",
        (TurnStatus::Refused, Language::English) => "refused",
        (TurnStatus::Refused, Language::Chinese) => "被拒绝",
    }
}

fn exit_for_model_error(error: &ModelResolveError) -> i32 {
    match error {
        ModelResolveError::Empty => EXIT_USAGE,
        ModelResolveError::UnknownConnection(_) | ModelResolveError::NotConnected { .. } => EXIT_CONFIG,
    }
}

fn session_id_for(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("delegate");
    let parent = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("delegate");
    format!("{parent}-{stem}")
}

/// The journal the runtime writes beside a transcript is `log/journal.jsonl` in the transcript's
/// folder. Delegate always runs in that layout, whether the transcript belongs to a managed session
/// or is an external file.
fn session_journal_for_transcript(transcript: &Path) -> Option<PathBuf> {
    transcript
        .parent()
        .map(|dir| barehand_core::session::SessionFiles::new(dir).journal())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_reporter_releases_lease_on_drop() {
        let paths = Paths::rooted(std::env::temp_dir().join(format!("barehand-progress-{}", std::process::id())));
        let lease = instance_cap::acquire(&paths, 8).unwrap();
        let reporter = ProgressReporter::new(lease, DelegateProgress::default()).unwrap();
        reporter.phase(DelegatePhase::Connecting);
        thread::sleep(Duration::from_millis(650));
        assert_eq!(
            instance_cap::active_delegates(&paths).unwrap()[0].progress.phase,
            DelegatePhase::Connecting
        );
        drop(reporter);
        assert!(instance_cap::active_delegates(&paths).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(paths.root());
    }

    #[test]
    fn activity_events_omit_payloads_and_retry_error_bodies() {
        let mut progress = DelegateProgress::default();
        update_progress_event(
            &mut progress,
            &AgentEvent::ToolCall {
                started_at: std::time::Instant::now(),
                id: "call".into(),
                name: "shell".into(),
                arguments: "SECRET args".into(),
                args: serde_json::json!({"command": "SECRET command", "description": "Run checks"}),
            },
        );
        assert_eq!(progress.phase, DelegatePhase::Tool);
        assert_eq!(progress.tool_description, "Run checks");
        update_progress_event(
            &mut progress,
            &AgentEvent::ToolOutput {
                replace_from: None,
                id: "call".into(),
                text: "SECRET output".into(),
            },
        );
        assert_eq!(progress.tool_description, "Run checks");
        update_progress_event(
            &mut progress,
            &AgentEvent::Retrying {
                started_at: std::time::Instant::now(),
                retry: 4,
                delay_ms: 5000,
                message: "SECRET error".into(),
            },
        );
        assert_eq!(progress.phase, DelegatePhase::Retrying);
        assert_eq!(progress.retry, 4);
        let now = (barehand_core::time::now_unix() * 1000.0) as u64;
        assert!((now..=now + 5000).contains(&progress.retry_at_ms));
        update_progress_event(
            &mut progress,
            &AgentEvent::TextDelta {
                text: "SECRET reply".into(),
            },
        );
        assert_eq!(progress.phase, DelegatePhase::Replying);
        assert_eq!(progress.retry, 0);
        assert!(!serde_json::to_string(&progress).unwrap().contains("SECRET"));
    }

    #[test]
    fn activity_links_only_managed_session_transcripts() {
        let paths = Paths::rooted(std::env::temp_dir().join("barehand-activity-links"));
        assert_eq!(
            managed_session_id(&paths, &paths.sessions_dir().join("managed").join("transcript.json")),
            Some("managed".into())
        );
        assert_eq!(
            managed_session_id(&paths, &paths.root().join("outside").join("transcript.json")),
            None
        );
        assert_eq!(
            managed_session_id(&paths, &paths.sessions_dir().join("managed").join("other.json")),
            None
        );
    }

    #[test]
    fn disabled_models_cannot_be_selected_explicitly_or_by_default() {
        let mut cfg = Config::default();
        let mut connection = barehand_core::models::ConnectionConfig {
            api_base: Some("http://127.0.0.1:9000/v1".into()),
            ..Default::default()
        };
        let mut model: barehand_core::models::ModelEntry = serde_json::from_str(r#"{"id":"mine"}"#).unwrap();
        assert!(model.delegate_allowed);
        model.delegate_allowed = false;
        connection.models.push(model);
        cfg.connections.insert("custom".into(), connection);
        cfg.default_model = Some("custom/mine".into());
        let connections = resolve_connections(&cfg);
        for explicit in [Some("custom/mine"), None] {
            let (code, reason) = resolve_choice(&cfg, &connections, explicit, Language::English).unwrap_err();
            assert_eq!(code, EXIT_CONFIG);
            assert!(reason.contains("delegation is disabled"));
        }
        assert!(resolve_model(&connections, &cfg.default_model().unwrap()).is_ok());
    }

    #[test]
    fn local_file_names_never_resolve_via_a_custom_connection() {
        let mut cfg = Config::default();
        cfg.connections.insert(
            "fiatlux".into(),
            barehand_core::models::ConnectionConfig {
                api_base: Some("http://127.0.0.1:9000/v1".into()),
                service: Some("custom".into()),
                ..Default::default()
            },
        );
        let connections = resolve_connections(&cfg);
        for id in ["fiatlux/model.gguf", "fiatlux/default", "fiatlux/subdir/name"] {
            assert!(resolve_choice(&cfg, &connections, Some(id), Language::English).is_err());
        }
    }

    #[cfg(feature = "fiatlux")]
    #[test]
    fn local_delegate_rejects_missing_or_invalid_gguf() {
        let root = crate::test_support::temp_dir("local-delegate");
        let paths = Paths::rooted(root.clone());
        let load = || local_delegate(&paths, None, &CancelToken::new(), Language::English).0;
        assert_eq!(load(), EXIT_CONFIG);
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::write(root.join("models/bad.gguf"), b"GGUF").unwrap();
        assert_eq!(load(), EXIT_CONFIG);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delegate_diagnostics_follow_the_language() {
        let english = model_error_text(&ModelResolveError::UnknownConnection("nope".into()), Language::English);
        assert!(english.contains("unknown connection"), "{english}");
        let chinese = model_error_text(&ModelResolveError::UnknownConnection("nope".into()), Language::Chinese);
        assert!(chinese.contains("未知连接"), "{chinese}");
        let not_ready = model_error_text(
            &ModelResolveError::NotConnected {
                connection: "copilot".into(),
                reason: "this connection needs an API key".into(),
            },
            Language::Chinese,
        );
        assert!(not_ready.contains("连接 `copilot` 未就绪"), "{not_ready}");
        assert!(not_ready.contains("此连接需要 API 密钥"), "{not_ready}");
        assert_eq!(status_text(TurnStatus::Replied, Language::Chinese), "成功回复");
        assert_eq!(status_text(TurnStatus::Refused, Language::English), "refused");
    }

    #[test]
    fn the_context_journal_follows_the_transcript_files_layout() {
        let root = PathBuf::from(r"C:\barehand\sessions\s-1");
        assert_eq!(
            session_journal_for_transcript(&root.join("transcript.json")),
            Some(root.join("log").join("journal.jsonl"))
        );
    }

    #[test]
    fn failure_text_is_flattened_to_one_short_plain_line() {
        assert_eq!(flatten_error_line("simple message"), "simple message");
        assert_eq!(
            flatten_error_line("first line\nsecond line\r\n\tthird"),
            "first line second line third"
        );
        assert_eq!(
            flatten_error_line("the checkpoint failed: details\u{0}here"),
            "the checkpoint failed: details here"
        );
        // An existing prefix is not doubled.
        assert_eq!(flatten_error_line("barehand: already prefixed"), "already prefixed");
        // Long text is clipped to 500 characters and stays one line.
        let long = "word ".repeat(200);
        let line = flatten_error_line(&long);
        assert!(line.chars().count() <= 500, "{}", line.chars().count());
        assert!(!line.contains('\n'));
        assert!(!line.is_empty());
    }

    #[test]
    fn a_delegate_failure_reports_a_nonzero_code() {
        // The transcript does not exist: the command fails before touching the model.
        let dir = std::env::temp_dir().join(format!("barehand-delegate-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::rooted(dir.join("root"));
        let config = Config::default();
        let args = DelegateArgs {
            parent_id: None,
            transcript: dir.join("missing.json").to_string_lossy().into_owned(),
            model: None,
            effort: None,
        };
        let mut console = Console::attach();
        let code = run(&args, &config, &paths, &mut console, &CancelToken::new());
        assert_ne!(code, EXIT_OK, "a missing transcript must fail");
        assert_ne!(code, EXIT_INTERRUPTED);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
