//! The model catalogue: services, their APIs, credentials policy and their models.
//!
//! A model is named `<connection>/<model-path>`, split at the first slash so model ids that
//! themselves contain slashes (OpenRouter, gateways) survive. The connection name is the key in
//! `config.connections`: the service id for a service's first connection, and a person-chosen name
//! (with a `service` field pointing at the service) when one service holds several connections.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The three input-type tiers a model can be configured for. The transcript stores the concrete
/// modalities; this is the picker and system-prompt view of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputType {
    /// Text only.
    Text,
    /// Text and images.
    TextImages,
    /// Text, images and native audio.
    Full,
}

impl InputType {
    /// The modalities sent in a model request and stored in the transcript's system prompt.
    pub fn modalities(self) -> &'static [&'static str] {
        match self {
            Self::Text => &["text"],
            Self::TextImages => &["text", "image"],
            Self::Full => &["text", "image", "audio"],
        }
    }

    /// Whether the model accepts native image parts.
    pub fn supports_image(self) -> bool {
        !matches!(self, Self::Text)
    }

    /// Whether the model accepts native audio tokens.
    pub fn supports_audio(self) -> bool {
        matches!(self, Self::Full)
    }

    /// The tier a list of modalities belongs to. An explicit audio modality is what makes a
    /// model full-modality; image support alone is text-plus-images.
    pub fn from_modalities(modalities: &[String]) -> Self {
        if modalities.iter().any(|modality| modality.eq_ignore_ascii_case("audio")) {
            Self::Full
        } else if modalities.iter().any(|modality| modality.eq_ignore_ascii_case("image")) {
            Self::TextImages
        } else {
            Self::Text
        }
    }
}

/// The API shape a connection speaks.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ApiStyle {
    /// OpenAI-compatible `/chat/completions`.
    #[default]
    Chat,
    /// OpenAI `/responses`.
    Responses,
    /// Anthropic `/messages`.
    Anthropic,
}

impl ApiStyle {
    /// A human label for settings.
    pub fn label(self) -> &'static str {
        match self {
            Self::Chat => "Chat Completions",
            Self::Responses => "OpenAI Responses",
            Self::Anthropic => "Anthropic Messages",
        }
    }
}

/// How a service authenticates a connection.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceAuth {
    /// An API key, read from the named environment variable or the credential store.
    ApiKey,
    /// No credential at all (local runtime).
    None,
    /// A browser sign-in flow.
    OAuth,
    /// A cloud SDK/CLI sign-in.
    Cloud,
}

/// A model as shipped in the catalogue. Owned entries with the same fields are [`ModelEntry`].
#[derive(Debug, Clone, Copy)]
pub struct BuiltinModel {
    /// The id sent to the provider.
    pub id: &'static str,
    /// The name a person sees.
    pub label: &'static str,
    /// Context window in tokens, when known.
    pub context_window: Option<u32>,
    /// Maximum output tokens, when known.
    pub max_output: Option<u32>,
    /// Accepted reasoning-effort strings, in menu order.
    pub efforts: &'static [&'static str],
    /// Input modalities; "text" is always present.
    pub input_modalities: &'static [&'static str],
    /// Whether the model reasons.
    pub reasoning: bool,
}

/// A user or fetched model entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModelEntry {
    /// The id sent to the provider.
    pub id: String,
    /// The name a person sees.
    pub label: String,
    /// Context window in tokens, when known.
    pub context_window: Option<u32>,
    /// Maximum output tokens, when known.
    pub max_output: Option<u32>,
    /// Accepted reasoning-effort strings, in menu order.
    pub efforts: Vec<String>,
    /// Input modalities.
    pub input_modalities: Vec<String>,
    /// Whether the model reasons.
    pub reasoning: bool,
    /// Advertise to `-h` and allow `-d`.
    pub delegate_allowed: bool,
}

impl Default for ModelEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            context_window: None,
            max_output: None,
            efforts: Vec::new(),
            input_modalities: vec!["text".into()],
            reasoning: false,
            delegate_allowed: true,
        }
    }
}

impl ModelEntry {
    /// Build an owned entry from a built-in row.
    pub fn from_builtin(model: BuiltinModel) -> Self {
        Self {
            id: model.id.into(),
            label: model.label.into(),
            context_window: model.context_window,
            max_output: model.max_output,
            efforts: model.efforts.iter().map(|s| (*s).to_owned()).collect(),
            input_modalities: model.input_modalities.iter().map(|s| (*s).to_owned()).collect(),
            reasoning: model.reasoning,
            delegate_allowed: true,
        }
    }

    /// The label to show, falling back to the id.
    pub fn display_name(&self) -> &str {
        if self.label.trim().is_empty() {
            &self.id
        } else {
            &self.label
        }
    }

    /// The picker tier this entry's modalities describe.
    pub fn input_type(&self) -> InputType {
        InputType::from_modalities(&self.input_modalities)
    }

    /// Replace this entry's modalities with one of the three picker tiers.
    pub fn set_input_type(&mut self, input_type: InputType) {
        self.input_modalities = input_type
            .modalities()
            .iter()
            .map(|modality| (*modality).to_owned())
            .collect();
    }

    /// Whether the model accepts native image parts.
    pub fn supports_image(&self) -> bool {
        self.input_type().supports_image()
    }

    /// Whether the model accepts native audio tokens.
    pub fn supports_audio(&self) -> bool {
        self.input_type().supports_audio()
    }
}

