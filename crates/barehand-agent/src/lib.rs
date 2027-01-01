//! The agent runtime: one loop that sends the conversation, runs the shell tool, appends results,
//! keeps the editable transcript and meters the run.
//!
//! The runtime is transport-agnostic: a [`TurnConfig`] carries an `Arc<dyn Transport>`, so tests
//! script model streams without opening a socket. A real GUI session and `barehand -d` use the very
//! same loop; only how the caller starts a turn and consumes [`AgentEvent`]s differs.

pub mod context;
pub mod history;
pub mod hooks;
mod runtime;
mod snapshots;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use barehand_core::CancelToken;
use barehand_core::config::{HooksConfig, ProgressUpdates, ShellEnvironmentPolicy, TokenEstimation};
use barehand_core::models::{ApiStyle, InputType};
use barehand_core::script::ShellInstance;
use barehand_http::{HttpTimeouts, RetryPolicy, Transport};
use barehand_provider::{ToolSpec, Usage};
use serde_json::Value;

pub use runtime::{FileStamp, RewindRecovery, clock_tool_name, current_stamp, file_identity, sleep_duration};

/// A picture attached to a user message.
#[derive(Debug, Clone)]
pub struct UserImage {
    /// File name under the session's `images/` folder, used in the journal.
    pub file_name: String,
    /// `data:` URI stored in the transcript and sent to the model.
    pub data_uri: String,
    /// Provider detail hint (`auto`, `low`, `high`).
    pub detail: String,
}

/// An audio clip attached to a user message.
#[derive(Debug, Clone)]
pub struct UserAudio {
    /// File name under the session's `audio/` folder, used in the journal.
    pub file_name: String,
    /// Original display name.
    pub name: String,
    /// `data:` URI stored in the transcript and sent to a full-modality model.
    pub data_uri: String,
    /// File format sent beside the data URI (`wav`, `mp3`, ...).
    pub format: String,
    /// Local path kept so a protocol or non-full model can fall back to an ordinary file.
    pub path: Option<String>,
}

/// A message typed while a turn is working. The runtime places it in the transcript before its
/// next model call, or the host treats it as a follow-up when the turn ends first.
#[derive(Debug, Clone, Default)]
pub struct SteerMessage {
    /// Host-assigned id, echoed in `AgentEvent::UserSteer` so the host can drop the waiting row.
    /// (`app.rs` uses the same `u64` id as `WaitingMessage.id`.)
    pub id: u64,
    /// The person's original message text, without any attachment block. This is what the journal
    /// `steer` line and `AgentEvent::UserSteer` show; the model receives it followed by
    /// `attachments_text`.
    pub text: String,
    /// File blocks and fallback path notes for the model (attached file contents, or the paths of
    /// images/audio the model cannot take natively). Already formatted by the host; appended to
    /// `text` with a blank line before the message enters the transcript.
    pub attachments_text: String,
    /// Native image parts for the transcript (each already carries its stored file name).
    pub images: Vec<UserImage>,
    /// Native audio parts, when the model takes audio directly.
    pub audio: Vec<UserAudio>,
    /// Display names of the attached files, for the journal's steer line.
    pub files: Vec<String>,
}

/// A turn's steering mailbox. Sleep only observes the queue; acknowledging a message
/// still requires the normal transcript commit before the next model request.
#[derive(Default)]
pub struct SteerQueue {
    cancel: CancelToken,
    messages: Mutex<Vec<SteerMessage>>,
}

impl SteerQueue {
    pub fn cancellation(&self) -> &CancelToken {
        &self.cancel
    }

    pub fn push(&self, message: SteerMessage) {
        self.messages().push(message);
        self.cancel.wake();
    }

    pub fn is_empty(&self) -> bool {
        self.messages().is_empty()
    }

    fn messages(&self) -> std::sync::MutexGuard<'_, Vec<SteerMessage>> {
        self.messages.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// How a run starts.
#[derive(Debug, Clone)]
pub enum Start {
    /// Append a new user message before the first model call (GUI turn).
    NewUser {
        /// Message text.
        text: String,
        /// Attached images.
        images: Vec<UserImage>,
    },
    /// Send the transcript as it exists (headless delegate).
    Existing,
    /// Continue the saved conversation at the specified failed journal receipt, without new input.
    Retry { failed_at: f64 },
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    /// The model answered without requesting a tool.
    Replied,
    /// The provider, transport or runtime failed.
    Error,
    /// A person or the parent stopped the run.
    Interrupted,
    /// The conversation does not fit the model's context window.
    ContextFull,
    /// A safety classifier refused the response.
    Refused,
}

impl TurnStatus {
    /// The string stored in journal `turn_end` events.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Replied => "replied",
            Self::Error => "error",
            Self::Interrupted => "interrupted",
            Self::ContextFull => "context_full",
            Self::Refused => "refused",
        }
    }

    /// The process exit code for headless delegation.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Replied => 0,
            Self::Interrupted => 130,
            Self::Error | Self::ContextFull | Self::Refused => 5,
        }
    }
}

