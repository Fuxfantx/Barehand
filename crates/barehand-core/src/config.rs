//! User settings (`%USERPROFILE%\.barehand\config.json`).
//!
//! Secrets never live here. A connection may name an environment variable, and a key saved from
//! the interface lives in Windows Credential Manager under the connection id.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::models::{ApiStyle, ConnectionConfig};
use crate::paths::{Paths, atomic_write};

/// Colour scheme preference.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// Follow Windows' light/dark setting.
    #[default]
    System,
    /// Force the light palette.
    Light,
    /// Force the dark palette.
    Dark,
}

/// Power behavior while tasks are running and the user is away.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LeaveMode {
    /// Normal Windows sleep and display timeout behavior.
    #[default]
    Off,
    /// Keep the system awake; the display may turn off.
    PreventSleep,
    /// Keep both the system and the display on.
    KeepAwake,
}

/// Reading typeface preference.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum FontChoice {
    /// Segoe UI.
    #[default]
    System,
    /// Georgia.
    Serif,
    /// Consolas.
    Mono,
}

/// Spacing preference.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    /// FreeHand's normal spacing.
    #[default]
    Comfortable,
    /// Slightly tighter message spacing.
    Compact,
}

/// UI language.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum Language {
    /// English.
    #[default]
    #[serde(rename = "en")]
    English,
    /// Simplified Chinese.
    #[serde(rename = "zh-CN")]
    Chinese,
}

impl Language {
    /// The BCP 47 tag.
    pub fn tag(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Chinese => "zh-CN",
        }
    }
}

/// Notification channels.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Notifications {
    /// Show an in-app toast when a turn ends while the window is in the background.
    pub toast: bool,
    /// Flash the taskbar button when a turn ends while the window is unfocused.
    pub taskbar_flash: bool,
    /// Play a short notice sound. Off by default, matching FreeHand's silent default.
    pub sound: bool,
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            toast: true,
            taskbar_flash: true,
            sound: false,
        }
    }
}

/// Default seconds a lifecycle hook may run before it is stopped.
pub const HOOK_DEFAULT_TIMEOUT_S: f64 = 15.0;
/// Longest a lifecycle hook may run, in seconds.
pub const HOOK_MAX_TIMEOUT_S: f64 = 120.0;

/// One lifecycle hook. The command is run through the operating system's shell with the event as
/// JSON on stdin.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HookSpec {
    /// Command text.
    pub command: String,
    /// Seconds before the hook is stopped; `15` by default, clamped to `1..=120`.
    pub timeout_s: f64,
}

/// User-configured lifecycle hooks. These come only from the global user config, never a project.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct HooksConfig {
    /// Runs when a conversation is opened in this app run; observational.
    pub on_session_start: Vec<HookSpec>,
    /// Runs before each shell-tool command; a non-zero exit blocks the command.
    pub pre_bash: Vec<HookSpec>,
    /// Runs after each shell-tool command; observational.
    pub post_bash: Vec<HookSpec>,
    /// Runs after each turn; observational.
    pub post_turn: Vec<HookSpec>,
}

impl HooksConfig {
    /// The configured hooks for one event name.
    pub fn event(&self, event: &str) -> &[HookSpec] {
        match event {
            "on_session_start" => &self.on_session_start,
            "pre_bash" => &self.pre_bash,
            "post_bash" => &self.post_bash,
            "post_turn" => &self.post_turn,
            _ => &[],
        }
    }

    /// True when no hooks of any kind are configured.
    pub fn is_empty(&self) -> bool {
        self.on_session_start.is_empty()
            && self.pre_bash.is_empty()
            && self.post_bash.is_empty()
            && self.post_turn.is_empty()
    }
}

impl<'de> Deserialize<'de> for HooksConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(Self::from_value(&value))
    }
}

impl HooksConfig {
    fn from_value(value: &Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        Self {
            on_session_start: event_hooks(object.get("on_session_start")),
            pre_bash: event_hooks(object.get("pre_bash")),
            post_bash: event_hooks(object.get("post_bash")),
            post_turn: event_hooks(object.get("post_turn")),
        }
    }
}

fn event_hooks(value: Option<&Value>) -> Vec<HookSpec> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(parse_hook).collect(),
        Some(value) => parse_hook(value).into_iter().collect(),
        None => Vec::new(),
    }
}