/// A short context-window label for prompts and CLI help: `128K`, `1M`, or `unknown` when the
/// catalogue has no value. The unit is binary-ish (thousands for K, millions for M), matching the
/// way providers describe their windows.
pub fn format_context_window(window: Option<u32>) -> String {
    let Some(tokens) = window else {
        return "unknown".to_owned();
    };
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        let text = if (millions - millions.round()).abs() < 0.005 {
            format!("{millions:.0}")
        } else {
            // Only the fraction is trimmed. A whole number of millions is written as it is, so
            // that a ten-million-token window reports `10M` rather than a tenth of itself.
            let two_decimals = format!("{millions:.2}");
            two_decimals.trim_end_matches('0').trim_end_matches('.').to_owned()
        };
        format!("{text}M")
    } else if tokens >= 1_000 {
        format!("{:.0}K", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// A service (connection) definition.
#[derive(Debug, Clone, Copy)]
pub struct ServiceDef {
    /// Stable id, also the default connection name when this service has one profile.
    pub id: &'static str,
    /// Human name.
    pub name: &'static str,
    /// One-line description used on setup tiles.
    pub subtitle: &'static str,
    /// The wire API.
    pub api_style: ApiStyle,
    /// Default API base, without a trailing slash.
    pub default_base: &'static str,
    /// Authentication policy.
    pub auth: ServiceAuth,
    /// Default environment variable holding the key.
    pub key_env: Option<&'static str>,
    /// Built-in models.
    pub models: &'static [BuiltinModel],
    /// Built-in default model id.
    pub default_model: Option<&'static str>,
    /// False when this build lists the service for fidelity but cannot complete its sign-in.
    pub supported: bool,
    /// Whether the connection requires a user-entered base URL.
    pub custom_base: bool,
}

/// One connection override saved in `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConnectionConfig {
    /// A person-facing name for this profile, when it has one.
    pub label: Option<String>,
    /// Optional profile monogram; empty uses the service mark or profile initial.
    pub icon: Option<String>,
    /// Optional opaque #RRGGBB monogram background.
    pub color: Option<String>,
    /// The service ID; defaults to the profile key.
    pub service: Option<String>,
    /// Override the default API base.
    pub api_base: Option<String>,
    /// Override the wire API.
    pub api_style: Option<ApiStyle>,
    /// Opt-in transport for Responses. Never a JSON parameter on the model request.
    pub supports_websockets: bool,
    /// Override the environment variable name.
    pub api_key_env: Option<String>,
    /// Models the user added or fetched.
    pub models: Vec<ModelEntry>,
    /// The model new conversations on this connection use.
    pub default_model: Option<String>,
    /// Reasoning effort new conversations on this connection use, when the model takes one.
    pub default_effort: Option<String>,
    /// Extra top-level fields merged into every request body on this connection.
    pub extra_request: BTreeMap<String, Value>,
    /// Anthropic prompt-cache refresh interval for this connection; absent uses the global value.
    pub cache_keepalive_s: Option<u64>,
    /// Anthropic prompt-cache refreshes per command for this connection; absent derives a cap.
    pub cache_keepalive_max: Option<u32>,
    /// Disable a connection without removing its settings.
    pub enabled: bool,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            label: None,
            icon: None,
            color: None,
            service: None,
            api_base: None,
            api_style: None,
            supports_websockets: false,
            api_key_env: None,
            models: Vec::new(),
            default_model: None,
            default_effort: None,
            extra_request: BTreeMap::new(),
            cache_keepalive_s: None,
            cache_keepalive_max: None,
            enabled: true,
        }
    }
}

impl ConnectionConfig {
    /// The user-supplied display name, without a service or profile ID fallback.
    pub fn display_name(&self) -> Option<&str> {
        self.label.as_deref().map(str::trim).filter(|label| !label.is_empty())
    }

    /// The service id this profile belongs to, given its key in the connections map.
    pub fn service_id<'a>(&'a self, key: &'a str) -> &'a str {
        self.service
            .as_deref()
            .map(str::trim)
            .filter(|service| !service.is_empty())
            .unwrap_or(key)
    }
}

/// A parsed `<connection>/<model-path>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelRef {
    /// Connection (service) name.
    pub provider: String,
    /// Provider-side model id, slashes preserved.
    pub model: String,
}

impl ModelRef {
    /// Split at the first slash. Empty halves are refused.
    pub fn parse(text: &str) -> Option<Self> {
        let (provider, model) = text.trim().split_once('/')?;
        let provider = provider.trim();
        let model = model.trim();
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        Some(Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
        })
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

impl ServiceDef {
    /// The base URL in effect for a connection.
    pub fn base<'a>(&'a self, connection: Option<&'a ConnectionConfig>) -> &'a str {
        connection
            .and_then(|c| c.api_base.as_deref())
            .filter(|base| !base.trim().is_empty())
            .unwrap_or(self.default_base)
    }

    /// The wire API in effect for a connection.
    pub fn style(&self, connection: Option<&ConnectionConfig>) -> ApiStyle {
        connection.and_then(|c| c.api_style).unwrap_or(self.api_style)
    }

    /// The environment variable the key is looked up in.
    pub fn key_env<'a>(&'a self, connection: Option<&'a ConnectionConfig>) -> Option<&'a str> {
        connection
            .and_then(|c| c.api_key_env.as_deref())
            .filter(|name| !name.trim().is_empty())
            .or(self.key_env)
    }

