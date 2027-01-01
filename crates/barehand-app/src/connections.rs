//! Turning `config.json` plus the environment and Credential Manager into usable connections.
//!
//! This is the single place that answers "which models can this machine call right now?". The
//! CLI help, `-m` resolution and the GUI model picker all read the same answer, so they cannot
//! disagree about what is connected.

use barehand_agent::{ConnectionSetup, TurnConfig, prompt_cache_key};
use barehand_core::CancelToken;
use barehand_core::config::Config;
use barehand_core::models::{ApiStyle, ConnectionConfig, ModelEntry, ModelRef, SERVICES, ServiceAuth, ServiceDef};
use barehand_core::session::{SessionConnection, SessionMeta};
use barehand_http::{HttpRequest, Transport};
use barehand_platform::credentials;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::copilot;

/// The sign-in endpoints return small JSON documents, never event streams.
pub(crate) fn sign_in_reply(
    transport: &dyn Transport,
    cancel: &CancelToken,
    request: &HttpRequest,
) -> Result<(u16, String), String> {
    let (status, bytes) = request
        .read_body(transport, cancel, 1024 * 1024)
        .map_err(|error| error.message)?;
    let text = String::from_utf8(bytes).map_err(|_| "the sign-in reply was not valid UTF-8")?;
    Ok((status, text))
}

/// A service with its effective connection settings and whether it can be called now.
#[derive(Clone)]
pub struct ResolvedConnection {
    /// The connection id: the key in `config.connections`, and the first half of a model reference.
    pub id: String,
    /// The name shown to the person: the profile's label, else the service name.
    pub label: String,
    /// Static service definition.
    pub service: &'static ServiceDef,
    /// Saved overrides, when any.
    pub config: Option<ConnectionConfig>,
    /// Base URL in effect.
    pub base_url: String,
    /// Wire API in effect.
    pub style: ApiStyle,
    /// API key, read from the environment or Credential Manager. Never print or log this field.
    pub api_key: Option<String>,
    /// Why the selected API key was rejected before any request, without its value.
    pub key_error: Option<String>,
    /// Environment variable checked first, when one is configured.
    pub key_env: Option<String>,
    /// True when the connection has everything it needs to make a call.
    pub connected: bool,
    /// Models offered by this connection (catalogue plus saved/fetched entries).
    pub models: Vec<ModelEntry>,
    /// Default model for this connection.
    pub default_model: Option<String>,
}

pub(crate) fn shell_tools(config: &Config) -> Vec<barehand_provider::ToolSpec> {
    vec![barehand_provider::ToolSpec::shell(config.tool_output_suggestion)]
}

impl ResolvedConnection {
    /// Snapshot the same model and local policies for GUI, ACP and delegate turns.
    pub fn configure_turn(&self, turn: &mut TurnConfig, config: &Config, model: &ModelEntry) {
        turn.service_id = self.service.id.to_owned();
        turn.context_window = model.context_window;
        turn.input_type = model.input_type();
        turn.max_output_tokens = model.max_output;
        turn.api_key = self.api_key.clone();
        turn.supports_websockets = self.websockets(turn.style, &turn.base_url);
        turn.prompt_cache_key = Some(prompt_cache_key(&turn.session_id));
        turn.set_network_limits(
            config.request_max_retries,
            config.stream_max_retries,
            config.stream_idle_timeout_ms,
            config.retry_budget_s,
            config.unbounded_connection_retries,
        );
        (turn.cache_keepalive_s, turn.cache_keepalive_max) = self.cache_keepalive(config);
        turn.shell_env_policy = config.shell_environment_policy.clone();
        turn.token_estimation = config.token_estimation;
    }

    /// Custom endpoints use the saved display name, never the internal profile ID.
    pub(crate) fn provider_name(&self) -> &str {
        if self.service.id == "custom"
            && let Some(name) = self.config.as_ref().and_then(ConnectionConfig::display_name)
        {
            return name;
        }
        self.service.name
    }

    /// Like credentials and timeouts, transport policy is live, not saved in the transcript.
    /// An old session pinned to another URL must not inherit a new endpoint's capability.
    pub(crate) fn websockets(&self, style: ApiStyle, base_url: &str) -> bool {
        style == ApiStyle::Responses
            && self.style == style
            && self.base_url == base_url
            && self.config.as_ref().is_some_and(|c| c.supports_websockets)
    }

    /// Bind only the profile ID and static service, not the entire catalogue
    /// or another copy of the key. The turn already owns its credential hint.
    pub(crate) fn setup(&self) -> Option<ConnectionSetup> {
        let service = self.service.id;
        if !matches!(service, "copilot" | "chatgpt" | "vertex" | "vertex-claude") {
            return None;
        }
        let id = self.id.clone();
        Some(Arc::new(move |turn, cancel| authenticate(service, &id, turn, cancel)))
    }

    pub(crate) fn authenticate(&self, turn: &mut TurnConfig, cancel: &CancelToken) -> Result<(), String> {
        authenticate(self.service.id, &self.id, turn, cancel)
    }

    pub(crate) fn sign_in_name(&self) -> &'static str {
        match self.service.id {
            "copilot" => "Copilot",
            "chatgpt" => "ChatGPT",
            _ => "Google Cloud",
        }
    }

    pub(crate) fn missing_api_key(&self) -> bool {
        self.service.auth == ServiceAuth::ApiKey && !self.service.key_optional() && self.api_key.is_none()
    }

    /// Why the connection is not usable, for a tooltip.
    pub fn unavailable_reason(&self) -> Option<String> {
        if let Some(problem) = &self.key_error {
            return Some(problem.clone());
        }
        if !self.service.supported {
            Some("this sign-in is not available in this build".to_owned())
        } else if self.config.as_ref().is_some_and(|c| !c.enabled) {
            Some("this connection is disabled".to_owned())
        } else if self.base_url.trim().is_empty() {
            Some("this connection has no API base URL".to_owned())
        } else if self.missing_api_key() {
            Some("this connection needs an API key".to_owned())
        } else if self.connected {
            None
        } else {
            Some("this connection is not ready".to_owned())
        }
    }

    /// Per-connection Anthropic prompt-cache settings, falling back to the global defaults.
    pub fn cache_keepalive(&self, config: &Config) -> (u64, Option<u32>) {
        let saved = self.config.as_ref();
        (
            saved
                .and_then(|connection| connection.cache_keepalive_s)
                .unwrap_or(config.cache_keepalive_s),
            saved
                .and_then(|connection| connection.cache_keepalive_max)
                .or(config.cache_keepalive_max),
        )
    }
}