fn parse_hook(value: &Value) -> Option<HookSpec> {
    match value {
        Value::String(command) => normalize_hook(command, HOOK_DEFAULT_TIMEOUT_S),
        Value::Object(object) => {
            let command = object.get("command").and_then(Value::as_str)?;
            let timeout_s = match object.get("timeout_s") {
                None | Some(Value::Null) => HOOK_DEFAULT_TIMEOUT_S,
                Some(Value::Number(number)) => number.as_f64().unwrap_or(HOOK_DEFAULT_TIMEOUT_S),
                Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(HOOK_DEFAULT_TIMEOUT_S),
                Some(_) => HOOK_DEFAULT_TIMEOUT_S,
            };
            normalize_hook(command, timeout_s)
        }
        _ => None,
    }
}

fn normalize_hook(command: &str, timeout_s: f64) -> Option<HookSpec> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    let timeout_s = if timeout_s.is_finite() {
        timeout_s.clamp(1.0, HOOK_MAX_TIMEOUT_S)
    } else {
        HOOK_DEFAULT_TIMEOUT_S
    };
    Some(HookSpec {
        command: command.to_owned(),
        timeout_s,
    })
}

/// Which environment variables shell-tool commands inherit.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum EnvInherit {
    /// Keep the whole process environment.
    #[default]
    All,
    /// Keep only the core operating-system variables.
    Core,
    /// Start with no variables.
    None,
}

/// Environment filter for shell-tool commands (`shell_environment_policy`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ShellEnvironmentPolicy {
    /// Inherit all, only the core set, or nothing.
    pub inherit: EnvInherit,
    /// When false, names matching `*KEY*`, `*SECRET*` and `*TOKEN*` are dropped.
    pub ignore_default_excludes: bool,
    /// Case-insensitive glob patterns to drop.
    pub exclude: Vec<String>,
    /// When non-empty, only names matching one of these patterns are kept.
    pub include_only: Vec<String>,
    /// Variables always added after filtering.
    pub set: BTreeMap<String, String>,
}

impl Default for ShellEnvironmentPolicy {
    fn default() -> Self {
        Self {
            inherit: EnvInherit::All,
            ignore_default_excludes: true,
            exclude: Vec::new(),
            include_only: Vec::new(),
            set: BTreeMap::new(),
        }
    }
}

/// The reference's default secret-looking excludes, applied only when asked.
const DEFAULT_ENV_EXCLUDES: &[&str] = &["*KEY*", "*SECRET*", "*TOKEN*"];

/// Variables kept by `inherit: "core"`. Windows needs its system roots and module path for
/// PowerShell to start; the POSIX names from the reference are kept as well.
const CORE_ENV: &[&str] = &[
    "APPDATA",
    "BAREHAND_HOME",
    "BAREHAND_SESSION",
    "BAREHAND_SHELL",
    "COMSPEC",
    "COMMONPROGRAMFILES",
    "HOMEDRIVE",
    "HOMEPATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOCALAPPDATA",
    "LOGNAME",
    "LOGONSERVER",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATH",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PSMODULEPATH",
    "SESSIONNAME",
    "SHELL",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TERM",
    "TMP",
    "TMPDIR",
    "TZ",
    "USER",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];

impl ShellEnvironmentPolicy {
    /// Whether a base-process variable is kept. `set` entries are added by the runner after this
    /// filter, so they are not part of this check.
    pub fn keeps(&self, name: &str) -> bool {
        let name = name.to_uppercase();
        let inherited = match self.inherit {
            EnvInherit::All => true,
            EnvInherit::Core => CORE_ENV.contains(&name.as_str()),
            EnvInherit::None => false,
        };
        if !inherited {
            return false;
        }
        if !self.ignore_default_excludes && DEFAULT_ENV_EXCLUDES.iter().any(|pattern| glob_match(pattern, &name)) {
            return false;
        }
        if self
            .exclude
            .iter()
            .any(|pattern| glob_match(&pattern.to_uppercase(), &name))
        {
            return false;
        }
        if !self.include_only.is_empty()
            && !self
                .include_only
                .iter()
                .any(|pattern| glob_match(&pattern.to_uppercase(), &name))
        {
            return false;
        }
        true
    }
}