/// Events the host draws or records as they happen.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// A new input passed local preflight and entered this turn's history. Before this
    /// acknowledgement the desktop still owns the original draft for failure recovery.
    InputAccepted,
    /// A manual context trim completed at a safe boundary. `Ok(false)` is a no-op.
    ContextTrimmed(Result<bool, String>),
    /// One model call began.
    TurnStarted {
        /// Session-wide model-call number.
        model_call: u32,
        /// Only the journal prefix through this byte belongs to earlier calls.
        journal_bytes: Option<u64>,
    },
    /// A transient failure; the host must discard any partial text from the previous attempt.
    Retrying {
        /// Retry number (1 means the first retry).
        retry: u32,
        /// Worker clock at the start of the backoff, before the event waits in the UI queue.
        started_at: std::time::Instant,
        /// How long the loop will wait before trying again.
        delay_ms: u64,
        /// Safe provider or transport detail.
        message: String,
    },
    /// Answer text arrived.
    TextDelta {
        /// New text.
        text: String,
    },
    /// Hidden reasoning arrived.
    ReasoningDelta {
        /// New reasoning text.
        text: String,
    },
    /// A provider-generated reasoning summary arrived.
    ReasoningSummaryDelta {
        /// New summary text.
        text: String,
        /// Number of summary phases received in this call so far.
        phases: usize,
    },
    /// Provisional count reported during generation, never added to session totals.
    OutputTokens { tokens: u64 },
    /// The model is still writing arguments. No tool has been dispatched.
    ToolPreparing { name: String },
    /// The model requested a tool.
    ToolCall {
        /// Call id.
        id: String,
        /// Tool name.
        name: String,
        /// Worker clock, before dispatch to the UI.
        started_at: std::time::Instant,
        /// Raw argument JSON.
        arguments: String,
        /// Parsed arguments, or null when they were not valid JSON.
        args: serde_json::Value,
    },
    /// Live output chunk from a running tool.
    ToolOutput {
        /// Call id.
        id: String,
        /// Byte offset into previous UTF-8 output. None appends without replacement.
        replace_from: Option<usize>,
        /// Decoded replacement suffix; an empty string can delete transient output.
        text: String,
    },
    /// A tool finished.
    ToolEnd {
        /// Call id.
        id: String,
        /// Tool name.
        name: String,
        /// Exit code, when the process ended by itself.
        exit_code: Option<i32>,
        /// A stop killed it.
        killed: bool,
        /// A person or parent stopped it.
        cancelled: bool,
        sleep_end: Option<barehand_core::session::SleepEnd>,
        /// Wall-clock seconds.
        duration_s: f64,
        /// Characters in the displayed result.
        chars: usize,
        /// Output file relative to the session folder.
        output_path: Option<String>,
        /// Complete displayed result for this card.
        result: String,
    },
    /// Usage for one model call and the running session totals.
    Step {
        /// Session-wide model-call number.
        model_call: u32,
        /// This call's usage.
        usage: Usage,
        /// Cumulative input tokens.
        cumulative_input: u64,
        /// Cumulative cached input tokens.
        cumulative_cached: u64,
        /// Cumulative output tokens.
        cumulative_output: u64,
    },
    /// A nonfatal note (for example, a transcript edit that could not be parsed).
    Notice {
        /// Safe text.
        text: String,
    },
    /// A steering message typed while the model worked has been added to the transcript.
    UserSteer {
        /// Host-assigned id.
        id: u64,
        /// Message text.
        text: String,
    },
    /// The run ended. Exactly one of these is emitted on every path.
    TurnEnd {
        /// Outcome.
        status: TurnStatus,
        /// Explanation for errors or refusals; empty when not applicable.
        summary: String,
        /// Final assistant text, when the reply ended the run.
        final_text: String,
    },
}

/// Builds the one-time first-message `<context>` block only when the transcript actually needs it.
pub type FirstMessageContext = Arc<dyn Fn() -> String + Send + Sync>;

/// Optional, cancellable connection setup on the turn worker. The host can
/// exchange a sign-in token here without blocking window input or painting.
pub type ConnectionSetup = Arc<dyn Fn(&mut TurnConfig, &CancelToken) -> Result<(), String> + Send + Sync>;