/// One selectable model and the connection it belongs to.
#[derive(Debug, Clone)]
pub struct ModelChoice {
    /// Index into the resolved connection list.
    pub connection_index: usize,
    /// `<connection>/<model-id>`.
    pub reference: ModelRef,
    /// Model metadata. For an unlisted model this has only the id and default fields.
    pub model: ModelEntry,
    /// False when the id was not in the local catalogue but the connection is usable.
    pub known: bool,
}

/// Why a model reference could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelResolveError {
    /// The part before the slash is not a known connection.
    UnknownConnection(String),
    /// The connection exists but is not usable.
    NotConnected {
        /// Connection id.
        connection: String,
        /// Short reason.
        reason: String,
    },
    /// No model was named.
    Empty,
}

impl std::fmt::Display for ModelResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownConnection(connection) => write!(
                f,
                "unknown connection `{connection}`; run `barehand -h` for the local model list"
            ),
            Self::NotConnected { connection, reason } => {
                write!(f, "connection `{connection}` is not ready: {reason}")
            }
            Self::Empty => f.write_str("no model was named"),
        }
    }
}

/// A selected API key must be printable ASCII before it reaches an HTTP header. The reference
/// rejects malformed keys for the same reason: a transport error can otherwise echo the value.
pub fn valid_api_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|character| character.is_ascii() && !character.is_control())
}

/// The message for a malformed key, naming the setting and never the value.
pub fn invalid_api_key_message(service: &ServiceDef, connection: Option<&ConnectionConfig>) -> String {
    let setting = service.key_env(connection).unwrap_or("this connection");
    format!("Invalid API key for {setting}; check the value for unexpected characters.")
}

/// The environment variable or stored secret for a connection, ignoring unsupported services.
pub fn api_key_for(
    connection_id: &str,
    service: &ServiceDef,
    connection: Option<&ConnectionConfig>,
) -> Result<Option<String>, String> {
    let oauth = (matches!(service.id, "copilot" | "chatgpt") && service.auth == ServiceAuth::OAuth)
        || (matches!(service.id, "vertex" | "vertex-claude") && service.auth == ServiceAuth::Cloud);
    if !service.supported || (service.auth != ServiceAuth::ApiKey && !oauth) {
        return Ok(None);
    }
    if let Some(name) = service.key_env(connection)
        && let Ok(value) = std::env::var(name)
    {
        let value = value.trim();
        if !value.is_empty() {
            if service.auth == ServiceAuth::ApiKey && !valid_api_key(value) {
                return Err(invalid_api_key_message(service, connection));
            }
            return Ok(Some(value.to_owned()));
        }
    }
    let value = stored_secret(connection_id);
    if service.auth == ServiceAuth::ApiKey
        && let Some(value) = value.as_deref()
        && !valid_api_key(value)
    {
        return Err(invalid_api_key_message(service, connection));
    }
    Ok(value)
}

/// Save an API key in Credential Manager.
pub fn save_api_key(connection: &str, key: &str) -> Result<(), String> {
    let target = credentials::target_for(connection);
    let _lease = RefreshLease::for_edit(&target)?;
    credentials::store_secret(&target, key)?;
    stored_secrets().insert(target.clone(), None);
    Ok(())
}

/// The credential stored for a connection, trimmed and non-empty. This is also how an Auth
/// connection that has been signed in but not saved yet is recognised.
pub fn stored_secret(connection: &str) -> Option<String> {
    credentials::get_secret(&credentials::target_for(connection))
}

/// Remove a saved API key.
pub fn delete_api_key(connection: &str) -> Result<(), String> {
    save_api_key(connection, "")
}

/// Resolve every service against the config and the machine's credentials.
///
/// Every service always yields its base profile, keyed by the service id, so the settings grid and
/// the CLI can list what could be connected. Extra profiles are configs whose `service` names the
/// service under a different key, which is how one service can hold several named connections.
pub fn resolve_connections(config: &Config) -> Vec<ResolvedConnection> {
    refresh_catalogue(config, &[], None)
}

/// A model-list refresh must not synchronously query Credential Manager for every
/// account on the UI thread. Re-read only new or explicitly changed credentials.
pub(crate) fn refresh_catalogue(
    config: &Config,
    previous: &[ResolvedConnection],
    changed: Option<&str>,
) -> Vec<ResolvedConnection> {
    let wanted_default = config.default_model();
    let profiles = SERVICES.iter().flat_map(|service| {
        // Credential Manager indexes by profile id. Never hand a built-in
        // connection's credential to an endpoint claiming the same name.
        let base = config
            .connections
            .get(service.id)
            .filter(|c| c.service_id(service.id) == service.id);
        let named = config.connections.iter().filter_map(move |(id, profile)| {
            (id != service.id
                && profile.service_id(id) == service.id
                && !SERVICES.iter().any(|reserved| reserved.id == id))
            .then_some((id.as_str(), service, Some(profile)))
        });
        std::iter::once((service.id, service, base)).chain(named)
    });
    let mut out = Vec::with_capacity(SERVICES.len() + config.connections.len());
    for (connection_id, service, connection) in profiles {
        let base_url = service.base(connection).trim().to_owned();
        let style = service.style(connection);
        let key_env = service.key_env(connection).map(str::to_owned);
        let cached = previous
            .iter()
            .find(|old| old.id == connection_id && old.service.id == service.id && old.key_env == key_env);
        let (api_key, key_error) = if changed != Some(connection_id)
            && let Some(old) = cached
        {
            (old.api_key.clone(), old.key_error.clone())
        } else {
            match api_key_for(connection_id, service, connection) {
                Ok(key) => (key, None),
                Err(error) => (None, Some(error)),
            }
        };
        let disabled = connection.is_some_and(|c| !c.enabled);
        let connected = service.supported
            && !disabled
            && !base_url.is_empty()
            && key_error.is_none()
            && (api_key.is_some() || service.key_optional());
        let mut models = service.all_models(connection);
        // A model named as a default must be selectable even when it is newer than this build's
        // catalogue; otherwise changing the config could strand the user.
        let mut add = |id: &str| {
            if !id.trim().is_empty() && !models.iter().any(|m| m.id == id) {
                models.push(ModelEntry {
                    id: id.to_owned(),
                    label: id.to_owned(),
                    ..ModelEntry::default()
                });
            }
        };
        if let Some(id) = connection.and_then(|c| c.default_model.as_deref()) {
            add(id);
        }
        if let Some(reference) = &wanted_default
            && reference.provider == connection_id
        {
            add(&reference.model);
        }
        let default_model = service.default_model(connection);
        let label = connection
            .and_then(ConnectionConfig::display_name)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if connection_id == service.id {
                    service.name.to_owned()
                } else {
                    connection_id.to_owned()
                }
            });
        out.push(ResolvedConnection {
            id: connection_id.to_owned(),
            label,
            service,
            config: connection.cloned(),
            base_url,
            style,
            api_key,
            key_error,
            key_env,
            connected,
            models,
            default_model,
        });
    }
    out
}