/// Case-insensitive `*`, `?` and character-class glob used by the environment filter.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.to_uppercase().chars().collect();
    let text: Vec<char> = text.to_uppercase().chars().collect();
    let mut states = vec![false; text.len() + 1];
    states[0] = true;
    let mut index = 0;
    while index < pattern.len() {
        let mut next = vec![false; text.len() + 1];
        match pattern[index] {
            '*' => {
                while index + 1 < pattern.len() && pattern[index + 1] == '*' {
                    index += 1;
                }
                for position in 0..=text.len() {
                    next[position] = states[position] || (position > 0 && next[position - 1]);
                }
            }
            '?' => {
                next[1..=text.len()].copy_from_slice(&states[..text.len()]);
            }
            '[' => {
                if let Some((token, end)) = character_class(&pattern, index) {
                    for position in 1..=text.len() {
                        next[position] = states[position - 1] && token.matches(text[position - 1]);
                    }
                    states = next;
                    index = end + 1;
                    continue;
                }
                for position in 1..=text.len() {
                    next[position] = states[position - 1] && text[position - 1] == '[';
                }
            }
            literal => {
                for position in 1..=text.len() {
                    next[position] = states[position - 1] && text[position - 1] == literal;
                }
            }
        }
        states = next;
        index += 1;
    }
    states[text.len()]
}

struct CharacterClass {
    negated: bool,
    ranges: Vec<(char, char)>,
}

impl CharacterClass {
    fn matches(&self, character: char) -> bool {
        let found = self
            .ranges
            .iter()
            .any(|(low, high)| character >= *low && character <= *high);
        found != self.negated
    }
}

fn character_class(pattern: &[char], open: usize) -> Option<(CharacterClass, usize)> {
    let mut close = open + 1;
    while close < pattern.len() && pattern[close] != ']' {
        close += 1;
    }
    if close >= pattern.len() || close == open + 1 {
        return None;
    }
    let mut body = &pattern[open + 1..close];
    let negated = body.first().is_some_and(|ch| *ch == '!' || *ch == '^');
    if negated {
        body = &body[1..];
    }
    if body.is_empty() {
        return None;
    }
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < body.len() {
        if index + 2 < body.len() && body[index + 1] == '-' {
            if body[index] > body[index + 2] {
                return None;
            }
            ranges.push((body[index], body[index + 2]));
            index += 3;
        } else {
            ranges.push((body[index], body[index]));
            index += 1;
        }
    }
    Some((CharacterClass { negated, ranges }, close))
}

/// A project: a folder the sidebar groups sessions under.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Project {
    /// Absolute folder path.
    pub path: String,
    /// Sidebar label.
    pub name: String,
}

impl Project {
    /// Derive the label from the folder's final component.
    pub fn from_folder(folder: impl AsRef<Path>) -> Self {
        let path = folder.as_ref();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or("Project")
            .to_owned();
        Self {
            path: path.to_string_lossy().into_owned(),
            name,
        }
    }
}

/// Saved window geometry and pane sizes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WindowState {
    /// Outer width in physical pixels.
    pub width: u32,
    /// Outer height in physical pixels.
    pub height: u32,
    /// Saved x, when known.
    pub x: Option<i32>,
    /// Saved y, when known.
    pub y: Option<i32>,
    /// Whether the window was maximised.
    pub maximized: bool,
    /// Sidebar width in logical pixels; FreeHand clamps 210..=420.
    pub sidebar_width: f32,
    /// Whether the sidebar is shown.
    pub sidebar_visible: bool,
    /// Drawer width in logical pixels; FreeHand clamps 340..=900.
    pub drawer_width: f32,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 860,
            x: None,
            y: None,
            maximized: false,
            sidebar_width: 264.0,
            sidebar_visible: true,
            drawer_width: 500.0,
        }
    }
}

impl WindowState {
    /// Keep persisted sizes inside FreeHand's ranges.
    pub fn clamp(&mut self) {
        self.width = self.width.clamp(420, 16_384);
        self.height = self.height.clamp(480, 16_384);
        self.sidebar_width = self.sidebar_width.clamp(210.0, 420.0);
        self.drawer_width = self.drawer_width.clamp(340.0, 900.0);
    }
}

