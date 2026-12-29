//! Live model-list discovery for API-key and local connections.
//!
//! This reads a service's `GET /models` endpoint once, using the same wire protocol and auth
//! headers as model calls. The reference keeps the result beside the connection, so a later
//! model picker or Settings page can use it without touching the network again.

use std::collections::BTreeSet;

use barehand_core::CancelToken;
use barehand_core::models::{ApiStyle, EFFORT_PERSISTENT, ModelEntry, ServiceAuth, ServiceDef};
#[cfg(test)]
use barehand_http::ResponseSink;
use barehand_http::{HttpError, HttpErrorKind, HttpRequest, HttpTimeouts, Transport, WinHttpTransport};
use serde_json::Value;

const MAX_MODELS: usize = 1_000;
const MAX_BODY: usize = 4 * 1024 * 1024;
const DISCOVERY_TIMEOUT_MS: u32 = 5_000;

/// The effective connection settings used for one model-list request.
#[derive(Clone, Debug)]
pub(crate) struct DiscoveryTarget {
    pub(crate) style: ApiStyle,
    pub(crate) base_url: String,
    pub(crate) api_key: Option<String>,
    /// Extra request headers, used by the Copilot gateway.
    pub(crate) extra_headers: Vec<(String, String)>,
}

/// Whether this connection can ask its service for a live model list.
///
/// The GitHub token exchange supplies Copilot's list, and the ChatGPT plan token supplies the
/// Codex account catalog. Bedrock has no list endpoint for the two APIs used here, and Azure
/// addresses a deployment rather than listing the models a deployment can call.
pub(crate) fn supports(service: &ServiceDef) -> bool {
    service.supported
        && (matches!(service.auth, ServiceAuth::ApiKey | ServiceAuth::None)
            || matches!(service.id, "copilot" | "chatgpt"))
        && !matches!(
            service.id,
            "bedrock" | "bedrock-openai" | "azure-openai" | "azure-claude"
        )
}

/// Fetch and normalize the model list from the connection's `/models` endpoint.
pub(crate) fn fetch_models(target: &DiscoveryTarget, cancel: &CancelToken) -> Result<Vec<ModelEntry>, String> {
    fetch_models_with(target, &WinHttpTransport::default(), cancel)
}

fn fetch_models_with(
    target: &DiscoveryTarget,
    transport: &dyn Transport,
    cancel: &CancelToken,
) -> Result<Vec<ModelEntry>, String> {
    let base = target.base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("Enter the service's API address before fetching models.".to_owned());
    }
    let mut request = model_list_request(format!("{base}/models"));
    if let Some(key) = target.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty()) {
        match target.style {
            ApiStyle::Chat | ApiStyle::Responses => {
                request = request.header("Authorization", format!("Bearer {key}"));
            }
            ApiStyle::Anthropic => {
                request = request
                    .header("x-api-key", key)
                    .header("anthropic-version", "2023-06-01");
            }
        }
    }
    for (name, value) in &target.extra_headers {
        request = request.header(name.clone(), value.clone());
    }
    send_models_request(transport, cancel, request)
}

/// Fetch the signed-in ChatGPT account's model catalog. The plan token is refreshed first and
/// the rotated refresh token is saved immediately; the catalog request uses the Codex backend
/// address and the same account headers as turns.
pub(crate) fn fetch_chatgpt_models(
    connection_id: &str,
    stored: Option<&str>,
    cancel: &CancelToken,
) -> Result<Vec<ModelEntry>, String> {
    let transport = WinHttpTransport::default();
    let tokens = crate::connections::chatgpt_tokens(&transport, cancel, connection_id, stored)?;
    fetch_chatgpt_models_with(&tokens, &transport, cancel)
}

fn fetch_chatgpt_models_with(
    tokens: &crate::chatgpt::Tokens,
    transport: &dyn Transport,
    cancel: &CancelToken,
) -> Result<Vec<ModelEntry>, String> {
    let mut request = model_list_request(format!(
        "{}/models?client_version={}",
        crate::chatgpt::API_BASE,
        crate::chatgpt::CODEX_CLIENT_VERSION
    ))
    .header("Authorization", format!("Bearer {}", tokens.access_token));
    for (name, value) in crate::chatgpt::plan_headers(tokens.account_id.as_deref()) {
        request = request.header(name, value);
    }
    send_models_request(transport, cancel, request)
}

/// Refresh one signed-in provider's live catalogue for the window's background model refresh.
/// Only OAuth providers have these list endpoints in Barehand.
pub(crate) fn fetch_for_connection(
    service: &str,
    connection_id: &str,
    stored: Option<&str>,
    cancel: &CancelToken,
) -> Result<Vec<ModelEntry>, String> {
    match service {
        "chatgpt" => fetch_chatgpt_models(connection_id, stored, cancel),
        "copilot" => {
            let github = stored
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .ok_or("Sign in with GitHub before fetching models.")?;
            let transport = WinHttpTransport::default();
            let session = crate::copilot::exchange(&transport, cancel, github)?;
            let target = DiscoveryTarget {
                style: ApiStyle::Chat,
                base_url: session.api,
                api_key: Some(session.token),
                extra_headers: crate::copilot::api_headers(),
            };
            fetch_models_with(&target, &transport, cancel)
        }
        _ => Err("This connection does not provide a live model list.".to_owned()),
    }
}