fn authenticate(service: &str, id: &str, turn: &mut TurnConfig, cancel: &CancelToken) -> Result<(), String> {
    let transport = turn.transport.as_ref();
    match service {
        "copilot" => apply_copilot_auth(
            transport,
            cancel,
            &mut turn.api_key,
            &mut turn.base_url,
            &mut turn.extra_headers,
        ),
        "chatgpt" => apply_chatgpt_auth(
            transport,
            cancel,
            id,
            &mut turn.api_key,
            &mut turn.base_url,
            &mut turn.extra_headers,
            &mut turn.extra_body,
        ),
        "vertex" | "vertex-claude" => apply_vertex_auth(
            transport,
            cancel,
            service,
            id,
            VertexFields {
                api_key: &mut turn.api_key,
                base_url: &turn.base_url,
                url: &mut turn.url,
                extra_headers: &mut turn.extra_headers,
                extra_body: &mut turn.extra_body,
            },
        ),
        _ => Ok(()),
    }
}

fn apply_copilot_auth(
    transport: &dyn Transport,
    cancel: &CancelToken,
    api_key: &mut Option<String>,
    base_url: &mut String,
    extra_headers: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let Some(github) = api_key.as_deref().map(str::trim).filter(|token| !token.is_empty()) else {
        return Err("Sign in with GitHub in Settings → Models to use Copilot.".to_owned());
    };
    let session = copilot::exchange(transport, cancel, github)?;
    *api_key = Some(session.token);
    *base_url = session.api;
    for (name, value) in copilot::api_headers() {
        if !extra_headers
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(&name))
        {
            extra_headers.push((name, value));
        }
    }
    Ok(())
}

// A rotation is authoritative even if persisting it failed. An explicit settings edit
// invalidates both that copy and any old hints still held by queued requests.
static STORED_SECRETS: Mutex<BTreeMap<String, Option<String>>> = Mutex::new(BTreeMap::new());

fn stored_secrets() -> std::sync::MutexGuard<'static, BTreeMap<String, Option<String>>> {
    STORED_SECRETS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn secret_or(target: &str, hint: Option<&str>) -> Result<String, String> {
    let known = stored_secrets().get(target).cloned();
    let value = match known {
        Some(Some(rotated)) => Some(rotated),
        Some(None) => credentials::get_secret(target),
        None => credentials::get_secret(target)
            .or_else(|| hint.map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned)),
    };
    value.ok_or_else(|| format!("Sign in with {} in Settings → Models.", target_service(target)))
}

fn target_service(target: &str) -> &str {
    target.strip_prefix("barehand:connection:").unwrap_or(target)
}

// One writer per profile. Don't serialize an unrelated account behind a
// network outage, or hold a global mutex for the duration of a request.
struct RefreshLease<'a>(&'a str);
static REFRESHING: Mutex<std::collections::BTreeSet<String>> = Mutex::new(std::collections::BTreeSet::new());
static REFRESH_DONE: std::sync::Condvar = std::sync::Condvar::new();

impl<'a> RefreshLease<'a> {
    // Settings must neither wait for a network request nor be overwritten by its late reply.
    fn for_edit(target: &'a str) -> Result<Self, String> {
        let mut active = REFRESHING.lock().unwrap_or_else(|e| e.into_inner());
        if active.insert(target.to_owned()) {
            Ok(Self(target))
        } else {
            Err("This account is refreshing. Try again when it finishes.".into())
        }
    }