/// Sign-in settings for an HTTP MCP server that uses OAuth.
///
/// `client_id` is only needed when the server does not let clients register themselves (RFC 7591).
/// `client_secret` may name an environment variable, like the server's headers. A server that has
/// an `Authorization` header of its own never uses this.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct McpOAuthConfig {
    /// The OAuth client identifier to use instead of registering one.
    pub client_id: Option<String>,
    /// The client secret, or `${NAME}` for one kept in the environment.
    pub client_secret: Option<String>,
    /// The OAuth scopes to ask for; the server's own list when left out.
    pub scope: Option<String>,
}

/// One MCP server the person has set up. Servers live in the global config only; a project's
/// files can never add one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct McpServerConfig {
    /// A command that starts the server over standard input/output.
    pub command: Option<String>,
    /// Arguments for `command`.
    pub args: Vec<String>,
    /// Extra environment entries for a stdio server. `${NAME}` reads the parent environment.
    pub env: BTreeMap<String, String>,
    /// Working folder for a stdio server.
    pub cwd: Option<String>,
    /// A streamable-HTTP endpoint.
    pub url: Option<String>,
    /// Extra request headers for an HTTP server. `${NAME}` reads the parent environment.
    pub headers: BTreeMap<String, String>,
    /// Optional OAuth sign-in settings for an HTTP server.
    pub oauth: Option<McpOAuthConfig>,
}

impl McpServerConfig {
    /// Whether the entry names either a stdio command or an HTTP URL.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        self.url.as_deref().is_some_and(|url| !url.trim().is_empty())
            || self
                .command
                .as_deref()
                .is_some_and(|command| !command.trim().is_empty())
    }

    /// The one-line target shown in settings.
    #[must_use]
    pub fn describe(&self) -> String {
        if let Some(url) = self.url.as_deref().filter(|url| !url.trim().is_empty()) {
            return url.to_owned();
        }
        let mut line = self.command.clone().unwrap_or_default();
        for argument in &self.args {
            line.push(' ');
            line.push_str(argument);
        }
        line
    }
}