fn model_list_request(url: String) -> HttpRequest {
    let mut request = HttpRequest::get(url);
    request.timeouts = HttpTimeouts {
        resolve_ms: DISCOVERY_TIMEOUT_MS,
        connect_ms: DISCOVERY_TIMEOUT_MS,
        send_ms: DISCOVERY_TIMEOUT_MS,
        receive_poll_ms: 250,
        idle_ms: DISCOVERY_TIMEOUT_MS,
    };
    request
}

fn send_models_request(
    transport: &dyn Transport,
    cancel: &CancelToken,
    request: HttpRequest,
) -> Result<Vec<ModelEntry>, String> {
    let (status, body) = request
        .read_body(transport, cancel, MAX_BODY)
        .map_err(|error| transport_message(&error))?;
    if !(200..300).contains(&status) {
        return Err(status_message(status));
    }
    let value: Value =
        serde_json::from_slice(&body).map_err(|_| "The service returned an unexpected model list.".to_owned())?;
    let models = parse_models(value)?;
    if models.is_empty() {
        return Err("The service returned no models.".to_owned());
    }
    Ok(models)
}

fn transport_message(error: &HttpError) -> String {
    match error.kind {
        HttpErrorKind::Cancelled => "The model list request was cancelled.".to_owned(),
        HttpErrorKind::Timeout => "The model list request timed out. Check the service and try again.".to_owned(),
        HttpErrorKind::Dns | HttpErrorKind::Connect | HttpErrorKind::Network | HttpErrorKind::Tls => {
            "Could not reach the service to list models.".to_owned()
        }
        HttpErrorKind::Protocol => "The service's model list response could not be read.".to_owned(),
        HttpErrorKind::InvalidRequest => "The service's API address is not valid for model discovery.".to_owned(),
        HttpErrorKind::Sink => "The service's model list response was too large or could not be read.".to_owned(),
    }
}

fn status_message(status: u16) -> String {
    match status {
        300..=399 => "The API returned a redirect. Configure the final API address instead.".to_owned(),
        401 | 403 => format!("Authentication failed (HTTP {status}). Check the API key."),
        404 | 405 => "This service does not support model discovery. Enter model IDs manually.".to_owned(),
        429 => "The service is rate limiting model requests. Try again later.".to_owned(),
        500..=599 => format!("The service could not list models (HTTP {status})."),
        _ => format!("The service refused the model list request (HTTP {status})."),
    }
}

fn parse_models(value: Value) -> Result<Vec<ModelEntry>, String> {
    let entries = match value {
        Value::Object(mut object) => object.remove("data").or_else(|| object.remove("models")),
        Value::Array(entries) => Some(Value::Array(entries)),
        _ => None,
    };
    let Some(Value::Array(entries)) = entries else {
        return Err("The service returned an unexpected model list.".to_owned());
    };
    let mut models = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in entries {
        if models.len() >= MAX_MODELS {
            break;
        }
        let Some(object) = entry.as_object() else {
            continue;
        };
        // The ChatGPT plan catalog marks picker entries with `visibility: "list"`; the account
        // may also receive hidden/internal models that must not be offered for selection.
        if object
            .get("visibility")
            .and_then(Value::as_str)
            .is_some_and(|visibility| !visibility.eq_ignore_ascii_case("list"))
        {
            continue;
        }
        let Some(id) = object
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| object.get("slug").and_then(Value::as_str))
            .or_else(|| object.get("name").and_then(Value::as_str))
        else {
            continue;
        };
        let id = id.trim();
        if !valid_model_id(id) || !seen.insert(id.to_owned()) {
            continue;
        }
        let label = object
            .get("display_name")
            .and_then(Value::as_str)
            .or_else(|| object.get("name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(id);
        let limits = object.get("limits").and_then(Value::as_object).or_else(|| {
            object
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("limits"))
                .and_then(Value::as_object)
        });
        // Copilot reports the total window and the smaller prompt budget separately. The prompt
        // budget is what the conversation can actually send; use it when both are present.
        let prompt_window = limits.and_then(|limits| positive_field(limits, &["max_prompt_tokens", "max_prompt"]));
        let context_window = positive_field(
            object,
            &[
                "context_window",
                "context_length",
                "max_input_tokens",
                "input_token_limit",
                "max_model_len",
            ],
        )
        .or_else(|| {
            limits.and_then(|limits| {
                positive_field(
                    limits,
                    &["max_context_window_tokens", "max_context_window", "context_window"],
                )
            })
        });
        let Some(context_window) = prompt_window.or(context_window) else {
            continue;
        };
        let efforts = reasoning_efforts(object);
        let modalities = input_modalities(object);
        let has_efforts = !efforts.is_empty()
            || object
                .get("supported_reasoning_levels")
                .is_some_and(|levels| levels.as_array().is_some_and(|levels| !levels.is_empty()));
        models.push(ModelEntry {
            id: id.to_owned(),
            label: label.chars().filter(|c| !c.is_control()).take(200).collect(),
            context_window: Some(context_window),
            max_output: positive_field(object, &["max_output_tokens"])
                .or_else(|| limits.and_then(|limits| positive_field(limits, &["max_output_tokens", "max_output"]))),
            efforts,
            input_modalities: if modalities.is_empty() {
                ModelEntry::default().input_modalities
            } else {
                modalities
            },
            reasoning: has_efforts,
            delegate_allowed: true,
        });
    }
    Ok(models)
}