    fn acquire(target: &'a str, cancel: &CancelToken) -> Result<Self, String> {
        let mut active = REFRESHING.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancel.is_cancelled() {
                return Err("the sign-in was cancelled".into());
            }
            if !active.contains(target) {
                active.insert(target.to_owned());
                return Ok(Self(target));
            }
            (active, _) = REFRESH_DONE
                .wait_timeout(active, std::time::Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for RefreshLease<'_> {
    fn drop(&mut self) {
        REFRESHING.lock().unwrap_or_else(|e| e.into_inner()).remove(self.0);
        REFRESH_DONE.notify_all();
    }
}

/// The usable ChatGPT token bundle: refresh it when it is about to lapse and remember the rotated
/// refresh token. A refresh that the service rotates must be applied at once, or the next request
/// would present a retired token and sign the person out.
pub fn chatgpt_tokens(
    transport: &dyn Transport,
    cancel: &CancelToken,
    connection_id: &str,
    stored_hint: Option<&str>,
) -> Result<crate::chatgpt::Tokens, String> {
    let target = credentials::target_for(connection_id);
    // A turn, a model-list refresh and a manual sign-in check can overlap. Serialize the
    // read-refresh-write so two threads never rotate the same refresh token and retire one.
    let _lease = RefreshLease::acquire(&target, cancel)?;
    let mut tokens = crate::chatgpt::Tokens::from_stored(&secret_or(&target, stored_hint)?)
        .ok_or("the saved ChatGPT sign-in is not readable; sign in again")?;
    if tokens.needs_refresh(120) {
        let Some(refresh_token) = tokens.refresh_token.clone() else {
            return Err("the ChatGPT sign-in expired; sign in again".to_owned());
        };
        tokens = crate::chatgpt::refresh(transport, cancel, &refresh_token)
            .map_err(|error| format!("the ChatGPT token could not be refreshed: {error}"))?;
        let json = tokens.to_json();
        stored_secrets().insert(target.clone(), Some(json.clone()));
        credentials::store_secret(&target, &json)
            .map_err(|error| format!("the refreshed ChatGPT token could not be saved: {error}"))?;
    }
    Ok(tokens)
}

/// For ChatGPT, read the stored token bundle, refresh it when it is about to lapse, and replace
/// the turn's key, base URL and headers with what the ChatGPT backend expects.
fn apply_chatgpt_auth(
    transport: &dyn Transport,
    cancel: &CancelToken,
    connection_id: &str,
    api_key: &mut Option<String>,
    base_url: &mut String,
    extra_headers: &mut Vec<(String, String)>,
    extra_body: &mut Vec<(String, serde_json::Value)>,
) -> Result<(), String> {
    let tokens = chatgpt_tokens(transport, cancel, connection_id, api_key.as_deref())?;
    *api_key = Some(tokens.access_token);
    *base_url = crate::chatgpt::API_BASE.to_owned();
    let push = |headers: &mut Vec<(String, String)>, name: &str, value: &str| {
        if !headers.iter().any(|(existing, _)| existing.eq_ignore_ascii_case(name)) {
            headers.push((name.to_owned(), value.to_owned()));
        }
    };
    for (name, value) in crate::chatgpt::plan_headers(tokens.account_id.as_deref()) {
        push(extra_headers, &name, &value);
    }
    if !extra_body.iter().any(|(name, _)| name == "store") {
        extra_body.push(("store".to_owned(), serde_json::json!(false)));
    }
    Ok(())
}

/// The outgoing-request fields Vertex authentication may rewrite.
struct VertexFields<'a> {
    pub api_key: &'a mut Option<String>,
    pub base_url: &'a str,
    pub url: &'a mut Option<String>,
    pub extra_headers: &'a mut Vec<(String, String)>,
    pub extra_body: &'a mut Vec<(String, serde_json::Value)>,
}

/// For Vertex AI, reuse the stored Google token or ask Application Default
/// Credentials/`gcloud` for a fresh one, then put it on the turn.
fn apply_vertex_auth(
    transport: &dyn Transport,
    cancel: &CancelToken,
    service: &str,
    connection_id: &str,
    fields: VertexFields,
) -> Result<(), String> {
    let VertexFields {
        api_key,
        base_url,
        url,
        extra_headers,
        extra_body,
    } = fields;
    use crate::vertex::{GoogleToken, acquire};
    let mut token = api_key.as_deref().and_then(GoogleToken::from_stored);
    let needs = token.as_ref().map(|token| token.needs_refresh(120)).unwrap_or(true);
    if needs {
        let fresh = acquire(transport, cancel)?;
        credentials::store_secret(&credentials::target_for(connection_id), &fresh.to_json())
            .map_err(|error| format!("the Google token could not be saved: {error}"))?;
        token = Some(fresh);
    }
    let Some(token) = token else {
        return Err("No Google Cloud sign-in is available.".to_owned());
    };
    if service == "vertex" {
        *api_key = Some(token.access_token);
        return Ok(());
    }
    // Vertex AI Claude takes an Anthropic Messages body at a `:streamRawPredict` URL and a
    // bearer token instead of the Anthropic `x-api-key` header.
    *api_key = None;
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("Enter the Vertex AI Claude publisher model address.".to_owned());
    }
    *url = Some(format!("{base}:streamRawPredict"));
    if !extra_headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("Authorization"))
    {
        extra_headers.push(("Authorization".to_owned(), format!("Bearer {}", token.access_token)));
    }
    if !extra_body.iter().any(|(name, _)| name == "anthropic_version") {
        extra_body.push(("anthropic_version".to_owned(), serde_json::json!("vertex-2023-10-16")));
    }
    Ok(())
}