/// Runs a tool call the shell tool does not own; returns the text the model receives.
pub type CustomTool = Arc<dyn Fn(&str, &Value) -> String + Send + Sync>;
/// Runs before a shell-tool command; `Some(reason)` blocks it.
pub type PreBashHook = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Observes a finished shell-tool command with its description, exit code and duration.
pub type PostBashHook = Arc<dyn Fn(&str, i32, f64) + Send + Sync>;

/// A complete model-facing configuration for the next step of a running turn. The host sends this
/// when the person changes model while a turn is working; the loop applies it before the next
/// request, never to the request already on the wire.
#[derive(Clone)]
pub struct ModelUpdate {
    pub setup: Option<ConnectionSetup>,
    pub service_id: String,
    pub style: ApiStyle,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub context_window: u32,
    pub max_output_tokens: Option<u32>,
    /// The new model's input type; drives the transcript's system prompt.
    pub input_type: InputType,
    pub effort: Option<String>,
    /// Replace the catalogue at the same request boundary as the effort.
    pub tools: Vec<ToolSpec>,
    pub extra_body: Vec<(String, Value)>,
    /// Try a turn-local WebSocket on Responses endpoints.
    pub supports_websockets: bool,
    pub extra_headers: Vec<(String, String)>,
    pub url: Option<String>,
    pub cache_keepalive_s: u64,
    pub cache_keepalive_max: Option<u32>,
    /// Visible process note recorded with the switch. `None` applies silently (for example an
    /// effort-only change).
    pub notice: Option<String>,
}

/// One manual trim at a time, scoped to one running turn. Closing and taking the
/// last request are one operation: a click racing turn completion cannot disappear.
#[derive(Clone, Default)]
pub struct TrimRequests(Arc<Mutex<TrimState>>);

#[derive(Default, PartialEq, Eq)]
enum TrimState {
    #[default]
    Ready,
    Pending,
    Closed,
}

impl TrimRequests {
    fn state(&self) -> std::sync::MutexGuard<'_, TrimState> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Whether this turn can accept another request.
    pub fn ready(&self) -> bool {
        *self.state() == TrimState::Ready
    }

    /// Queue a trim without interrupting a provider request or an in-flight tool batch.
    pub fn request(&self) -> bool {
        let mut state = self.state();
        if *state != TrimState::Ready {
            return false;
        }
        *state = TrimState::Pending;
        true
    }