pub(crate) fn valid_model_id(id: &str) -> bool {
    !id.is_empty() && id.chars().count() <= 1_000 && !id.chars().any(char::is_control)
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Merge {
    pub added: usize,
    pub updated: usize,
}

/// Existing entries keep their labels and limits. An upgrade of an existing model must
/// invalidate the same picker caches as an addition, even when the list length is unchanged.
pub(crate) fn merge_models<'a>(
    saved: &mut Vec<ModelEntry>,
    discovered: impl IntoIterator<Item = &'a ModelEntry>,
) -> Merge {
    let mut changes = Merge::default();
    for model in discovered {
        if model.context_window.is_none() {
            continue;
        }
        if let Some(existing) = saved.iter_mut().find(|existing| existing.id == model.id) {
            let mut changed = false;
            if existing.context_window.is_none() {
                existing.context_window = model.context_window;
                changed = true;
            }
            if existing.max_output.is_none() && model.max_output.is_some() {
                existing.max_output = model.max_output;
                changed = true;
            }
            if existing.efforts.is_empty() && !model.efforts.is_empty() {
                existing.efforts.clone_from(&model.efforts);
                changed = true;
            } else if !existing
                .efforts
                .iter()
                .any(|effort| effort.trim().eq_ignore_ascii_case(EFFORT_PERSISTENT))
                && model
                    .efforts
                    .iter()
                    .any(|effort| effort.trim().eq_ignore_ascii_case(EFFORT_PERSISTENT))
            {
                // A saved entry from before the catalogue learned about persistent still keeps
                // its person-edited levels. Persistent is only appended at the end, so an
                // existing upgrade shows the infinity level without replacing anything else.
                existing.efforts.push(EFFORT_PERSISTENT.to_owned());
                changed = true;
            }
            if existing.label.trim().is_empty() && !model.label.trim().is_empty() {
                existing.label.clone_from(&model.label);
                changed = true;
            }
            // A later fetch can reveal modalities the service did not report before. Keep every
            // capability already recorded (a person's manual choice included) and add the new
            // ones, so a refresh never downgrades a full-modality model to text-only.
            for modality in &model.input_modalities {
                if !existing
                    .input_modalities
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(modality))
                {
                    existing.input_modalities.push(modality.clone());
                    changed = true;
                }
            }
            if !existing
                .input_modalities
                .iter()
                .any(|modality| modality.eq_ignore_ascii_case("text"))
            {
                existing.input_modalities.insert(0, "text".into());
                changed = true;
            }
            changes.updated += usize::from(changed);
            continue;
        }
        saved.push(model.clone());
        changes.added += 1;
    }
    changes
}

/// Reasoning levels the service reports for one model, in its order. Codex sends objects with an
/// `effort` field; other compatible services use bare strings. Third-party gateways use a mix of
/// `supported_reasoning_levels`, `reasoning_levels`, `reasoning_efforts`, `efforts` or a nested
/// `capabilities.reasoning` block, so all of those spellings count — and a model listing
/// `persistent` is thereby marked as supporting persistent mode.
fn reasoning_efforts(object: &serde_json::Map<String, Value>) -> Vec<String> {
    let capabilities = object.get("capabilities").and_then(Value::as_object);
    let reasoning = object.get("reasoning").and_then(Value::as_object).or_else(|| {
        capabilities
            .and_then(|caps| caps.get("reasoning"))
            .and_then(Value::as_object)
    });
    let levels = [
        object.get("supported_reasoning_levels"),
        object.get("reasoning_levels"),
        object.get("reasoning_efforts"),
        object.get("efforts"),
        reasoning.and_then(|r| r.get("supported_efforts")),
        reasoning.and_then(|r| r.get("efforts")),
        reasoning.and_then(|r| r.get("supported_reasoning_levels")),
        reasoning.and_then(|r| r.get("levels")),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_array);
    let Some(levels) = levels else {
        return Vec::new();
    };
    let mut efforts = Vec::new();
    for level in levels {
        let Some(effort) = level
            .as_str()
            .or_else(|| level.get("effort").and_then(Value::as_str))
            .or_else(|| level.get("id").and_then(Value::as_str))
            .or_else(|| level.get("name").and_then(Value::as_str))
            .map(str::trim)
        else {
            continue;
        };
        let effort = effort.to_ascii_lowercase();
        if effort.is_empty()
            || effort.len() > 40
            || !effort.chars().all(|character| character.is_ascii_graphic())
            || efforts.contains(&effort)
        {
            continue;
        }
        efforts.push(effort);
    }
    efforts
}