/// Everything persisted in `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Colour scheme preference.
    pub theme: ThemeMode,
    /// Interface language.
    pub language: Language,
    /// Keyboard shortcut overrides, keyed by action id; absent actions use the defaults.
    pub shortcuts: BTreeMap<String, String>,
    /// Reading typeface.
    pub font: FontChoice,
    /// Reading text size in points (conversations and the message box).
    pub font_size: f32,
    /// Spacing density.
    pub density: Density,
    /// Maximum simultaneously running `barehand -d` instances. Non-headless instances do not count.
    pub headless_max_instances: u32,
    /// Power behavior while GUI or headless tasks are running.
    pub leave_mode: LeaveMode,
    /// HTTP request retries for one model call, 0–100.
    pub request_max_retries: u32,
    /// Stream retries after response output has started (or a truncated stream), 0–100.
    pub stream_max_retries: u32,
    /// Anthropic: seconds after the last request begins at which a running command refreshes the
    /// prompt cache. `0` disables the refresh.
    pub cache_keepalive_s: u64,
    /// Anthropic: most refreshes during one command; `None` uses the default limit.
    pub cache_keepalive_max: Option<u32>,
    /// Milliseconds without response data before a stream is treated as stalled.
    pub stream_idle_timeout_ms: u32,
    /// Optional cap on accumulated retry waits for one model call, in seconds.
    pub retry_budget_s: Option<f64>,
    /// Keep retrying when a remote connection fails, until cancelled or the retry budget is spent.
    pub unbounded_connection_retries: bool,
    /// Notification channels.
    pub notifications: Notifications,
    /// Preferred editor for the workspace overview.
    pub editor: String,
    /// Per-service connection overrides, keyed by service id.
    pub connections: BTreeMap<String, ConnectionConfig>,
    /// `<connection>/<model-id>` for new conversations.
    pub default_model: Option<String>,
    /// Reasoning effort for new conversations, when the model takes one.
    pub default_effort: Option<String>,
    /// Projects pinned to the sidebar.
    pub projects: Vec<Project>,
    /// Project-scoped file suggestions only. Not workspace or snapshot roots.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub completion_folders: BTreeMap<String, Vec<String>>,
    /// Window geometry and pane sizes.
    pub window: WindowState,
    /// Last opened session id.
    pub last_session: Option<String>,
    /// Prompt sent by Ctrl+Enter when the composer is empty and the Side Chat lane is idle.
    /// `None` uses the built-in memory-consolidation ("dreaming") pass; an empty string disables it.
    pub side_chat_default_prompt: Option<String>,
    /// Give a conversation a short generated name after its first reply unless it was renamed.
    #[serde(default = "default_auto_titles")]
    pub auto_titles: bool,
    /// Ask the model for brief progress updates before tools and at key findings.
    pub progress_updates: bool,
    /// Send a background notification when a turn finishes while the window is unfocused.
    pub notify_on_finish: bool,
    /// Remember the last folder chosen for a new conversation.
    pub last_folder: Option<String>,
    /// MCP servers the person has explicitly set up, keyed by name.
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    /// Lifecycle hooks; only this global file may configure them, never a project.
    pub hooks: HooksConfig,
    /// Optional filter for the shell tool's process environment; only the global config sets it.
    pub shell_environment_policy: Option<ShellEnvironmentPolicy>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: ThemeMode::System,
            language: Language::English,
            shortcuts: BTreeMap::new(),
            font: FontChoice::System,
            font_size: 14.0,
            density: Density::Comfortable,
            headless_max_instances: 8,
            leave_mode: LeaveMode::Off,
            request_max_retries: 4,
            stream_max_retries: 5,
            cache_keepalive_s: 240,
            cache_keepalive_max: None,
            stream_idle_timeout_ms: 300_000,
            retry_budget_s: None,
            unbounded_connection_retries: true,
            notifications: Notifications::default(),
            editor: "code".into(),
            connections: BTreeMap::new(),
            default_model: None,
            default_effort: None,
            projects: Vec::new(),
            completion_folders: BTreeMap::new(),
            window: WindowState::default(),
            last_session: None,
            side_chat_default_prompt: None,
            auto_titles: true,
            progress_updates: true,
            notify_on_finish: true,
            last_folder: None,
            mcp_servers: BTreeMap::new(),
            hooks: HooksConfig::default(),
            shell_environment_policy: None,
        }
    }
}

fn default_auto_titles() -> bool {
    true
}

impl Config {
    /// Read `config.json`, or return defaults when it does not exist.
    pub fn load(paths: &Paths) -> Result<Self> {
        let path = paths.config_file();
        match std::fs::read(&path) {
            Ok(bytes) => {
                let mut config: Self = serde_json::from_slice(&bytes).map_err(|e| Error::json(&path, e))?;
                config.clamp();
                Ok(config)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(Error::io(&path, error)),
        }
    }

    /// Persist atomically.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        let path = paths.config_file();
        let mut text = serde_json::to_string_pretty(self).map_err(|e| Error::json(&path, e))?;
        text.push('\n');
        atomic_write(&path, text.as_bytes()).map_err(|e| Error::io(&path, e))
    }

    /// Apply the range limits.
    pub fn clamp(&mut self) {
        self.headless_max_instances = self.headless_max_instances.clamp(1, 256);
        self.cache_keepalive_s = self.cache_keepalive_s.min(86_400);
        self.window.clamp();
    }

    /// The connection override for a service id.
    pub fn connection(&self, service: &str) -> Option<&ConnectionConfig> {
        self.connections.get(service)
    }

    /// The config entry for a service, if any.
    pub fn connection_mut(&mut self, service: &str) -> Option<&mut ConnectionConfig> {
        self.connections.get_mut(service)
    }

    /// Default model as two halves.
    pub fn default_model(&self) -> Option<crate::models::ModelRef> {
        self.default_model.as_deref().and_then(crate::models::ModelRef::parse)
    }

    /// The same for a service-level default, without global fallback.
    pub fn connection_style(&self, service: &str) -> Option<ApiStyle> {
        self.connections.get(service).and_then(|c| c.api_style)
    }

    /// Add a project unless the folder is already listed. Returns true when it was added.
    pub fn add_project(&mut self, folder: impl AsRef<Path>) -> bool {
        let folder = folder.as_ref();
        let key = folder.to_string_lossy().to_ascii_lowercase();
        if self.projects.iter().any(|p| p.path.to_ascii_lowercase() == key) {
            return false;
        }
        self.projects.push(Project::from_folder(folder));
        true
    }