    /// Compare the identity of two turns, not their transient request state.
    pub fn same_turn(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    // Seal an idle mailbox atomically on the last boundary. A pending request
    // stays pending throughout the write, even at shutdown: a panic must not
    // turn it into a silently acknowledged request.
    fn begin_trim(&self, closing: bool) -> bool {
        let mut state = self.state();
        if closing && *state == TrimState::Ready {
            *state = TrimState::Closed;
        }
        *state == TrimState::Pending
    }

    fn finish_trim(&self, closing: bool) {
        *self.state() = if closing { TrimState::Closed } else { TrimState::Ready };
    }

    /// Close at the outer turn boundary, including failed launch and panic recovery.
    /// Safe to call again after normal completion. A leftover request gets one receipt.
    pub fn close_unserved(&self) -> Option<AgentEvent> {
        let unserved = std::mem::replace(&mut *self.state(), TrimState::Closed) == TrimState::Pending;
        unserved.then(|| AgentEvent::ContextTrimmed(Err("The turn ended before context could be trimmed.".into())))
    }
}

/// Everything one run needs. Secrets stay in memory and are never logged.
#[derive(Clone)]
pub struct TurnConfig {
    /// Transcript file to read, edit and atomically save.
    pub transcript_path: PathBuf,
    /// Shell tool working directory.
    pub cwd: PathBuf,
    /// A lazy one-time first-message `<context>` block (environment + whether the trusted project
    /// has an `AGENTS.md`). The runtime calls it only when the first user message lacks a context
    /// block; later turns never call it.
    pub first_message_context: Option<FirstMessageContext>,
    /// Consumed once before sending to the selected connection, not on every retry.
    pub setup: Option<ConnectionSetup>,
    /// Session id in the data directory (also exported as `BAREHAND_SESSION`).
    pub session_id: String,
    /// Connection id, for diagnostics and step events.
    pub service_id: String,
    /// Wire API.
    pub style: ApiStyle,
    /// Base URL.
    pub base_url: String,
    /// API key, when this connection has one.
    pub api_key: Option<String>,
    /// Model id.
    pub model: String,
    /// The resolved model's context window in tokens, when the catalogue knows it. Used for the
    /// system prompt's context size and the context-full pre-check; never for automatic trimming.
    pub context_window: Option<u32>,
    /// The resolved model's input tier, which chooses the system prompt's modality instructions.
    pub input_type: InputType,
    pub token_estimation: TokenEstimation,
    /// GUI preference snapshotted for this turn; independent delegates stay quiet.
    pub progress_updates: ProgressUpdates,
    /// Native audio clips attached to this turn's new user message.
    pub new_user_audio: Vec<UserAudio>,
    /// Reasoning effort.
    pub effort: Option<String>,
    /// Extra top-level request-body fields the connection's settings add.
    pub extra_body: Vec<(String, serde_json::Value)>,
    /// Try a turn-local WebSocket on Responses endpoints.
    pub supports_websockets: bool,
    /// Output token ceiling.
    pub max_output_tokens: Option<u32>,
    /// Extra HTTP headers.
    pub extra_headers: Vec<(String, String)>,
    /// Optional cache key for the Responses API.
    pub prompt_cache_key: Option<String>,
    /// Optional per-turn control shared with the host. Use a fresh handle for each turn.
    pub trim_requests: Option<TrimRequests>,
    /// A slot the host can fill to change the model and connection before the loop's next model
    /// call. The running turn clones this shared handle, so its next request sees the latest value.
    pub model_updates: Option<Arc<Mutex<Option<ModelUpdate>>>>,
    /// The tools offered to the model this turn. The shell tool is normally first.
    pub tools: Vec<ToolSpec>,
    /// A complete request URL that replaces `base_url` plus the style's endpoint.
    pub url: Option<String>,
    /// Called for a tool call whose name is not `shell`, when the turn offers extra tools. The
    /// returned text becomes the tool result.
    pub custom_tool: Option<CustomTool>,
    /// The interpreter selected by the person.
    pub engine: Option<ShellInstance>,
    /// The interactive PowerShell terminal shared with the person, when one is open. The shell tool
    /// runs its commands there so the person can type alongside the model; `None` keeps the
    /// per-command runner (headless delegate).
    pub shared_shell: Option<std::sync::Arc<dyn barehand_shell::SharedShell>>,
    /// Environment overrides for the shell tool's child process. The shell tool injects the
    /// running executable's path into PowerShell's `barehand` function, so the model can run
    /// `barehand -h` without an environment variable.
    pub shell_env: Vec<(String, String)>,
    /// Run before each shell-tool command; `Some(reason)` blocks the command.
    pub pre_bash_hook: Option<PreBashHook>,
    /// Observational hook run after each shell-tool command attempt.
    pub post_bash_hook: Option<PostBashHook>,
    /// Optional filter for shell-tool child environments.
    pub shell_env_policy: Option<ShellEnvironmentPolicy>,
    /// Retry policy for transient failures.
    pub retry: RetryPolicy,
    /// HTTP request retries before stream output starts; `None` uses `retry.max_attempts`.
    pub request_max_retries: Option<u32>,
    /// The host discards provisional deltas on `Retrying`. Append-only clients must leave this off.
    pub resettable_stream: bool,
    /// Stream retries after output started or a stream truncated; `None` uses `retry.max_attempts`.
    pub stream_max_retries: Option<u32>,
    /// Anthropic only: refresh the prompt cache this many seconds after the last request began
    /// while a command runs; `0` disables it.
    pub cache_keepalive_s: u64,
    /// Most refreshes during one command; `None` uses the default limit.
    pub cache_keepalive_max: Option<u32>,
    /// Optional cap on accumulated retry waits for one model call.
    pub retry_budget: Option<Duration>,
    /// Keep retrying a remote connection failure until cancelled or the retry budget is spent.
    pub unbounded_connection_retries: bool,
    /// Base wait for an unbounded connection retry; tests shorten it.
    connection_retry_base_delay: Duration,
    /// Phase timeouts for HTTP.
    pub timeouts: HttpTimeouts,
    /// The HTTP transport.
    pub transport: Arc<dyn Transport>,
}

impl TurnConfig {
    /// Start with ordinary HTTP timeouts and retry policy. The host opts in to each tool.
    pub fn base(
        transcript_path: PathBuf,
        cwd: PathBuf,
        session_id: String,
        style: ApiStyle,
        base_url: String,
        model: String,
        transport: Arc<dyn Transport>,
    ) -> Self {
        Self {
            transcript_path,
            cwd,
            first_message_context: None,
            setup: None,
            session_id,
            service_id: String::new(),
            style,
            base_url,
            api_key: None,
            model,
            context_window: None,
            input_type: InputType::TextImages,
            token_estimation: TokenEstimation::default(),
            progress_updates: ProgressUpdates::Off,
            new_user_audio: Vec::new(),
            effort: None,
            extra_body: Vec::new(),
            supports_websockets: false,
            max_output_tokens: None,
            extra_headers: Vec::new(),
            prompt_cache_key: None,
            trim_requests: None,
            model_updates: None,
            tools: Vec::new(),
            url: None,
            custom_tool: None,
            engine: None,
            shared_shell: None,
            shell_env: Vec::new(),
            pre_bash_hook: None,
            post_bash_hook: None,
            shell_env_policy: None,
            retry: RetryPolicy::default(),
            request_max_retries: None,
            stream_max_retries: None,
            resettable_stream: false,
            cache_keepalive_s: 240,
            cache_keepalive_max: None,
            retry_budget: None,
            unbounded_connection_retries: false,
            connection_retry_base_delay: Duration::from_secs(5),
            timeouts: HttpTimeouts::default(),
            transport,
        }
    }