/// The extra request-body fields a connection's settings add, in the provider's `(name, value)`
/// form. A connection with no overrides yields an empty list, so calls stay exactly as before.
pub fn extra_body_for(connection: &ResolvedConnection) -> Vec<(String, serde_json::Value)> {
    connection
        .config
        .as_ref()
        .map(|config| {
            config
                .extra_request
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// The wire settings one turn uses: the conversation's connection snapshot while it still
/// describes this connection, otherwise the live profile. A conversation therefore keeps the
/// address, wire API and extra request fields it started with, and new conversations pick up edits.
pub fn turn_wire(
    snapshot: Option<&SessionConnection>,
    connection: &ResolvedConnection,
) -> (ApiStyle, String, Vec<(String, serde_json::Value)>) {
    let matching = snapshot.filter(|snapshot| snapshot.matches(&connection.id, connection.service.id));
    let style = matching.map_or(connection.style, |snapshot| snapshot.style);
    let base_url = matching
        .map(|snapshot| snapshot.base_url.clone())
        .unwrap_or_else(|| connection.base_url.clone());
    let extra_body = matching.map_or_else(
        || extra_body_for(connection),
        |snapshot| {
            snapshot
                .extra_request
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        },
    );
    (style, base_url, extra_body)
}

/// Record the connection a conversation is about to run on. A conversation already pinned to this
/// connection keeps its snapshot; one without a snapshot, or pinned elsewhere, gets a fresh copy of
/// the live settings. Returns whether the metadata changed.
pub fn capture_connection(meta: &mut SessionMeta, connection: &ResolvedConnection) -> bool {
    if meta
        .connection
        .as_ref()
        .is_some_and(|snapshot| snapshot.matches(&connection.id, connection.service.id))
    {
        return false;
    }
    meta.connection = Some(SessionConnection {
        id: connection.id.clone(),
        service: connection.service.id.to_owned(),
        label: connection.label.clone(),
        base_url: connection.base_url.clone(),
        style: connection.style,
        extra_request: connection
            .config
            .as_ref()
            .map(|config| config.extra_request.clone())
            .unwrap_or_default(),
    });
    true
}

/// The reasoning effort a connection's settings prefer for new conversations on this model. The
/// value is only used when the model actually offers it; otherwise the application default applies.
pub fn connection_default_effort(connection: &ResolvedConnection, model: &str) -> Option<String> {
    let effort = connection
        .config
        .as_ref()
        .and_then(|config| config.default_effort.as_deref())
        .map(str::trim)
        .filter(|effort| !effort.is_empty())?;
    let offered = connection
        .models
        .iter()
        .find(|entry| entry.id == model)
        .map(|entry| entry.efforts.as_slice())
        .unwrap_or(&[]);
    (offered.is_empty() || offered.iter().any(|option| option == effort)).then(|| effort.to_owned())
}

/// Resolve `<connection>/<model-id>`. An id outside the catalogue is accepted for a usable
/// connection because providers add models faster than any shipped list can be republished.
pub fn resolve_model(
    connections: &[ResolvedConnection],
    reference: &ModelRef,
) -> Result<ModelChoice, ModelResolveError> {
    if reference.provider.trim().is_empty() || reference.model.trim().is_empty() {
        return Err(ModelResolveError::Empty);
    }
    let Some(index) = connections.iter().position(|c| c.id == reference.provider) else {
        return Err(ModelResolveError::UnknownConnection(reference.provider.clone()));
    };
    let connection = &connections[index];
    if !connection.connected {
        return Err(ModelResolveError::NotConnected {
            connection: reference.provider.clone(),
            reason: connection
                .unavailable_reason()
                .unwrap_or_else(|| "it is not ready".to_owned()),
        });
    }
    let known = connection.models.iter().find(|m| m.id == reference.model).cloned();
    let (model, known) = match known {
        Some(model) => (model, true),
        None => (
            ModelEntry {
                id: reference.model.clone(),
                label: reference.model.clone(),
                ..ModelEntry::default()
            },
            false,
        ),
    };
    Ok(ModelChoice {
        connection_index: index,
        reference: reference.clone(),
        model,
        known,
    })
}

/// The first connected connection that offers a model.
pub fn first_available_model(connections: &[ResolvedConnection]) -> Option<ModelChoice> {
    for connection in connections.iter() {
        if !connection.connected {
            continue;
        }
        let Some(model_id) = connection
            .default_model
            .clone()
            .or_else(|| connection.models.first().map(|m| m.id.clone()))
        else {
            continue;
        };
        let reference = ModelRef {
            provider: connection.id.clone(),
            model: model_id,
        };
        if let Ok(choice) = resolve_model(connections, &reference) {
            return Some(choice);
        }
    }
    None
}

/// The default model for a new conversation, preferring the configured one.
pub fn default_model(connections: &[ResolvedConnection], config: &Config) -> Option<ModelChoice> {
    config
        .default_model()
        .and_then(|reference| resolve_model(connections, &reference).ok())
        .or_else(|| first_available_model(connections))
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_http::{HttpError, HttpRequest, ResponseSink, Transport};

    /// This module's calls each return one fixed body.
    struct FixedReply(&'static str);

    impl Transport for FixedReply {
        fn send(
            &self,
            _request: &HttpRequest,
            _cancel: &CancelToken,
            sink: &mut dyn ResponseSink,
        ) -> Result<(), HttpError> {
            sink.on_head(200, &[])?;
            sink.on_data(self.0.as_bytes())?;
            sink.on_end()
        }
    }
    #[test]
    fn account_edits_retire_rotated_values_and_queued_hints_without_waiting() {
        let id = format!("fixture-edit-{}", std::process::id());
        let target = credentials::target_for(&id);
        let busy = RefreshLease::acquire(&target, &CancelToken::new()).unwrap();
        assert!(delete_api_key(&id).is_err());
        stored_secrets().insert(target.clone(), Some("old".into()));
        drop(busy);
        save_api_key(&id, "replacement").unwrap();
        assert_eq!(secret_or(&target, Some("stale")).unwrap(), "replacement");
        delete_api_key(&id).unwrap();
        assert!(secret_or(&target, Some("stale")).is_err());
    }

    #[test]
    fn waiting_for_one_profile_can_be_cancelled_without_blocking_another() {
        let cancel = CancelToken::new();
        let first = RefreshLease::acquire("fixture-first", &cancel).unwrap();
        let other = RefreshLease::acquire("fixture-other", &cancel).unwrap();
        let child = cancel.child_token();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = RefreshLease::acquire("fixture-first", &child);
            tx.send(result.is_err()).unwrap();
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(30)).is_err());
        cancel.cancel();
        assert!(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
        worker.join().unwrap();
        drop((first, other));
        assert!(RefreshLease::acquire("fixture-first", &CancelToken::new()).is_ok());
    }

    #[test]
    fn copilot_turns_swap_the_github_token_for_an_api_token() {
        let service = SERVICES
            .iter()
            .find(|service| service.id == "copilot")
            .expect("copilot service");
        let connection = ResolvedConnection {
            id: "copilot".into(),
            label: "GitHub Copilot".into(),
            service,
            config: None,
            base_url: service.default_base.into(),
            style: service.api_style,
            api_key: Some("gho_github".into()),
            key_error: None,
            key_env: None,
            connected: true,
            models: Vec::new(),
            default_model: None,
        };
        let transport =
            FixedReply(r#"{"token":"tid_copilot","expires_at":9,"endpoints":{"api":"https://api.example.test"}}"#);
        let cancel = CancelToken::new();
        let mut api_key = connection.api_key.clone();
        let mut base_url = connection.base_url;
        let mut headers = vec![("X-Custom".to_owned(), "1".to_owned())];
        apply_copilot_auth(&transport, &cancel, &mut api_key, &mut base_url, &mut headers).expect("copilot auth");
        assert_eq!(api_key.as_deref(), Some("tid_copilot"));
        assert_eq!(base_url, "https://api.example.test");
        assert_eq!(headers[0].0, "X-Custom");
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "Copilot-Integration-Id" && value == crate::copilot::INTEGRATION_ID),
            "{headers:?}"
        );
        assert!(headers.iter().any(|(name, _)| name == "Editor-Version"), "{headers:?}");
    }

    #[test]
    fn malformed_api_keys_are_rejected_without_echoing_their_value() {
        assert!(valid_api_key("sk-example_123-ABC"));
        assert!(!valid_api_key(""));
        assert!(!valid_api_key("sk-example\nnext"));
        assert!(!valid_api_key("sk-example\u{7f}"));
        assert!(!valid_api_key("sk-example-\u{00e9}"));
        let service = SERVICES
            .iter()
            .find(|service| service.id == "anthropic")
            .expect("anthropic service");
        let message = invalid_api_key_message(service, None);
        assert!(message.contains("ANTHROPIC_API_KEY"), "{message}");
        assert!(!message.contains("sk-example"), "{message}");
    }

    #[test]
    fn copilot_is_offered_as_a_sign_in_service() {
        let copilot = SERVICES
            .iter()
            .find(|service| service.id == "copilot")
            .expect("copilot service");
        assert!(copilot.supported);
        assert_eq!(copilot.auth, ServiceAuth::OAuth);
        assert!(!copilot.default_base.is_empty());
        let chatgpt = SERVICES
            .iter()
            .find(|service| service.id == "chatgpt")
            .expect("chatgpt service");
        assert!(chatgpt.supported);
        assert_eq!(chatgpt.auth, ServiceAuth::OAuth);
        let vertex = SERVICES
            .iter()
            .find(|service| service.id == "vertex")
            .expect("vertex service");
        assert!(vertex.supported);
        assert_eq!(vertex.auth, ServiceAuth::Cloud);
    }

    #[test]
    fn the_aimlapi_preset_offers_one_key_many_models() {
        let service = SERVICES
            .iter()
            .find(|service| service.id == "aimlapi")
            .expect("aimlapi service");
        assert!(service.supported);
        assert_eq!(service.api_style, ApiStyle::Chat);
        assert_eq!(service.default_base, "https://api.aimlapi.com/v1");
        assert_eq!(service.auth, ServiceAuth::ApiKey);
        assert_eq!(service.key_env, Some("AIMLAPI_KEY"));
    }

    #[test]
    fn chatgpt_turns_use_the_backend_address_and_headers() {
        let service = SERVICES
            .iter()
            .find(|service| service.id == "chatgpt")
            .expect("chatgpt service");
        let tokens = crate::chatgpt::Tokens {
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            expires_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_secs() + 3600)
                .unwrap_or(3600),
            account_id: Some("acct".into()),
        };
        let connection = ResolvedConnection {
            id: "chatgpt".into(),
            label: "ChatGPT".into(),
            service,
            config: None,
            base_url: service.default_base.into(),
            style: service.api_style,
            api_key: Some(tokens.to_json()),
            key_error: None,
            key_env: None,
            connected: true,
            models: Vec::new(),
            default_model: None,
        };
        let cancel = CancelToken::new();
        let transport = FixedReply("{}");
        let mut api_key = connection.api_key;
        let mut base_url = service.default_base.to_owned();
        let mut headers = Vec::new();
        let mut body = Vec::new();
        apply_chatgpt_auth(
            &transport,
            &cancel,
            "chatgpt-test-connection",
            &mut api_key,
            &mut base_url,
            &mut headers,
            &mut body,
        )
        .expect("chatgpt auth");
        assert_eq!(api_key.as_deref(), Some("at"));
        assert_eq!(base_url, crate::chatgpt::API_BASE);
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "chatgpt-account-id" && value == "acct"),
            "{headers:?}"
        );
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "originator" && value == crate::chatgpt::ORIGINATOR),
            "{headers:?}"
        );
        assert!(
            body.iter()
                .any(|(name, value)| name == "store" && *value == serde_json::json!(false))
        );
    }

    #[test]
    fn vertex_turns_reuse_a_stored_google_token() {
        let service = SERVICES
            .iter()
            .find(|service| service.id == "vertex")
            .expect("vertex service");
        assert!(service.supported);
        let token = crate::vertex::GoogleToken {
            access_token: "ya29.token".into(),
            expires_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_secs() + 3600)
                .unwrap_or(3600),
            source: "Application Default Credentials".into(),
        };
        let connection = ResolvedConnection {
            id: "vertex".into(),
            label: "Google Vertex AI".into(),
            service,
            config: None,
            base_url: "https://aiplatform.googleapis.com/v1/projects/p/locations/global/endpoints/openapi".into(),
            style: service.api_style,
            api_key: Some(token.to_json()),
            key_error: None,
            key_env: None,
            connected: true,
            models: Vec::new(),
            default_model: None,
        };
        let mut api_key = connection.api_key.clone();
        let mut url = None;
        let mut headers = Vec::new();
        let mut body = Vec::new();
        apply_vertex_auth(
            &FixedReply("{}"),
            &CancelToken::new(),
            connection.service.id,
            "vertex",
            VertexFields {
                api_key: &mut api_key,
                base_url: &connection.base_url,
                url: &mut url,
                extra_headers: &mut headers,
                extra_body: &mut body,
            },
        )
        .expect("vertex auth");
        assert_eq!(api_key.as_deref(), Some("ya29.token"));
        assert!(url.is_none());
        let claude = SERVICES
            .iter()
            .find(|service| service.id == "vertex-claude")
            .expect("vertex claude service");
        assert!(claude.supported);
    }

    #[test]
    fn vertex_claude_turns_use_the_raw_predict_url_and_bearer_token() {
        let service = SERVICES
            .iter()
            .find(|service| service.id == "vertex-claude")
            .expect("vertex claude service");
        let token = crate::vertex::GoogleToken {
            access_token: "ya29.token".into(),
            expires_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_secs() + 3600)
                .unwrap_or(3600),
            source: "Application Default Credentials".into(),
        };
        let base = "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/anthropic/models/claude-sonnet";
        let connection = ResolvedConnection {
            id: "vertex-claude".into(),
            label: "Vertex AI Claude".into(),
            service,
            config: None,
            base_url: base.into(),
            style: service.api_style,
            api_key: Some(token.to_json()),
            key_error: None,
            key_env: None,
            connected: true,
            models: Vec::new(),
            default_model: None,
        };
        let mut api_key = connection.api_key.clone();
        let mut url = None;
        let mut headers = Vec::new();
        let mut body = Vec::new();
        apply_vertex_auth(
            &FixedReply("{}"),
            &CancelToken::new(),
            connection.service.id,
            "vertex-claude",
            VertexFields {
                api_key: &mut api_key,
                base_url: base,
                url: &mut url,
                extra_headers: &mut headers,
                extra_body: &mut body,
            },
        )
        .expect("vertex claude auth");
        assert!(api_key.is_none());
        assert_eq!(
            url.as_deref(),
            Some(
                "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/anthropic/models/claude-sonnet:streamRawPredict"
            )
        );
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer ya29.token"),
            "{headers:?}"
        );
        assert!(
            body.iter()
                .any(|(name, value)| name == "anthropic_version" && *value == "vertex-2023-10-16"),
            "{body:?}"
        );
    }

    #[test]
    fn an_unconfigured_machine_has_no_connected_models_by_default() {
        // Other tests cannot change this process's environment safely here, but the production
        // check must never mark a key-requiring service connected without a key.
        let connections = resolve_connections(&Config::default());
        for connection in &connections {
            if connection.service.auth == ServiceAuth::ApiKey {
                assert!(
                    !connection.connected,
                    "{} must not be connected without a key",
                    connection.service.id
                );
            }
        }
    }

    #[test]
    fn a_connected_empty_connection_does_not_hide_a_later_model() {
        let service = |id: &str| {
            SERVICES
                .iter()
                .find(|service| service.id == id)
                .expect("a built-in service")
        };
        let connection = |id: &str, models| ResolvedConnection {
            id: id.to_owned(),
            label: id.to_owned(),
            service: service(id),
            config: None,
            base_url: service(id).default_base.to_owned(),
            style: service(id).api_style,
            api_key: None,
            key_error: None,
            key_env: None,
            connected: true,
            models,
            default_model: None,
        };
        let empty = connection("anthropic", Vec::new());
        let model = barehand_core::models::ModelEntry {
            id: "m".into(),
            label: "Model".into(),
            ..barehand_core::models::ModelEntry::default()
        };
        let ready = connection("custom", vec![model]);
        let choice = first_available_model(&[empty, ready]).expect("the later model");
        assert_eq!(choice.reference.provider, "custom");
        assert_eq!(choice.reference.model, "m");
    }

    #[test]
    fn unknown_connections_are_named() {
        let connections = resolve_connections(&Config::default());
        let error = resolve_model(
            &connections,
            &ModelRef {
                provider: "does-not-exist".into(),
                model: "x".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(error, ModelResolveError::UnknownConnection(_)));
    }

    #[test]
    fn saved_models_are_part_of_the_resolved_connection_catalogue() {
        let mut config = Config::default();
        let mut connection = ConnectionConfig::default();
        connection.models.push(ModelEntry {
            id: "fetched-model".into(),
            label: "Fetched model".into(),
            context_window: Some(64_000),
            ..ModelEntry::default()
        });
        config.connections.insert("anthropic".into(), connection);
        let resolved = resolve_connections(&config)
            .into_iter()
            .find(|connection| connection.service.id == "anthropic")
            .unwrap();
        let model = resolved
            .models
            .iter()
            .find(|model| model.id == "fetched-model")
            .expect("a saved model is offered by the picker");
        assert_eq!(model.label, "Fetched model");
        assert_eq!(model.context_window, Some(64_000));
    }

    #[test]
    fn connection_overrides_reach_the_request_and_respect_offered_efforts() {
        let mut config = Config::default();
        let mut connection = ConnectionConfig {
            default_model: Some("thinking-model".into()),
            default_effort: Some("xhigh".into()),
            ..Default::default()
        };
        connection.models.push(ModelEntry {
            id: "thinking-model".into(),
            efforts: vec!["low".into(), "high".into()],
            ..ModelEntry::default()
        });
        connection.models.push(ModelEntry {
            id: "plain-model".into(),
            ..ModelEntry::default()
        });
        let mut extra = std::collections::BTreeMap::new();
        extra.insert("temperature".to_owned(), serde_json::json!(0.2));
        connection.extra_request = extra;
        config.connections.insert("anthropic".into(), connection);
        config.default_model = Some("anthropic/thinking-model".into());
        let resolved = resolve_connections(&config)
            .into_iter()
            .find(|connection| connection.service.id == "anthropic")
            .unwrap();

        // The requested effort is only used when the model offers it.
        assert_eq!(connection_default_effort(&resolved, "thinking-model"), None);
        let offered = config.connections.get_mut("anthropic").unwrap();
        offered.models[0].efforts = vec!["low".into(), "xhigh".into()];
        let resolved = resolve_connections(&config)
            .into_iter()
            .find(|connection| connection.service.id == "anthropic")
            .unwrap();
        assert_eq!(
            connection_default_effort(&resolved, "thinking-model"),
            Some("xhigh".into())
        );
        // A model with no effort list keeps the connection default as typed.
        assert_eq!(
            connection_default_effort(&resolved, "plain-model"),
            Some("xhigh".into())
        );

        let body = extra_body_for(&resolved);
        assert_eq!(body.len(), 1);
        assert_eq!(body[0].0, "temperature");
        assert_eq!(body[0].1, serde_json::json!(0.2));
        // An untouched connection adds nothing to requests.
        let plain = resolve_connections(&Config::default())
            .into_iter()
            .find(|connection| connection.service.id == "anthropic")
            .unwrap();
        assert!(extra_body_for(&plain).is_empty());
        assert_eq!(connection_default_effort(&plain, "anything"), None);
    }

    #[test]
    fn catalogue_updates_keep_other_accounts_and_cannot_alias_a_service() {
        let mut config = Config::default();
        let mut old = resolve_connections(&config);
        let custom = old.iter_mut().find(|c| c.id == "custom").unwrap();
        custom.key_error = Some("invalid stored key".into());
        config.connections.insert(
            "custom".into(),
            ConnectionConfig {
                api_base: Some("http://127.0.0.1/v1".into()),
                ..Default::default()
            },
        );
        config.connections.insert(
            "anthropic".into(),
            ConnectionConfig {
                service: Some("custom".into()),
                ..Default::default()
            },
        );
        let refreshed = refresh_catalogue(&config, &old, Some("anthropic"));
        let custom = refreshed.iter().find(|c| c.id == "custom").unwrap();
        assert_eq!(custom.key_error.as_deref(), Some("invalid stored key"));
        assert!(!custom.connected);
        let mut reserved = refreshed.iter().filter(|c| c.id == "anthropic");
        assert_eq!(reserved.next().unwrap().service.id, "anthropic");
        assert!(reserved.next().is_none());
    }

    #[test]
    fn a_service_can_hold_several_named_connections() {
        let mut config = Config::default();
        let mut work = ConnectionConfig {
            service: Some("custom".into()),
            api_base: Some("http://127.0.0.1:9000/v1".into()),
            label: Some("Local work".into()),
            default_model: Some("work-model".into()),
            ..Default::default()
        };
        work.models.push(ModelEntry {
            id: "work-model".into(),
            ..ModelEntry::default()
        });
        let mut play = ConnectionConfig {
            service: Some("custom".into()),
            api_base: Some("http://127.0.0.1:9000/v1".into()),
            label: Some("Local home".into()),
            default_model: Some("home-model".into()),
            ..Default::default()
        };
        play.models.push(ModelEntry {
            id: "home-model".into(),
            ..ModelEntry::default()
        });
        config.connections.insert("local-work".into(), work);
        config.connections.insert("local-home".into(), play);

        let connections = resolve_connections(&config);
        let work = connections
            .iter()
            .find(|connection| connection.id == "local-work")
            .expect("the named profile is resolved");
        assert_eq!(work.service.id, "custom");
        assert_eq!(work.label, "Local work");
        assert!(work.connected, "a keyless profile is usable");
        assert_eq!(work.default_model.as_deref(), Some("work-model"));
        let home = connections
            .iter()
            .find(|connection| connection.id == "local-home")
            .expect("the second profile is resolved");
        assert_eq!(home.label, "Local home");
        assert!(home.models.iter().any(|model| model.id == "home-model"));
        // The base profile still exists under the service id and keeps its own settings.
        let base = connections.iter().find(|connection| connection.id == "custom").unwrap();
        assert_eq!(base.label, "Custom API");
        assert!(!base.connected);
        assert!(
            !connections
                .iter()
                .any(|c| matches!(c.id.as_str(), "ollama" | "lmstudio"))
        );

        // Model references name the profile, not the service.
        let choice = resolve_model(
            &connections,
            &ModelRef {
                provider: "local-work".into(),
                model: "work-model".into(),
            },
        )
        .expect("the profile resolves its own model");
        assert_eq!(choice.reference.provider, "local-work");
        assert_eq!(
            resolve_model(
                &connections,
                &ModelRef {
                    provider: "local-home".into(),
                    model: "work-model".into(),
                },
            )
            .expect("an id outside the catalogue is allowed")
            .model
            .id,
            "work-model"
        );
    }

    #[test]
    fn a_conversation_keeps_the_connection_settings_it_started_with() {
        let mut config = Config::default();
        let mut profile = ConnectionConfig {
            label: Some("Local work".into()),
            api_base: Some("http://127.0.0.1:19999/v1".into()),
            ..Default::default()
        };
        profile
            .extra_request
            .insert("temperature".into(), serde_json::json!(0.4));
        config.connections.insert("custom".into(), profile);
        let connections = resolve_connections(&config);
        let live = connections.iter().find(|connection| connection.id == "custom").unwrap();

        // A matching snapshot pins the old address, wire API and extra fields.
        let mut snapshot = SessionConnection {
            id: "custom".into(),
            service: "custom".into(),
            label: "Local work".into(),
            base_url: "http://127.0.0.1:18888/v1".into(),
            style: ApiStyle::Chat,
            ..SessionConnection::default()
        };
        snapshot
            .extra_request
            .insert("temperature".into(), serde_json::json!(0.1));
        let (style, base_url, extra) = turn_wire(Some(&snapshot), live);
        assert_eq!(style, ApiStyle::Chat);
        assert_eq!(base_url, "http://127.0.0.1:18888/v1");
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0].1, serde_json::json!(0.1));

        // A snapshot naming another connection is stale and the live settings win.
        snapshot.id = "somewhere-else".into();
        let (_, base_url, extra) = turn_wire(Some(&snapshot), live);
        assert_eq!(base_url, "http://127.0.0.1:19999/v1");
        assert_eq!(extra[0].1, serde_json::json!(0.4));
        // A snapshot for another service is stale even when the id matches.
        snapshot.id = "custom".into();
        snapshot.service = "anthropic".into();
        assert_eq!(turn_wire(Some(&snapshot), live).1, "http://127.0.0.1:19999/v1");
        // A conversation without a snapshot follows the live profile.
        assert_eq!(turn_wire(None, live).1, "http://127.0.0.1:19999/v1");

        // Capturing pins the live settings once and then leaves the snapshot alone.
        let mut meta = SessionMeta::default();
        assert!(capture_connection(&mut meta, live));
        let pinned = meta.connection.clone().expect("a snapshot is recorded");
        assert_eq!(pinned.base_url, "http://127.0.0.1:19999/v1");
        assert_eq!(pinned.extra_request["temperature"], serde_json::json!(0.4));
        assert!(!capture_connection(&mut meta, live), "the same connection keeps it");
        // Switching connections replaces the snapshot.
        let other = connections
            .iter()
            .find(|connection| connection.id == "anthropic")
            .unwrap();
        assert!(capture_connection(&mut meta, other));
        assert_eq!(meta.connection.as_ref().unwrap().id, "anthropic");
    }
}