fn input_modalities(object: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    collect_modalities(object.get("input_modalities"), &mut out);
    if let Some(architecture) = object.get("architecture").and_then(Value::as_object) {
        collect_modalities(architecture.get("input_modalities"), &mut out);
    }
    if let Some(modalities) = object.get("modalities").and_then(Value::as_object) {
        collect_modalities(modalities.get("input"), &mut out);
        collect_modalities(modalities.get("input_modalities"), &mut out);
    }
    if let Some(capabilities) = object.get("capabilities").and_then(Value::as_object) {
        collect_modalities(capabilities.get("input_modalities"), &mut out);
        collect_modalities(capabilities.get("modalities"), &mut out);
        if let Some(modalities) = capabilities.get("modalities").and_then(Value::as_object) {
            collect_modalities(modalities.get("input"), &mut out);
        }
        // Anthropic lists per-capability support objects; Copilot uses booleans under
        // `supports`. Both spellings appear in compatible gateways.
        for (key, modality) in [
            ("image_input", "image"),
            ("vision", "image"),
            ("image", "image"),
            ("audio_input", "audio"),
            ("audio", "audio"),
        ] {
            if capability_supported(capabilities.get(key)) {
                push_modality(&mut out, modality);
            }
        }
        if let Some(supports) = capabilities.get("supports").and_then(Value::as_object) {
            for (key, modality) in [
                ("vision", "image"),
                ("image_input", "image"),
                ("audio", "audio"),
                ("audio_input", "audio"),
            ] {
                if supports.get(key).and_then(Value::as_bool) == Some(true) {
                    push_modality(&mut out, modality);
                }
            }
        }
    }
    if out.is_empty() {
        return Vec::new();
    }
    if !out.iter().any(|modality| modality == "text") {
        out.insert(0, "text".into());
    }
    out
}

fn capability_supported(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(supported)) => *supported,
        Some(Value::Object(object)) => object.get("supported").and_then(Value::as_bool) == Some(true),
        _ => false,
    }
}

fn collect_modalities(value: Option<&Value>, out: &mut Vec<String>) {
    let Some(items) = value.and_then(Value::as_array) else {
        return;
    };
    for item in items {
        if let Some(modality) = item.as_str() {
            push_modality(out, modality);
        }
    }
}

fn push_modality(out: &mut Vec<String>, modality: &str) {
    let modality = modality.trim().to_ascii_lowercase();
    let modality = match modality.as_str() {
        "images" | "image_url" | "vision" => "image",
        "audios" | "audio_url" | "speech" => "audio",
        "input_text" => "text",
        _ => modality.as_str(),
    };
    if modality.is_empty()
        || modality.len() > 40
        || !modality.chars().all(|character| character.is_ascii_graphic())
        || !matches!(modality, "text" | "image" | "audio")
        || out.iter().any(|known| known == modality)
    {
        return;
    }
    out.push(modality.to_owned());
}

fn number_field(object: &serde_json::Map<String, Value>, names: &[&str]) -> Option<u32> {
    names.iter().find_map(|name| {
        let value = object.get(*name)?;
        value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|number| number.is_finite() && *number > 0.0 && *number <= f64::from(u32::MAX))
                    .map(|number| number.round() as u32)
            })
    })
}