    /// Apply the person's request/stream retry limits, stream idle timeout and retry-wait budget.
    pub fn set_network_limits(
        &mut self,
        request_max_retries: u32,
        stream_max_retries: u32,
        stream_idle_timeout_ms: u32,
        retry_budget_s: Option<f64>,
        unbounded_connection_retries: bool,
    ) {
        self.request_max_retries = Some(request_max_retries.min(100));
        self.stream_max_retries = Some(stream_max_retries.min(100));
        self.timeouts.idle_ms = stream_idle_timeout_ms.clamp(1_000, 86_400_000);
        self.retry_budget = retry_budget_s
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .map(|seconds| Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX));
        self.unbounded_connection_retries = unbounded_connection_retries;
    }

    /// Attach the user-configured lifecycle hooks. Returns the runner the host uses for the
    /// `on_session_start` and `post_turn` events around the run; `pre_bash` and `post_bash`
    /// callbacks are installed on this configuration.
    pub fn attach_hooks(&mut self, hooks: HooksConfig) -> Arc<hooks::HookRunner> {
        let runner = Arc::new(hooks::HookRunner::new(hooks, &self.session_id, &self.cwd));
        if !runner.is_empty() {
            let pre = Arc::clone(&runner);
            self.pre_bash_hook = Some(Arc::new(move |command: &str| pre.pre_bash(command)));
            let post = Arc::clone(&runner);
            self.post_bash_hook = Some(Arc::new(move |command: &str, exit_code: i32, duration_s: f64| {
                post.post_bash(command, exit_code, duration_s);
            }));
        }
        runner
    }
}

/// The result of one run.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    /// How it ended.
    pub status: TurnStatus,
    /// Error/refusal explanation; empty when the model replied.
    pub summary: String,
    /// Final reply, when there was one.
    pub final_text: String,
    /// Model calls made during this run.
    pub model_calls: u32,
}

/// A reusable template can be passed by reference; one-shot callers should move the
/// configuration so the runtime can consume media buffers without duplicating them.
impl From<&TurnConfig> for TurnConfig {
    fn from(config: &TurnConfig) -> Self {
        config.clone()
    }
}

/// Run the loop on the current transcript. See the module docs.
pub fn run_turn(
    config: impl Into<TurnConfig>,
    start: Start,
    cancel: &CancelToken,
    emit: &mut dyn FnMut(AgentEvent),
) -> TurnOutcome {
    runtime::run_turn(config.into(), start, cancel, None, emit)
}

/// Run the loop and accept messages typed while it works for its next model call.
pub fn run_turn_with_steer(
    config: impl Into<TurnConfig>,
    start: Start,
    steer: &SteerQueue,
    emit: &mut dyn FnMut(AgentEvent),
) -> TurnOutcome {
    runtime::run_turn(config.into(), start, steer.cancellation(), Some(steer), emit)
}

/// A deterministic 32-hex cache key derived from a session id. Not a security hash.
pub fn prompt_cache_key(session_id: &str) -> String {
    let mut low: u64 = 0xcbf2_9ce4_8422_2325;
    let mut high: u64 = 0x9e37_79b9_7f4a_7c15;
    for (index, byte) in session_id.as_bytes().iter().enumerate() {
        low ^= u64::from(*byte);
        low = low.wrapping_mul(0x0000_0100_0000_01B3);
        high = high.rotate_left(7) ^ (u64::from(*byte) << ((index % 8) * 8));
        high = high.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    format!("{low:016x}{high:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_keys_are_32_hex_and_stable() {
        let a = prompt_cache_key("session-one");
        let b = prompt_cache_key("session-one");
        let c = prompt_cache_key("session-two");
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(a, b);
        assert_ne!(a, c);
    }
}