    /// Every model the connection offers, built-ins first and user entries appended.
    pub fn all_models(&self, connection: Option<&ConnectionConfig>) -> Vec<ModelEntry> {
        let mut models: Vec<ModelEntry> = self.models.iter().copied().map(ModelEntry::from_builtin).collect();
        if let Some(connection) = connection {
            for extra in &connection.models {
                if extra.id.trim().is_empty() {
                    continue;
                }
                if let Some(existing) = models.iter_mut().find(|m| m.id == extra.id) {
                    *existing = extra.clone();
                } else {
                    models.push(extra.clone());
                }
            }
        }
        models
    }

    /// The default model id for the connection.
    pub fn default_model(&self, connection: Option<&ConnectionConfig>) -> Option<String> {
        connection
            .and_then(|c| c.default_model.clone())
            .filter(|id| !id.trim().is_empty())
            .or_else(|| self.default_model.map(str::to_owned))
            .or_else(|| self.models.first().map(|m| m.id.to_owned()))
    }
}

const EFFORT_ALL: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
const EFFORT_LOW_HIGH: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const EFFORT_SMALL: &[&str] = &["low", "medium", "high"];
const EFFORT_DS: &[&str] = &["none", "low", "high", "max"];
const EFFORT_KIMI: &[&str] = &["low", "high", "max"];
const EFFORT_QWEN: &[&str] = &["none", "low", "high", "xhigh"];
const EFFORT_NONE: &[&str] = &[];
const MODALITY_TEXT: &[&str] = &["text"];
const MODALITY_TEXT_IMAGE: &[&str] = &["text", "image"];

const ANTHROPIC_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "claude-opus-5-5",
        label: "Claude Opus 5.5",
        context_window: Some(1_000_000),
        max_output: Some(128_000),
        efforts: EFFORT_LOW_HIGH,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
    BuiltinModel {
        id: "claude-mythos-5-2",
        label: "Claude Mythos 5.2",
        context_window: Some(1_000_000),
        max_output: None,
        efforts: EFFORT_LOW_HIGH,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
    BuiltinModel {
        id: "claude-opus-5",
        label: "Claude Opus 5",
        context_window: Some(1_000_000),
        max_output: Some(128_000),
        efforts: EFFORT_ALL,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
    BuiltinModel {
        id: "claude-sonnet-5",
        label: "Claude Sonnet 5",
        context_window: Some(1_000_000),
        max_output: Some(64_000),
        efforts: EFFORT_ALL,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
    BuiltinModel {
        id: "claude-haiku-5-5",
        label: "Claude Haiku 5.5",
        context_window: Some(1_000_000),
        max_output: Some(128_000),
        efforts: EFFORT_ALL,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
];

const GEMINI_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "gemini-4-carbon",
        label: "Gemini 4 Carbon",
        context_window: Some(1_000_000),
        max_output: Some(32_768),
        efforts: EFFORT_SMALL,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
    BuiltinModel {
        id: "gemini-4-argon",
        label: "Gemini 4 Argon",
        context_window: Some(1_000_000),
        max_output: Some(65_536),
        efforts: EFFORT_SMALL,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
    BuiltinModel {
        id: "gemini-4-hydrogen",
        label: "Gemini 4 Hydrogen",
        context_window: Some(1_000_000),
        max_output: Some(65_536),
        efforts: EFFORT_SMALL,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
];

const DEEPSEEK_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "deepseek-v4.1-flash",
        label: "DeepSeek V4.1 Flash",
        context_window: Some(1_000_000),
        max_output: Some(64_000),
        efforts: EFFORT_DS,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
    BuiltinModel {
        id: "deepseek-v4-pro",
        label: "DeepSeek V4 Pro",
        context_window: Some(1_000_000),
        max_output: Some(64_000),
        efforts: EFFORT_DS,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
    BuiltinModel {
        id: "deepseek-flash",
        label: "DeepSeek Flash",
        context_window: Some(1_000_000),
        max_output: Some(65_536),
        efforts: EFFORT_DS,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
];

const KIMI_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "kimi-k3",
        label: "Kimi K3",
        context_window: Some(262_144),
        max_output: Some(16_000),
        efforts: EFFORT_KIMI,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
    BuiltinModel {
        id: "kimi-k3.1-pro",
        label: "Kimi K3.1 Pro",
        context_window: Some(262_144),
        max_output: Some(32_000),
        efforts: EFFORT_KIMI,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
    BuiltinModel {
        id: "kimi-k2.7-code",
        label: "Kimi K2.7 Code",
        context_window: Some(262_144),
        max_output: Some(32_000),
        efforts: EFFORT_NONE,
        input_modalities: MODALITY_TEXT,
        reasoning: false,
    },
];

const QWEN_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "qwen4-max",
        label: "Qwen4 Max",
        context_window: Some(1_000_000),
        max_output: Some(131_072),
        efforts: EFFORT_QWEN,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
    BuiltinModel {
        id: "qwen4-35b-a3b",
        label: "Qwen4 35B A3B",
        context_window: Some(262_144),
        max_output: Some(32_768),
        efforts: EFFORT_QWEN,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
];

const ZAI_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "glm-5.3",
        label: "GLM-5.3",
        context_window: Some(200_000),
        max_output: Some(32_768),
        efforts: EFFORT_DS,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
    BuiltinModel {
        id: "glm-5",
        label: "GLM-5",
        context_window: Some(200_000),
        max_output: Some(32_768),
        efforts: EFFORT_DS,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
];

const MINIMAX_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "MiniMax-M3",
        label: "MiniMax M3",
        context_window: Some(1_000_000),
        max_output: Some(64_000),
        efforts: EFFORT_DS,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
    BuiltinModel {
        id: "MiniMax-M3.1-Flash",
        label: "MiniMax M3.1 Flash",
        context_window: Some(1_000_000),
        max_output: Some(64_000),
        efforts: EFFORT_DS,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
];

const OPENROUTER_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "openai/gpt-6.1-sol",
        label: "GPT-6.1 Sol",
        context_window: Some(1_050_000),
        max_output: Some(128_000),
        efforts: EFFORT_LOW_HIGH,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
    BuiltinModel {
        id: "anthropic/claude-opus-5.5",
        label: "Claude Opus 5.5",
        context_window: Some(1_000_000),
        max_output: Some(128_000),
        efforts: EFFORT_LOW_HIGH,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
    BuiltinModel {
        id: "google/gemini-4-carbon",
        label: "Gemini 4 Carbon",
        context_window: Some(1_000_000),
        max_output: Some(32_768),
        efforts: EFFORT_SMALL,
        input_modalities: MODALITY_TEXT_IMAGE,
        reasoning: true,
    },
    BuiltinModel {
        id: "deepseek/deepseek-v4.1-flash",
        label: "DeepSeek V4.1 Flash",
        context_window: Some(1_000_000),
        max_output: Some(64_000),
        efforts: EFFORT_DS,
        input_modalities: MODALITY_TEXT,
        reasoning: true,
    },
];

const NO_MODELS: &[BuiltinModel] = &[];

const BEDROCK_CLAUDE_MODELS: &[BuiltinModel] = &[BuiltinModel {
    id: "global.anthropic.claude-opus-5-5",
    label: "Claude Opus 5.5",
    context_window: Some(1_000_000),
    max_output: Some(128_000),
    efforts: EFFORT_LOW_HIGH,
    input_modalities: MODALITY_TEXT_IMAGE,
    reasoning: true,
}];

const BEDROCK_OPENAI_MODELS: &[BuiltinModel] = &[BuiltinModel {
    id: "openai.gpt-oss-120b-1:0",
    label: "GPT-OSS 120B",
    context_window: Some(131_072),
    max_output: Some(128_000),
    efforts: EFFORT_SMALL,
    input_modalities: MODALITY_TEXT,
    reasoning: true,
}];

/// Every service, in the order setup tiles and pickers use.
pub const SERVICES: &[ServiceDef] = &[
    ServiceDef {
        id: "chatgpt",
        name: "ChatGPT",
        subtitle: "Your ChatGPT plan",
        api_style: ApiStyle::Responses,
        default_base: "https://api.openai.com/v1",
        auth: ServiceAuth::OAuth,
        key_env: None,
        // The plan's catalogue is account-specific and fetched live; no built-in model may be
        // offered for a sign-in provider.
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "copilot",
        name: "GitHub Copilot",
        subtitle: "Your Copilot subscription",
        api_style: ApiStyle::Chat,
        default_base: "https://api.githubcopilot.com",
        auth: ServiceAuth::OAuth,
        key_env: None,
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "anthropic",
        name: "Anthropic",
        subtitle: "API key",
        api_style: ApiStyle::Anthropic,
        default_base: "https://api.anthropic.com/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("ANTHROPIC_API_KEY"),
        models: ANTHROPIC_MODELS,
        default_model: Some("claude-opus-5-5"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "openrouter",
        name: "OpenRouter",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://openrouter.ai/api/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("OPENROUTER_API_KEY"),
        models: OPENROUTER_MODELS,
        default_model: Some("openai/gpt-6.1-sol"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "gemini",
        name: "Google Gemini",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://generativelanguage.googleapis.com/v1beta/openai",
        auth: ServiceAuth::ApiKey,
        key_env: Some("GEMINI_API_KEY"),
        models: GEMINI_MODELS,
        default_model: Some("gemini-4-carbon"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "deepseek",
        name: "DeepSeek",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.deepseek.com/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("DEEPSEEK_API_KEY"),
        models: DEEPSEEK_MODELS,
        default_model: Some("deepseek-v4.1-flash"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "moonshot",
        name: "Moonshot Kimi",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.moonshot.ai/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("MOONSHOT_API_KEY"),
        models: KIMI_MODELS,
        default_model: Some("kimi-k3"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "moonshot-cn",
        name: "Moonshot Kimi (CN)",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.moonshot.cn/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("MOONSHOT_API_KEY"),
        models: KIMI_MODELS,
        default_model: Some("kimi-k3"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "qwen",
        name: "Alibaba Qwen",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("DASHSCOPE_API_KEY"),
        models: QWEN_MODELS,
        default_model: Some("qwen4-max"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "qwen-cn",
        name: "Alibaba Qwen (CN)",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("DASHSCOPE_API_KEY"),
        models: QWEN_MODELS,
        default_model: Some("qwen4-max"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "zai",
        name: "Z.ai GLM",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.z.ai/api/paas/v4",
        auth: ServiceAuth::ApiKey,
        key_env: Some("ZAI_API_KEY"),
        models: ZAI_MODELS,
        default_model: Some("glm-5.3"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "zhipu",
        name: "Zhipu GLM (CN)",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://open.bigmodel.cn/api/paas/v4",
        auth: ServiceAuth::ApiKey,
        key_env: Some("ZHIPU_API_KEY"),
        models: ZAI_MODELS,
        default_model: Some("glm-5.3"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "minimax",
        name: "MiniMax",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.minimax.io/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("MINIMAX_API_KEY"),
        models: MINIMAX_MODELS,
        default_model: Some("MiniMax-M3"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "minimax-cn",
        name: "MiniMax (CN)",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.minimaxi.com/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("MINIMAX_API_KEY"),
        models: MINIMAX_MODELS,
        default_model: Some("MiniMax-M3"),
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "xai",
        name: "xAI",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.x.ai/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("XAI_API_KEY"),
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "groq",
        name: "Groq",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.groq.com/openai/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("GROQ_API_KEY"),
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "mistral",
        name: "Mistral",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.mistral.ai/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("MISTRAL_API_KEY"),
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "bedrock",
        name: "Amazon Bedrock",
        subtitle: "API key",
        api_style: ApiStyle::Anthropic,
        default_base: "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("AWS_BEARER_TOKEN_BEDROCK"),
        models: BEDROCK_CLAUDE_MODELS,
        default_model: Some("global.anthropic.claude-opus-5-5"),
        supported: true,
        custom_base: true,
    },
    ServiceDef {
        id: "bedrock-openai",
        name: "Bedrock (OpenAI API)",
        subtitle: "API key",
        api_style: ApiStyle::Chat,
        default_base: "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("AWS_BEARER_TOKEN_BEDROCK"),
        models: BEDROCK_OPENAI_MODELS,
        default_model: Some("openai.gpt-oss-120b-1:0"),
        supported: true,
        custom_base: true,
    },
    ServiceDef {
        id: "azure-openai",
        name: "Azure OpenAI",
        subtitle: "API key",
        api_style: ApiStyle::Responses,
        default_base: "",
        auth: ServiceAuth::ApiKey,
        key_env: Some("AZURE_OPENAI_API_KEY"),
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: true,
    },
    ServiceDef {
        id: "azure-claude",
        name: "Azure Foundry Claude",
        subtitle: "API key",
        api_style: ApiStyle::Anthropic,
        default_base: "",
        auth: ServiceAuth::ApiKey,
        key_env: Some("ANTHROPIC_FOUNDRY_API_KEY"),
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: true,
    },
    ServiceDef {
        id: "vertex",
        name: "Google Vertex AI",
        subtitle: "Google Cloud sign-in",
        api_style: ApiStyle::Chat,
        default_base: "",
        auth: ServiceAuth::Cloud,
        key_env: None,
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "vertex-claude",
        name: "Vertex AI Claude",
        subtitle: "Google Cloud sign-in",
        api_style: ApiStyle::Anthropic,
        default_base: "",
        auth: ServiceAuth::Cloud,
        key_env: None,
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "ollama",
        name: "Ollama",
        subtitle: "Runs on this computer",
        api_style: ApiStyle::Chat,
        default_base: "http://127.0.0.1:11434/v1",
        auth: ServiceAuth::None,
        key_env: None,
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "lmstudio",
        name: "LM Studio",
        subtitle: "Runs on this computer",
        api_style: ApiStyle::Chat,
        default_base: "http://127.0.0.1:1234/v1",
        auth: ServiceAuth::None,
        key_env: None,
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "aimlapi",
        name: "AI/ML API",
        subtitle: "Many models through one key",
        api_style: ApiStyle::Chat,
        default_base: "https://api.aimlapi.com/v1",
        auth: ServiceAuth::ApiKey,
        key_env: Some("AIMLAPI_KEY"),
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: false,
    },
    ServiceDef {
        id: "custom",
        name: "Custom API",
        subtitle: "Any compatible endpoint",
        api_style: ApiStyle::Chat,
        default_base: "",
        auth: ServiceAuth::ApiKey,
        key_env: Some("BAREHAND_API_KEY"),
        models: NO_MODELS,
        default_model: None,
        supported: true,
        custom_base: true,
    },
];

/// Look up a service by id.
pub fn service(id: &str) -> Option<&'static ServiceDef> {
    SERVICES.iter().find(|s| s.id == id)
}

/// The local reasoning level Codex displays as `∞` and stores as `persistent` in its config and
/// transcripts. It is never a built-in catalogue entry: only the model and the connection decide
/// whether it is offered.
pub const EFFORT_PERSISTENT: &str = "persistent";

/// The levels a fixed (non-persistent) choice is fitted against. `persistent` and `none` are
/// deliberately absent: neither is a level to "step down" to when a model stops accepting it.
const FIXED_EFFORTS: [&str; 8] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/// Whether a model supports Persistent mode (`∞`): its reasoning-effort list includes
/// `persistent`. Nothing is inferred from the model name, connection id or host — a provider
/// (or the person in a model's settings) enables it by listing `persistent` in `efforts`.
pub fn model_offers_persistent(listed_efforts: &[String]) -> bool {
    listed_efforts
        .iter()
        .any(|effort| effort.trim().eq_ignore_ascii_case(EFFORT_PERSISTENT))
}

/// The effort levels offered for a model, normalized for pickers: the fixed levels in their
/// listed order, followed by `persistent` (`∞`) once at the end when `persistent` is listed.
/// An empty list stays empty (no effort picker). Only Responses connections pass their effort
/// lists through here; Chat and Anthropic connections keep `persistent` out of their sliders.
pub fn efforts_for_model(style: ApiStyle, listed: &[String]) -> Vec<String> {
    let has_persistent = style == ApiStyle::Responses && model_offers_persistent(listed);
    let mut efforts: Vec<String> = listed
        .iter()
        .filter(|effort| !effort.trim().eq_ignore_ascii_case(EFFORT_PERSISTENT))
        .cloned()
        .collect();
    if has_persistent {
        efforts.push(EFFORT_PERSISTENT.to_owned());
    }
    efforts
}

/// Fit a chosen effort to the levels a model offers, shared by the window, ACP and delegate
/// paths. The same rule as the window's old `fit_effort`, with the persistent level handled:
///
/// * an empty offered list keeps ordinary efforts, never persistent mode;
/// * a choice the model offers is kept (including an explicit `persistent`);
/// * a `persistent` choice the model no longer offers falls back to the closest fixed level
///   (as if `max` had been chosen);
/// * any other choice maps to the closest offered fixed level, preferring the higher level on
///   a tie; `none` is avoided unless it is the only offered level.
pub fn fit_effort_choice(current: Option<&str>, offered: &[String]) -> Option<String> {
    let current = current?;
    if offered.is_empty() {
        return (!current.trim().eq_ignore_ascii_case(EFFORT_PERSISTENT)).then(|| current.to_owned());
    }
    if offered.iter().any(|effort| effort == current) {
        return Some(current.to_owned());
    }
    let target = if current == EFFORT_PERSISTENT {
        "max"
    } else if FIXED_EFFORTS.contains(&current) {
        current
    } else {
        "high"
    };
    let rank = |effort: &str| FIXED_EFFORTS.iter().position(|level| *level == effort);
    let target = rank(target)?;
    // A fallback can never opt the user into a long-running task.
    offered
        .iter()
        .filter(|effort| !effort.trim().eq_ignore_ascii_case(EFFORT_PERSISTENT))
        .min_by_key(|effort| {
            let level = rank(effort);
            (
                effort.as_str() == "none",
                level.map_or(usize::MAX, |i| i.abs_diff(target)),
                std::cmp::Reverse(level),
            )
        })
        .cloned()
}

/// Prefer the next higher fixed level, then the normal nearest-level fallback.
/// A model without an effort selector receives no invented parameter.
pub fn fit_side_chat_effort(requested: &str, offered: &[String]) -> Option<String> {
    if offered.is_empty() {
        return None;
    }
    if let Some(rank) = FIXED_EFFORTS.iter().position(|&level| level == requested) {
        for level in &FIXED_EFFORTS[rank..] {
            if let Some(effort) = offered.iter().find(|e| e.eq_ignore_ascii_case(level)) {
                return Some(effort.clone());
            }
        }
    }
    fit_effort_choice(Some(requested), offered)
}

/// The lowest reasoning effort a model offers, or `None` when it offers no fixed level.
///
/// Prefer `none` over `minimal` over `low`, and never use `persistent` for auxiliary calls.
/// If no offered level is ranked, use the provider's first non-persistent choice.
pub fn lowest_effort(offered: &[String]) -> Option<String> {
    let mut best: Option<(usize, &str)> = None;
    let mut unranked: Option<&str> = None;
    for effort in offered {
        let level = effort.trim();
        if level.is_empty() || level.eq_ignore_ascii_case(EFFORT_PERSISTENT) {
            continue;
        }
        match FIXED_EFFORTS.iter().position(|known| known.eq_ignore_ascii_case(level)) {
            Some(rank) => {
                if best.is_none_or(|(best_rank, _)| rank < best_rank) {
                    best = Some((rank, level));
                }
            }
            None => {
                if unranked.is_none() {
                    unranked = Some(level);
                }
            }
        }
    }
    best.map(|(_, level)| level.to_owned())
        .or_else(|| unranked.map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_references_split_once() {
        let r = ModelRef::parse("openrouter/openai/gpt-6.1-sol").unwrap();
        assert_eq!(r.provider, "openrouter");
        assert_eq!(r.model, "openai/gpt-6.1-sol");
        assert_eq!(r.to_string(), "openrouter/openai/gpt-6.1-sol");
        assert!(ModelRef::parse("nonslash").is_none());
        assert!(ModelRef::parse("/x").is_none());
        assert!(ModelRef::parse("x/").is_none());
        assert!(ModelRef::parse("conn /   ").is_none());
        let spaced = ModelRef::parse("  openrouter / openai/gpt-6.1-sol  ").unwrap();
        assert_eq!(spaced.provider, "openrouter");
        assert_eq!(spaced.model, "openai/gpt-6.1-sol");
        assert_eq!(spaced.to_string(), "openrouter/openai/gpt-6.1-sol");
    }

    #[test]
    fn a_connection_profile_is_enabled_unless_explicitly_disabled() {
        assert!(ConnectionConfig::default().enabled);
        let profile: ConnectionConfig = serde_json::from_str(r#"{"api_base":"http://127.0.0.1:11434/v1"}"#).unwrap();
        assert!(profile.enabled, "an omitted enabled key must not disable a profile");
        let off: ConnectionConfig = serde_json::from_str(r#"{"enabled":false}"#).unwrap();
        assert!(!off.enabled);
        let back: ConnectionConfig = serde_json::from_str(&serde_json::to_string(&profile).unwrap()).unwrap();
        assert_eq!(back, profile);
    }

    #[test]
    fn persistent_is_offered_only_when_listed_and_only_on_responses() {
        let strings = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        // No implicit model-name or host inference: omitted persistent is not offered.
        assert!(!model_offers_persistent(&strings(&["low", "high", "max"])));
        assert!(model_offers_persistent(&strings(&["low", "persistent"])));
        assert!(model_offers_persistent(&strings(&["Persistent"])));

        // Responses: listed persistent moves to the end once, never invented on an empty list.
        let with_persistent = strings(&["persistent", "low", "medium", "high"]);
        assert_eq!(
            efforts_for_model(ApiStyle::Responses, &with_persistent),
            strings(&["low", "medium", "high", "persistent"])
        );
        assert_eq!(
            efforts_for_model(ApiStyle::Responses, &strings(&["low", "high", "max"])),
            strings(&["low", "high", "max"])
        );
        assert!(efforts_for_model(ApiStyle::Responses, &[]).is_empty());

        // Chat and Anthropic have no persistent adaptation: it never appears on their sliders.
        assert_eq!(
            efforts_for_model(ApiStyle::Chat, &with_persistent),
            strings(&["low", "medium", "high"])
        );
        assert_eq!(
            efforts_for_model(ApiStyle::Anthropic, &with_persistent),
            strings(&["low", "medium", "high"])
        );
    }

    #[test]
    fn side_chat_prefers_the_next_higher_level_even_across_gaps() {
        let fit = |level, offered: &[&str]| {
            fit_side_chat_effort(level, &offered.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(fit("medium", &["max", "low", "xhigh"]).as_deref(), Some("xhigh"));
        assert_eq!(fit("medium", &["high", "medium"]).as_deref(), Some("medium"));
        assert_eq!(fit("max", &["low", "high", "persistent"]).as_deref(), Some("high"));
        assert_eq!(
            fit("persistent", &["high", "persistent"]).as_deref(),
            Some("persistent")
        );
        assert_eq!(fit("medium", &["persistent"]), None);
        assert_eq!(fit("medium", &[]), None);
    }

    #[test]
    fn lowest_effort_ranks_by_the_fixed_ladder_and_never_picks_persistent() {
        let strings = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            lowest_effort(&strings(&["low", "medium", "high"])),
            Some("low".to_owned())
        );
        assert_eq!(
            lowest_effort(&strings(&["none", "low", "high"])),
            Some("none".to_owned())
        );
        assert_eq!(
            lowest_effort(&strings(&["high", "minimal", "medium"])),
            Some("minimal".to_owned())
        );
        // The order a provider lists its levels in does not matter.
        assert_eq!(
            lowest_effort(&strings(&["max", "xhigh", "low"])),
            Some("low".to_owned())
        );
        // ∞ is never the cheapest call, and a model that offers only it leaves the level to it.
        assert_eq!(
            lowest_effort(&strings(&["persistent", "high"])),
            Some("high".to_owned())
        );
        assert_eq!(lowest_effort(&strings(&["persistent"])), None);
        // Nothing offered at all: the provider decides.
        assert_eq!(lowest_effort(&[]), None);
        // A level this build does not rank is only used when nothing else is offered.
        assert_eq!(lowest_effort(&strings(&["turbo", "low"])), Some("low".to_owned()));
        assert_eq!(lowest_effort(&strings(&["turbo"])), Some("turbo".to_owned()));
        // Case and padding never change the ranking.
        assert_eq!(lowest_effort(&strings(&[" HIGH ", "Low"])), Some("Low".to_owned()));
        assert_eq!(lowest_effort(&strings(&["", "  "])), None);
    }

    #[test]
    fn fit_effort_choice_keeps_explicit_persistent_and_falls_back_to_max_closest() {
        let with_persistent: Vec<String> = ["low", "high", "max", "persistent"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let fixed: Vec<String> = ["none", "low", "medium", "high", "xhigh", "max"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        // An explicit persistent is kept when offered, and falls back to a fixed level when not.
        assert_eq!(
            fit_effort_choice(Some("persistent"), &with_persistent),
            Some("persistent".into())
        );
        assert_eq!(fit_effort_choice(Some("persistent"), &fixed), Some("max".into()));
        // Valid choices stay; an empty offered list keeps the choice as typed.
        assert_eq!(fit_effort_choice(Some("high"), &fixed), Some("high".into()));
        assert_eq!(fit_effort_choice(Some("xhigh"), &[]), Some("xhigh".into()));
        assert_eq!(fit_effort_choice(Some("persistent"), &[]), None);
        assert_eq!(fit_effort_choice(Some("high"), &["persistent".into()]), None);
        // Closest fixed level, preferring the higher level on a tie.
        assert_eq!(
            fit_effort_choice(Some("medium"), &["low".into(), "high".into()]),
            Some("high".into())
        );
        assert_eq!(fit_effort_choice(Some("none"), &fixed), Some("none".into()));
        // `none` is avoided unless it is the only level; `persistent` is never a fitting target.
        assert_eq!(
            fit_effort_choice(Some("medium"), &["none".into(), "low".into()]),
            Some("low".into())
        );
        assert_eq!(
            fit_effort_choice(Some("medium"), &["none".into(), "persistent".into()]),
            Some("none".into())
        );
        assert_eq!(
            fit_effort_choice(Some("high"), &["low".into(), "medium".into(), "persistent".into()]),
            Some("medium".into())
        );
        assert_eq!(fit_effort_choice(None, &fixed), None);
    }

    #[test]
    fn context_windows_are_short_labels() {
        assert_eq!(format_context_window(Some(128_000)), "128K");
        assert_eq!(format_context_window(Some(1_000_000)), "1M");
        assert_eq!(format_context_window(Some(1_050_000)), "1.05M");
        assert_eq!(format_context_window(Some(262_144)), "262K");
        assert_eq!(format_context_window(Some(200_000)), "200K");
        assert_eq!(format_context_window(None), "unknown");
    }

    #[test]
    fn a_whole_number_of_millions_keeps_every_digit() {
        // A ten-million-token window is `10M`; trimming the trailing zero of the whole number
        // reported a tenth of the window to the model.
        assert_eq!(format_context_window(Some(10_000_000)), "10M");
        assert_eq!(format_context_window(Some(20_000_000)), "20M");
        assert_eq!(format_context_window(Some(100_000_000)), "100M");
        // A fraction is still trimmed down to its significant digits.
        assert_eq!(format_context_window(Some(1_500_000)), "1.5M");
        assert_eq!(format_context_window(Some(1_250_000)), "1.25M");
        assert_eq!(format_context_window(Some(10_500_000)), "10.5M");
    }

    #[test]
    fn connection_profiles_keep_their_service_and_label_in_json() {
        let profile = ConnectionConfig {
            service: Some("anthropic".into()),
            label: Some("Anthropic work".into()),
            ..Default::default()
        };
        let text = serde_json::to_string(&profile).unwrap();
        let back: ConnectionConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(back, profile);
        assert_eq!(back.service_id("anthropic-work"), "anthropic");
        // A profile without a `service` field belongs to the service named by its key.
        let base: ConnectionConfig = serde_json::from_str("{\"enabled\":true}").unwrap();
        assert_eq!(base.service_id("xai"), "xai");
        assert_eq!(base.label, None);
    }

    #[test]
    fn anthropic_defaults_to_messages_and_a_known_model() {
        let def = service("anthropic").unwrap();
        assert_eq!(def.style(None), ApiStyle::Anthropic);
        assert_eq!(def.default_model(None).as_deref(), Some("claude-opus-5-5"));
        assert_eq!(def.key_env(None), Some("ANTHROPIC_API_KEY"));
        assert!(def.models.iter().any(|model| model.id == "claude-opus-5-5"));
        assert_eq!(
            def.models
                .iter()
                .find(|model| model.id == "claude-mythos-5-2")
                .unwrap()
                .context_window,
            Some(1_000_000)
        );
    }

    #[test]
    fn the_manual_openai_api_key_service_is_retired() {
        assert!(service("openai").is_none());
        assert!(SERVICES.iter().all(|def| def.id != "openai"));
    }

    #[test]
    fn a_connection_override_wins() {
        let c = ConnectionConfig {
            api_base: Some("http://127.0.0.1:9/v1".into()),
            api_style: Some(ApiStyle::Chat),
            default_model: Some("m".into()),
            ..Default::default()
        };
        let def = service("anthropic").unwrap();
        assert_eq!(def.base(Some(&c)), "http://127.0.0.1:9/v1");
        assert_eq!(def.style(Some(&c)), ApiStyle::Chat);
        assert_eq!(def.default_model(Some(&c)).as_deref(), Some("m"));
    }

    #[test]
    fn every_service_id_is_unique() {
        let mut ids = std::collections::BTreeSet::new();
        for def in SERVICES {
            assert!(ids.insert(def.id), "duplicate service id {}", def.id);
        }
    }

    #[test]
    fn sign_in_services_do_not_depend_on_builtin_models() {
        for def in SERVICES {
            if matches!(def.auth, ServiceAuth::OAuth | ServiceAuth::Cloud) {
                assert!(
                    def.models.is_empty(),
                    "{} is a sign-in service and must use its live catalogue",
                    def.id
                );
                assert!(
                    def.default_model.is_none(),
                    "{} must take its default from the live catalogue",
                    def.id
                );
            }
        }
    }

    #[test]
    fn every_builtin_model_has_a_context_window() {
        for def in SERVICES {
            for model in def.models {
                assert!(
                    model.context_window.is_some_and(|window| window > 0),
                    "{}/{} must declare its context window",
                    def.id,
                    model.id
                );
            }
        }
    }

    #[test]
    fn key_based_azure_and_bedrock_connections_are_enabled() {
        for id in ["bedrock", "bedrock-openai", "azure-openai", "azure-claude"] {
            let def = service(id).expect("provider exists");
            assert!(def.supported, "{id} should be available");
            assert_eq!(def.auth, ServiceAuth::ApiKey);
        }

        let bedrock = service("bedrock").unwrap();
        assert_eq!(bedrock.style(None), ApiStyle::Anthropic);
        assert_eq!(
            bedrock.base(None),
            "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1"
        );
        assert_eq!(
            bedrock.default_model(None).as_deref(),
            Some("global.anthropic.claude-opus-5-5")
        );
        assert_eq!(bedrock.key_env(None), Some("AWS_BEARER_TOKEN_BEDROCK"));
        assert_eq!(
            bedrock
                .models
                .iter()
                .find(|model| model.id == "global.anthropic.claude-opus-5-5")
                .and_then(|model| model.context_window),
            Some(1_000_000)
        );

        let bedrock_openai = service("bedrock-openai").unwrap();
        assert_eq!(bedrock_openai.style(None), ApiStyle::Chat);
        assert_eq!(
            bedrock_openai.default_model(None).as_deref(),
            Some("openai.gpt-oss-120b-1:0")
        );
        assert_eq!(
            bedrock_openai
                .models
                .iter()
                .find(|model| model.id == "openai.gpt-oss-120b-1:0")
                .and_then(|model| model.context_window),
            Some(131_072)
        );

        let azure = service("azure-openai").unwrap();
        assert_eq!(azure.style(None), ApiStyle::Responses);
        assert_eq!(azure.key_env(None), Some("AZURE_OPENAI_API_KEY"));
        assert_eq!(azure.default_model(None), None);
        assert!(azure.base(None).is_empty());

        let azure_claude = service("azure-claude").unwrap();
        assert_eq!(azure_claude.style(None), ApiStyle::Anthropic);
        assert_eq!(azure_claude.key_env(None), Some("ANTHROPIC_FOUNDRY_API_KEY"));
        assert_eq!(azure_claude.default_model(None), None);
    }
}