fn positive_field(object: &serde_json::Map<String, Value>, names: &[&str]) -> Option<u32> {
    number_field(object, names).filter(|value| *value > 0)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct FakeTransport {
        response: Option<(u16, Vec<u8>)>,
        error: Option<HttpError>,
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl FakeTransport {
        fn new(status: u16, body: &str) -> Self {
            Self {
                response: Some((status, body.as_bytes().to_vec())),
                error: None,
                requests: Mutex::new(Vec::new()),
            }
        }

        fn timed_out() -> Self {
            Self {
                response: None,
                error: Some(HttpError::new(HttpErrorKind::Timeout, "fixture timeout")),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn request(&self) -> HttpRequest {
            self.requests
                .lock()
                .expect("request lock")
                .first()
                .cloned()
                .expect("a request was sent")
        }
    }

    impl Transport for FakeTransport {
        fn send(
            &self,
            request: &HttpRequest,
            _cancel: &CancelToken,
            sink: &mut dyn ResponseSink,
        ) -> Result<(), HttpError> {
            self.requests.lock().expect("request lock").push(request.clone());
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            let (status, body) = self.response.as_ref().expect("a fixture response");
            sink.on_head(*status, &[])?;
            sink.on_data(body)?;
            sink.on_end()?;
            Ok(())
        }
    }

    #[test]
    fn discovery_passes_the_form_cancellation_to_transport() {
        struct WaitForCancellation;
        impl Transport for WaitForCancellation {
            fn send(&self, _: &HttpRequest, cancel: &CancelToken, _: &mut dyn ResponseSink) -> Result<(), HttpError> {
                assert!(cancel.wait_timeout(std::time::Duration::from_secs(2)));
                Err(HttpError::cancelled())
            }
        }
        let token = CancelToken::new();
        token.cancel();
        let target = DiscoveryTarget {
            style: ApiStyle::Chat,
            base_url: "https://fixture.invalid/v1".into(),
            api_key: None,
            extra_headers: vec![],
        };
        assert_eq!(
            fetch_models_with(&target, &WaitForCancellation, &token).unwrap_err(),
            "The model list request was cancelled."
        );
    }

    #[test]
    fn openai_compatible_connections_get_their_model_list_with_a_bearer_token() {
        let transport = FakeTransport::new(
            200,
            r#"{"data":[
                {"id":"grok-4.7","display_name":"Grok 4.7","context_length":131072},
                {"id":"grok-4.7","display_name":"Duplicate"},
                {"id":"  ","name":"blank"},
                {"id":"labelled","name":"Labelled model","context_length":64000},
                {"id":"line\nbreak"},
                {"id":"numbered","max_output_tokens":16384,"context_length":32000},
                {"id":"no-window","display_name":"No window"}
            ]}"#,
        );
        let target = DiscoveryTarget {
            style: ApiStyle::Chat,
            base_url: "https://api.example/v1/".to_owned(),
            api_key: Some("fixture-key".into()),
            extra_headers: Vec::new(),
        };
        let models = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "grok-4.7");
        assert_eq!(models[0].label, "Grok 4.7");
        assert_eq!(models[0].context_window, Some(131_072));
        assert_eq!(models[1].id, "labelled");
        assert_eq!(models[1].label, "Labelled model");
        assert_eq!(models[1].context_window, Some(64_000));
        assert_eq!(models[2].max_output, Some(16_384));
        assert_eq!(models[2].context_window, Some(32_000));
        assert!(!models.iter().any(|model| model.id == "no-window"));
        let request = transport.request();
        assert_eq!(request.url, "https://api.example/v1/models");
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer fixture-key")
        );
    }

    #[test]
    fn anthropic_connections_use_anthropic_headers() {
        let transport = FakeTransport::new(
            200,
            r#"{"data":[{"id":"claude-opus-5-5","display_name":"Claude Opus 5.5","max_input_tokens":200000}]}"#,
        );
        let target = DiscoveryTarget {
            style: ApiStyle::Anthropic,
            base_url: "https://api.example/v1".to_owned(),
            api_key: Some("fixture-key".into()),
            extra_headers: Vec::new(),
        };
        let models = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap();
        assert_eq!(models[0].label, "Claude Opus 5.5");
        assert_eq!(models[0].context_window, Some(200_000));
        let request = transport.request();
        assert_eq!(request.url, "https://api.example/v1/models");
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "x-api-key" && value == "fixture-key")
        );
        assert!(request.headers.iter().any(|(name, _)| name == "anthropic-version"));
        assert!(!request.headers.iter().any(|(name, _)| name == "Authorization"));
    }

    #[test]
    fn anthropic_listing_at_another_address_never_inherits_an_environment_key() {
        let transport = FakeTransport::new(200, r#"{"data":[{"id":"claude-sonnet-5","max_input_tokens":200000}]}"#);
        // Barehand writes this request itself and reads only the connection's resolved target.
        // There is no Anthropic SDK below it that could fall back to ANTHROPIC_API_KEY or
        // ANTHROPIC_AUTH_TOKEN when the selected address has no key.
        let target = DiscoveryTarget {
            style: ApiStyle::Anthropic,
            base_url: "https://gateway.example/anthropic/v1".to_owned(),
            api_key: None,
            extra_headers: Vec::new(),
        };
        let models = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap();
        assert_eq!(models[0].id, "claude-sonnet-5");
        let request = transport.request();
        assert_eq!(request.url, "https://gateway.example/anthropic/v1/models");
        assert!(
            !request.headers.iter().any(|(name, _)| {
                name.eq_ignore_ascii_case("x-api-key") || name.eq_ignore_ascii_case("Authorization")
            })
        );
    }

    #[test]
    fn copilot_discovery_uses_the_copilot_token_and_integration_headers() {
        let transport = FakeTransport::new(
            200,
            r#"{"data":[
                {"id":"gpt-4o","limits":{"max_context_window_tokens":128000,"max_prompt_tokens":64000,"max_output_tokens":16000}},
                {"id":"claude-sonnet-4","capabilities":{"limits":{"max_context_window_tokens":216000,"max_prompt_tokens":200000,"max_output_tokens":32000}}}
            ]}"#,
        );
        let target = DiscoveryTarget {
            style: ApiStyle::Chat,
            base_url: "https://api.githubcopilot.com".to_owned(),
            api_key: Some("tid_copilot".into()),
            extra_headers: crate::copilot::api_headers(),
        };
        let models = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gpt-4o");
        assert_eq!(models[0].context_window, Some(64_000));
        assert_eq!(models[0].max_output, Some(16_000));
        assert_eq!(models[1].context_window, Some(200_000));
        assert_eq!(models[1].max_output, Some(32_000));
        let request = transport.request();
        assert_eq!(request.url, "https://api.githubcopilot.com/models");
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer tid_copilot")
        );
        assert!(request.headers.iter().any(|(name, _)| name == "Copilot-Integration-Id"));
        assert!(request.headers.iter().any(|(name, _)| name == "Editor-Version"));
    }

    #[test]
    fn chatgpt_plan_discovery_reads_the_codex_catalog_and_hides_internal_models() {
        let transport = FakeTransport::new(
            200,
            r#"{"models":[
                {"slug":"gpt-6.2-sol","display_name":"GPT-6.2 Sol","visibility":"list","context_window":500000,
                 "supported_reasoning_levels":[{"effort":"low","description":"Light"},{"effort":"high","description":"Deep"}],
                 "input_modalities":["text","image"]},
                {"slug":"gpt-6.2-astra","display_name":"GPT-6.2 Astra","visibility":"list","context_window":1050000},
                {"slug":"gpt-6.3-astra","display_name":"GPT-6.3 Astra","visibility":"list","context_window":1050000,"input_modalities":["text","image","audio"]},
                {"slug":"internal-test-model","display_name":"Internal","visibility":"hide"},
                {"display_name":"No slug","visibility":"list"}
            ]}"#,
        );
        let tokens = crate::chatgpt::Tokens {
            access_token: "at".into(),
            refresh_token: None,
            expires_at: 0,
            account_id: Some("acct".into()),
        };
        let models = fetch_chatgpt_models_with(&tokens, &transport, &CancelToken::new()).unwrap();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["gpt-6.2-sol", "gpt-6.2-astra", "gpt-6.3-astra"]);
        assert_eq!(models[0].label, "GPT-6.2 Sol");
        assert_eq!(models[0].context_window, Some(500_000));
        assert_eq!(models[0].efforts, ["low", "high"]);
        assert_eq!(models[0].input_modalities, ["text", "image"]);
        assert_eq!(models[2].input_modalities, ["text", "image", "audio"]);
        let request = transport.request();
        assert_eq!(
            request.url,
            format!(
                "{}/models?client_version={}",
                crate::chatgpt::API_BASE,
                crate::chatgpt::CODEX_CLIENT_VERSION
            )
        );
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer at")
        );
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "chatgpt-account-id" && value == "acct")
        );
        assert!(!request.follow_redirects);
    }

    #[test]
    fn keyless_connections_send_no_auth_headers() {
        let transport = FakeTransport::new(200, r#"{"data":[{"id":"local-model","context_length":8192}]}"#);
        let target = DiscoveryTarget {
            style: ApiStyle::Chat,
            base_url: "http://127.0.0.1:11434/v1".to_owned(),
            api_key: None,
            extra_headers: Vec::new(),
        };
        let models = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap();
        assert_eq!(models[0].id, "local-model");
        let request = transport.request();
        assert!(
            !request
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("Authorization") || name.eq_ignore_ascii_case("x-api-key"))
        );
    }

    #[test]
    fn discovery_errors_keep_response_content_out_of_the_message() {
        let transport = FakeTransport::new(401, r#"{"error":{"message":"private fixture text"}}"#);
        let target = DiscoveryTarget {
            style: ApiStyle::Chat,
            base_url: "https://api.example/v1".to_owned(),
            api_key: Some("fixture-key".into()),
            extra_headers: Vec::new(),
        };
        let error = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap_err();
        assert!(error.contains("Authentication failed (HTTP 401)"));
        assert!(!error.contains("private fixture text"));

        let unsupported = FakeTransport::new(404, "not found");
        let error = fetch_models_with(&target, &unsupported, &CancelToken::new()).unwrap_err();
        assert!(error.contains("manually"));
        assert!(!error.contains("not found"));

        let timeout = FakeTransport::timed_out();
        let error = fetch_models_with(&target, &timeout, &CancelToken::new()).unwrap_err();
        assert!(error.contains("timed out"));
        assert!(!error.contains("fixture timeout"));
    }

    #[test]
    fn model_lists_need_a_usable_shape_and_skip_bad_entries() {
        assert!(parse_models(serde_json::json!({"data": []})).unwrap().is_empty());
        assert!(parse_models(serde_json::json!({"object": "list"})).is_err());
        let models = parse_models(serde_json::json!({
            "data": [{"id": "one", "context_length": 1000}, {"id": "bad\u{0007}id"}, "not-an-object"]
        }))
        .unwrap();
        assert_eq!(models.len(), 1);
    }

    #[test]
    fn model_lists_read_modalities_from_nested_capability_shapes() {
        let models = parse_models(serde_json::json!({"data": [
            {"id":"router-vision","context_length":1000,"architecture":{"input_modalities":["text","image"]}},
            {"id":"anthropic-vision","context_length":1000,"capabilities":{"image_input":{"supported":true}}},
            {"id":"copilot-mixed","context_length":1000,"capabilities":{"supports":{"vision":true,"audio":true}}},
            {"id":"text-only","context_length":1000},
            {"id":"aliases","context_length":1000,"input_modalities":["images","audios"]}
        ]}))
        .unwrap();
        let modalities = |id: &str| {
            models
                .iter()
                .find(|model| model.id == id)
                .unwrap()
                .input_modalities
                .clone()
        };
        assert_eq!(modalities("router-vision"), ["text", "image"]);
        assert_eq!(modalities("anthropic-vision"), ["text", "image"]);
        assert_eq!(modalities("copilot-mixed"), ["text", "image", "audio"]);
        assert_eq!(modalities("text-only"), ["text"]);
        assert_eq!(modalities("aliases"), ["text", "image", "audio"]);
    }

    #[test]
    fn only_live_list_supported_connections_offer_discovery() {
        let service = |id: &str| barehand_core::models::service(id).unwrap();
        assert!(supports(service("anthropic")));
        assert!(supports(service("xai")));
        assert!(supports(service("ollama")));
        assert!(supports(service("custom")));
        assert!(!supports(service("azure-openai")));
        assert!(!supports(service("azure-claude")));
        assert!(!supports(service("bedrock")));
        assert!(!supports(service("bedrock-openai")));
        assert!(supports(service("chatgpt")));
        assert!(supports(service("copilot")));
        assert!(!supports(service("vertex")));
    }

    #[test]
    fn refreshing_models_fills_missing_metadata_without_replacing_edits() {
        let mut saved = vec![ModelEntry {
            id: "gpt-6.3-astra".into(),
            label: "My name".into(),
            context_window: Some(900_000),
            max_output: None,
            efforts: Vec::new(),
            ..ModelEntry::default()
        }];
        let added = merge_models(
            &mut saved,
            &[
                ModelEntry {
                    id: "gpt-6.3-astra".into(),
                    label: "Fetched name".into(),
                    context_window: Some(1_050_000),
                    max_output: Some(128_000),
                    efforts: vec!["low".into(), "ultra".into()],
                    input_modalities: vec!["text".into(), "image".into(), "audio".into()],
                    ..ModelEntry::default()
                },
                ModelEntry {
                    id: "gpt-6.2-sol".into(),
                    label: "GPT-6.2 Sol".into(),
                    context_window: Some(500_000),
                    ..ModelEntry::default()
                },
                ModelEntry {
                    id: "no-window".into(),
                    label: "No window".into(),
                    ..ModelEntry::default()
                },
            ],
        );
        assert_eq!(added, Merge { added: 1, updated: 1 });
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].label, "My name");
        assert_eq!(saved[0].context_window, Some(900_000));
        assert_eq!(saved[0].max_output, Some(128_000));
        assert_eq!(saved[0].efforts, ["low", "ultra"]);
        assert_eq!(saved[0].input_modalities, ["text", "image", "audio"]);
        assert_eq!(saved[1].id, "gpt-6.2-sol");
        assert!(!saved.iter().any(|model| model.id == "no-window"));
    }

    #[test]
    fn chatgpt_catalog_keeps_listed_persistent_only_and_parses_the_listed_level() {
        let transport = FakeTransport::new(
            200,
            r#"{"models":[
                {"slug":"gpt-6.3-astra","display_name":"GPT-6.3 Astra","visibility":"list","context_window":1050000,
                 "supported_reasoning_levels":[
                     {"effort":"low","description":"Light"},{"effort":"medium","description":"Balance"},
                     {"effort":"high","description":"Deep"},{"effort":"xhigh","description":"Extra"},
                     {"effort":"max","description":"Maximum"},{"effort":"ultra","description":"Ultra"},
                     {"effort":"persistent","description":"Keep working on long-running tasks"}
                 ]},
                {"slug":"gpt-6.3-astra-2026-12-10","display_name":"GPT-6.3 Astra snapshot","visibility":"list","context_window":1050000,
                 "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"},{"effort":"max"}]},
                {"slug":"gpt-6.3-sol","display_name":"GPT-6.3 Sol","visibility":"list","context_window":500000,
                 "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]}
            ]}"#,
        );
        let tokens = crate::chatgpt::Tokens {
            access_token: "at".into(),
            refresh_token: None,
            expires_at: 0,
            account_id: None,
        };
        let models = fetch_chatgpt_models_with(&tokens, &transport, &CancelToken::new()).unwrap();
        let astra = models.iter().find(|model| model.id == "gpt-6.3-astra").unwrap();
        // The listed `persistent` level is kept (not filtered out) and appears after the others.
        assert_eq!(
            astra.efforts,
            ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"]
        );
        assert!(astra.reasoning);
        // Nothing is appended when the listing omits persistent, even for an Astra model.
        let snapshot = models
            .iter()
            .find(|model| model.id == "gpt-6.3-astra-2026-12-10")
            .unwrap();
        assert_eq!(snapshot.efforts, ["low", "high", "max"]);
        let sol = models.iter().find(|model| model.id == "gpt-6.3-sol").unwrap();
        assert_eq!(sol.efforts, ["low", "high"]);
    }

    #[test]
    fn discovery_only_offers_persistent_on_official_hosts_or_when_listed() {
        // A third-party relay listing an Astra model without persistent does not gain it.
        let transport = FakeTransport::new(
            200,
            r#"{"data":[{"id":"gpt-6.3-astra","context_length":1050000,
                "supported_reasoning_levels":["low","high","max"]}]}"#,
        );
        let target = DiscoveryTarget {
            style: ApiStyle::Chat,
            base_url: "https://relay.example/v1".to_owned(),
            api_key: Some("k".into()),
            extra_headers: Vec::new(),
        };
        let models = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap();
        assert_eq!(models[0].efforts, ["low", "high", "max"]);

        // Even the official OpenAI host does not gain persistent when the listing omits it.
        let transport = FakeTransport::new(
            200,
            r#"{"data":[{"id":"gpt-6.3-astra","context_length":1050000,
                "supported_reasoning_levels":["low","high","max"]}]}"#,
        );
        let target = DiscoveryTarget {
            style: ApiStyle::Responses,
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: Some("k".into()),
            extra_headers: Vec::new(),
        };
        let models = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap();
        assert_eq!(models[0].efforts, ["low", "high", "max"]);

        // Discovery stores what the catalogue actually listed; picker normalization
        // (efforts_for_model with the connection's ApiStyle) orders and scopes `persistent`.
        let transport = FakeTransport::new(
            200,
            r#"{"data":[{"id":"vendor-astra","context_length":1050000,
                "supported_reasoning_levels":["persistent","low","high","max"]}]}"#,
        );
        let target = DiscoveryTarget {
            style: ApiStyle::Responses,
            base_url: "https://relay.example/v1".to_owned(),
            api_key: Some("k".into()),
            extra_headers: Vec::new(),
        };
        let models = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap();
        assert_eq!(models[0].efforts, ["persistent", "low", "high", "max"]);

        // Copilot on its own host does not gain persistent from the model name alone.
        let transport = FakeTransport::new(
            200,
            r#"{"data":[{"id":"gpt-6.3-astra","limits":{"max_context_window_tokens":1050000}}]}"#,
        );
        let target = DiscoveryTarget {
            style: ApiStyle::Chat,
            base_url: "https://api.githubcopilot.com".to_owned(),
            api_key: Some("k".into()),
            extra_headers: Vec::new(),
        };
        let models = fetch_models_with(&target, &transport, &CancelToken::new()).unwrap();
        assert!(models[0].efforts.is_empty());
    }

    #[test]
    fn merge_models_appends_persistent_to_an_old_saved_entry_without_touching_its_choices() {
        let mut saved = vec![ModelEntry {
            id: "gpt-6.3-astra".into(),
            label: "My name".into(),
            context_window: Some(1_050_000),
            max_output: Some(128_000),
            efforts: vec!["low".into(), "ultra".into()],
            input_modalities: vec!["text".into(), "image".into()],
            reasoning: true,
            delegate_allowed: false,
        }];
        let added = merge_models(
            &mut saved,
            &[ModelEntry {
                id: "gpt-6.3-astra".into(),
                label: "Fetched name".into(),
                context_window: Some(1_050_000),
                max_output: Some(128_000),
                efforts: vec!["low".into(), "high".into(), "max".into(), "persistent".into()],
                input_modalities: vec!["text".into(), "image".into(), "audio".into()],
                reasoning: true,
                delegate_allowed: true,
            }],
        );
        assert_eq!(added, Merge { added: 0, updated: 1 });
        // The person's own levels survive; persistent is only appended at the end.
        assert_eq!(saved[0].efforts, ["low", "ultra", "persistent"]);
        assert!(!saved[0].delegate_allowed);
        // A second merge does not duplicate it.
        let repeated = merge_models(
            &mut saved,
            &[ModelEntry {
                id: "gpt-6.3-astra".into(),
                label: "Fetched name".into(),
                context_window: Some(1_050_000),
                max_output: Some(128_000),
                efforts: vec!["low".into(), "persistent".into()],
                input_modalities: vec!["text".into()],
                reasoning: true,
                delegate_allowed: true,
            }],
        );
        assert_eq!(repeated, Merge::default());
        assert_eq!(saved[0].efforts, ["low", "ultra", "persistent"]);
    }
}