    /// Remove a project from the sidebar. It does not delete sessions or files.
    pub fn remove_project(&mut self, path: &str) {
        self.projects.retain(|p| !p.path.eq_ignore_ascii_case(path));
    }
}

/// Resolve a possibly relative folder path against the process working directory.
pub fn absolute_folder(folder: &str) -> PathBuf {
    let path = PathBuf::from(folder);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_decisions() {
        let c = Config::default();
        assert_eq!(c.headless_max_instances, 8);
        assert!(c.shortcuts.is_empty());
        assert_eq!(c.window.sidebar_width, 264.0);
        assert!(c.auto_titles);
        assert!(c.notifications.toast && c.notifications.taskbar_flash);
        assert_eq!(c.request_max_retries, 4);
        assert_eq!(c.stream_max_retries, 5);
        assert_eq!(c.cache_keepalive_s, 240);
        assert_eq!(c.cache_keepalive_max, None);
        assert_eq!(c.stream_idle_timeout_ms, 300_000);
        assert_eq!(c.retry_budget_s, None);
        assert!(c.unbounded_connection_retries);
    }

    #[test]
    fn older_configs_enable_automatic_titles() {
        let c: Config = serde_json::from_str("{}").unwrap();
        assert!(c.shortcuts.is_empty());
        assert!(c.auto_titles);
        assert_eq!(c.request_max_retries, 4);
        assert_eq!(c.stream_max_retries, 5);
        assert_eq!(c.stream_idle_timeout_ms, 300_000);
        assert_eq!(c.retry_budget_s, None);
        assert!(c.unbounded_connection_retries);
    }

    #[test]
    fn removed_shell_choices_are_ignored() {
        let c: Config = serde_json::from_str(
            r#"{"script":{"category":"git-bash"},"default_timeout_s":5,"show_shell_console":true}"#,
        )
        .unwrap();
        assert_eq!(c.headless_max_instances, 8);
        // Retired Next-question flag in an existing config is ignored on load and never written back.
        let with_old: Config = serde_json::from_str(r#"{"suggestions":true}"#).unwrap();
        let saved = serde_json::to_string(&with_old).unwrap();
        assert!(!saved.contains("suggestions"), "retired flag must not be serialized: {saved}");
    }

    #[test]
    fn the_interface_language_round_trips_as_a_tag() {
        let config: Config = serde_json::from_str(r#"{"language":"zh-CN"}"#).unwrap();
        assert_eq!(config.language, Language::Chinese);
        assert_eq!(config.language.tag(), "zh-CN");
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains(r#""language":"zh-CN""#));
        // An absent or unknown value falls back to English instead of failing the whole config.
        let default: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(default.language, Language::English);
        assert_eq!(Language::English.tag(), "en");
    }

    #[test]
    fn shortcut_overrides_serialize_with_the_config() {
        let c: Config = serde_json::from_str(r#"{"shortcuts":{"files":"Alt+F"}}"#).unwrap();
        assert_eq!(c.shortcuts.get("files").map(String::as_str), Some("Alt+F"));
        let saved = serde_json::to_string(&c).unwrap();
        assert!(saved.contains(r#""shortcuts":{"files":"Alt+F"}"#));
    }

    #[test]
    fn saving_and_loading_round_trips() {
        let dir = std::env::temp_dir().join(format!("barehand-config-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::rooted(&dir);
        let mut c = Config::default();
        c.window.width = 1600;
        c.add_project(&dir);
        c.save(&paths).unwrap();
        let loaded = Config::load(&paths).unwrap();
        assert_eq!(loaded.window.width, 1600);
        assert_eq!(loaded.projects, c.projects);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adding_the_same_project_twice_is_a_no_op() {
        let mut c = Config::default();
        assert!(c.add_project(std::env::temp_dir()));
        assert!(!c.add_project(std::env::temp_dir()));
        assert_eq!(c.projects.len(), 1);
    }

    #[test]
    fn hooks_accept_strings_objects_single_values_and_normalize_timeouts() {
        let c: Config = serde_json::from_str(
            r#"{
                "hooks": {
                    "on_session_start": 12,
                    "pre_bash": [
                        "check.sh",
                        {"command": "guard.sh", "timeout_s": 30},
                        {"command": "slow.sh", "timeout_s": "400"},
                        {"command": "   "},
                        7,
                        {"timeout_s": 5}
                    ],
                    "post_bash": {"command": "log.cmd", "timeout_s": 0},
                    "post_turn": "notify.sh"
                }
            }"#,
        )
        .unwrap();
        assert!(c.hooks.on_session_start.is_empty());
        assert_eq!(
            c.hooks
                .pre_bash
                .iter()
                .map(|hook| (hook.command.as_str(), hook.timeout_s))
                .collect::<Vec<_>>(),
            vec![("check.sh", 15.0), ("guard.sh", 30.0), ("slow.sh", 120.0)]
        );
        assert_eq!(c.hooks.post_bash.len(), 1);
        assert_eq!(c.hooks.post_bash[0].timeout_s, 1.0);
        assert_eq!(c.hooks.post_turn[0].command, "notify.sh");
        let back: HooksConfig = serde_json::from_value(serde_json::to_value(&c.hooks).unwrap()).unwrap();
        assert_eq!(back, c.hooks);
    }

    #[test]
    fn missing_or_odd_hooks_values_mean_no_hooks() {
        let c: Config = serde_json::from_str(r#"{"hooks": null}"#).unwrap();
        assert!(c.hooks.is_empty());
        let c: Config = serde_json::from_str(r#"{"hooks": "not an object"}"#).unwrap();
        assert!(c.hooks.is_empty());
        let c: Config = serde_json::from_str("{}").unwrap();
        assert!(c.hooks.is_empty());
    }

    #[test]
    fn shell_environment_policy_filters_names_with_globs_and_inheritance() {
        let mut policy = ShellEnvironmentPolicy::default();
        assert_eq!(policy.inherit, EnvInherit::All);
        assert!(policy.ignore_default_excludes);
        assert!(policy.keeps("OPENAI_API_KEY"));
        assert!(policy.keeps("PATH"));
        policy.ignore_default_excludes = false;
        assert!(!policy.keeps("OPENAI_API_KEY"));
        assert!(!policy.keeps("github_token"));
        assert!(policy.keeps("PATH"));
        policy.exclude = vec!["AWS_*".into(), "MY_?E".into(), "[XYZ]*".into()];
        assert!(!policy.keeps("AWS_REGION"));
        assert!(!policy.keeps("MY_AE"));
        assert!(!policy.keeps("X_BASE"));
        policy.include_only = vec!["PATH".into()];
        assert!(policy.keeps("PATH"));
        assert!(!policy.keeps("HOME"));
        policy.include_only.clear();
        policy.inherit = EnvInherit::Core;
        assert!(policy.keeps("SystemRoot"));
        assert!(!policy.keeps("RANDOM_VARIABLE"));
        policy.inherit = EnvInherit::None;
        assert!(!policy.keeps("PATH"));
        assert!(glob_match("[!A]*", "BETA"));
        assert!(!glob_match("[!A]*", "ALPHA"));
    }

    #[test]
    fn shell_environment_policy_reads_the_reference_shape() {
        let policy: ShellEnvironmentPolicy = serde_json::from_str(
            r#"{
                "inherit": "core",
                "ignore_default_excludes": false,
                "exclude": ["AWS_*"],
                "include_only": ["PATH", "HOME"],
                "set": {"BAREHAND_TEST": "yes"}
            }"#,
        )
        .unwrap();
        assert_eq!(policy.inherit, EnvInherit::Core);
        assert!(!policy.ignore_default_excludes);
        assert_eq!(policy.exclude, vec!["AWS_*".to_owned()]);
        assert_eq!(policy.include_only, vec!["PATH".to_owned(), "HOME".to_owned()]);
        assert_eq!(policy.set.get("BAREHAND_TEST").map(String::as_str), Some("yes"));
        let defaults: ShellEnvironmentPolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults, ShellEnvironmentPolicy::default());
        let back: ShellEnvironmentPolicy = serde_json::from_value(serde_json::to_value(&policy).unwrap()).unwrap();
        assert_eq!(back, policy);
    }
}
