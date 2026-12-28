#![forbid(unsafe_code)]

//! The standard provider adapters, one table row per provider type.
//!
//! The table drives everything else: the `providers` a plugin descriptor
//! declares, the settings a connection of each kind asks for, the base URL a
//! connection resolves to, and the header its key travels in. Nothing here
//! ever puts an API key into an error message.

use anyhow::{Result, anyhow, ensure};
use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use ene_domain::types::{LocalizedText, Modality};
use ene_plugin_abi::descriptor::ProviderDecl;
use ene_plugin_abi::model::ProviderConnectionConfig;
use http::{HeaderName, HeaderValue};

/// How a connection's API key travels, when the adapter takes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Auth {
    /// `authorization: Bearer <key>`.
    Bearer,
    /// `x-api-key: <key>`.
    XApiKey,
    /// `x-goog-api-key: <key>`.
    XGoogApiKey,
    /// The adapter takes no key.
    None,
}

/// The protocol family an adapter speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Family {
    /// OpenAI's own API, on either completion route.
    OpenAi,
    /// Any server on OpenAI's protocol.
    Compatible,
    /// OpenRouter's gateway dialect.
    OpenRouter,
    /// Anthropic's Messages API.
    Anthropic,
    /// Gemini's GenerateContent API.
    Gemini,
    /// Sakura AI Engine's OpenAI-shaped gateway, with its own quirks.
    Sakura,
    /// A VOICEVOX-compatible speech engine.
    Voicevox,
    /// A bare transcription endpoint.
    RawStt,
}

/// One row of the adapter table.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdapterSpec {
    /// The id a connection names in `adapter`.
    pub id: &'static str,
    /// The label the settings screen shows.
    pub label: &'static str,
    /// The endpoint a connection takes when it names none.
    pub default_endpoint: Option<&'static str>,
    /// Whether a connection must name an endpoint.
    pub endpoint_required: bool,
    /// Whether a connection must bring an API key.
    pub key_required: bool,
    /// The modalities the adapter serves.
    pub modalities: &'static [Modality],
    /// How the key travels.
    pub auth: Auth,
    /// The protocol family.
    pub family: Family,
    /// The `api_mode` choices, empty when the adapter declares none.
    pub api_modes: &'static [(&'static str, &'static str)],
    /// The `api_mode` a connection takes when it names none.
    pub default_api_mode: Option<&'static str>,
}

/// The completion routes an OpenAI-shaped adapter may name.
const ROUTES: &[(&str, &str)] = &[
    ("chat_completions", "Chat Completions"),
    ("responses", "Responses"),
];

const LANGUAGE: &[Modality] = &[Modality::Language];
const LANGUAGE_EMBEDDING: &[Modality] = &[Modality::Language, Modality::Embedding];
const ALL_FOUR: &[Modality] = &[
    Modality::Language,
    Modality::Embedding,
    Modality::Stt,
    Modality::Tts,
];
const LANGUAGE_EMBEDDING_TTS: &[Modality] =
    &[Modality::Language, Modality::Embedding, Modality::Tts];
const TTS: &[Modality] = &[Modality::Tts];
const STT: &[Modality] = &[Modality::Stt];

/// The standard adapters, in the order the settings screen lists them.
pub(crate) const SPECS: &[AdapterSpec] = &[
    AdapterSpec {
        id: "openai",
        label: "OpenAI",
        default_endpoint: Some("https://api.openai.com/v1"),
        endpoint_required: false,
        key_required: true,
        modalities: ALL_FOUR,
        auth: Auth::Bearer,
        family: Family::OpenAi,
        api_modes: ROUTES,
        default_api_mode: Some("responses"),
    },
    AdapterSpec {
        id: "openai_compatible",
        label: "OpenAI 互換",
        default_endpoint: None,
        endpoint_required: true,
        key_required: false,
        modalities: ALL_FOUR,
        auth: Auth::Bearer,
        family: Family::Compatible,
        api_modes: ROUTES,
        default_api_mode: Some("chat_completions"),
    },
    AdapterSpec {
        id: "openrouter",
        label: "OpenRouter",
        default_endpoint: Some("https://openrouter.ai/api/v1"),
        endpoint_required: false,
        key_required: true,
        modalities: LANGUAGE_EMBEDDING,
        auth: Auth::Bearer,
        family: Family::OpenRouter,
        api_modes: &[],
        default_api_mode: None,
    },
    AdapterSpec {
        id: "anthropic",
        label: "Anthropic",
        default_endpoint: Some("https://api.anthropic.com"),
        endpoint_required: false,
        key_required: true,
        modalities: LANGUAGE,
        auth: Auth::XApiKey,
        family: Family::Anthropic,
        api_modes: &[],
        default_api_mode: None,
    },
    AdapterSpec {
        id: "gemini",
        label: "Gemini",
        default_endpoint: Some("https://generativelanguage.googleapis.com"),
        endpoint_required: false,
        key_required: true,
        modalities: LANGUAGE_EMBEDDING_TTS,
        auth: Auth::XGoogApiKey,
        family: Family::Gemini,
        api_modes: &[],
        default_api_mode: None,
    },
    AdapterSpec {
        id: "sakura",
        label: "さくらの AI Engine",
        default_endpoint: Some("https://api.ai.sakura.ad.jp/v1"),
        endpoint_required: false,
        key_required: true,
        modalities: LANGUAGE_EMBEDDING,
        auth: Auth::Bearer,
        family: Family::Sakura,
        api_modes: &[],
        default_api_mode: None,
    },
    AdapterSpec {
        id: "voicevox",
        label: "VOICEVOX 互換",
        default_endpoint: None,
        endpoint_required: true,
        key_required: false,
        modalities: TTS,
        auth: Auth::None,
        family: Family::Voicevox,
        api_modes: &[],
        default_api_mode: None,
    },
    AdapterSpec {
        id: "raw_stt",
        label: "ローカル Raw STT",
        default_endpoint: None,
        endpoint_required: true,
        key_required: false,
        modalities: STT,
        auth: Auth::Bearer,
        family: Family::RawStt,
        api_modes: &[],
        default_api_mode: None,
    },
];

/// The adapter `id` names, or `None` for a string the plugin knows nothing
/// about.
pub(crate) fn find(id: &str) -> Option<&'static AdapterSpec> {
    SPECS.iter().find(|spec| spec.id == id)
}

/// The `providers` declaration the plugin descriptor carries.
pub(crate) fn all_providers() -> Vec<ProviderDecl> {
    SPECS.iter().map(declare).collect()
}

/// One adapter's row as a [`ProviderDecl`], with the connection-layer
/// settings it declares.
fn declare(spec: &AdapterSpec) -> ProviderDecl {
    ProviderDecl {
        id: spec.id.to_owned(),
        label: LocalizedText::Plain(spec.label.to_owned()),
        modalities: spec.modalities.to_vec(),
        settings: settings_of(spec),
    }
}

/// The settings a connection of this kind declares: where it reaches, the
/// key it brings, and the completion route it speaks when it has a choice.
fn settings_of(spec: &AdapterSpec) -> Vec<SettingField> {
    let mut fields = vec![endpoint_field(spec)];
    if spec.auth != Auth::None {
        fields.push(secret_field("api_key", "API キー", spec.key_required));
    }
    if !spec.api_modes.is_empty() {
        fields.push(mode_field(spec));
    }
    if spec.family == Family::RawStt {
        fields.push(text_field("path", "パス", false, Some("/asr")));
    }
    fields
}

/// The endpoint setting: required when the adapter has no default.
fn endpoint_field(spec: &AdapterSpec) -> SettingField {
    text_field(
        "endpoint",
        "エンドポイント",
        spec.endpoint_required,
        spec.default_endpoint,
    )
}

/// The `api_mode` choice setting of an OpenAI-shaped adapter.
fn mode_field(spec: &AdapterSpec) -> SettingField {
    let choices = spec
        .api_modes
        .iter()
        .map(|(value, label)| SettingChoice {
            value: (*value).to_owned(),
            label: LocalizedText::Plain((*label).to_owned()),
            description: None,
        })
        .collect();
    SettingField {
        key: "api_mode".to_owned(),
        label: LocalizedText::Plain("API".to_owned()),
        description: None,
        kind: SettingType::Choice,
        required: false,
        choices,
        default_value: spec.default_api_mode.map(Into::into),
        fields: Vec::new(),
        item_fields: Vec::new(),
    }
}

/// A plain text setting.
fn text_field(key: &str, label: &str, required: bool, default: Option<&str>) -> SettingField {
    SettingField {
        key: key.to_owned(),
        label: LocalizedText::Plain(label.to_owned()),
        description: None,
        kind: SettingType::Text,
        required,
        choices: Vec::new(),
        default_value: default.map(Into::into),
        fields: Vec::new(),
        item_fields: Vec::new(),
    }
}

/// A secret setting, kept out of logs and diagnostics.
fn secret_field(key: &str, label: &str, required: bool) -> SettingField {
    SettingField {
        kind: SettingType::Secret,
        ..text_field(key, label, required, None)
    }
}

/// A string setting of the connection, from its dedicated fields first and
/// its settings map second.
pub(crate) fn setting<'a>(connection: &'a ProviderConnectionConfig, key: &str) -> Option<&'a str> {
    connection
        .settings
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
}

/// The connection's API key: the dedicated field the host fills at call
/// time, or the settings map. Never written into an error.
pub(crate) fn api_key(connection: &ProviderConnectionConfig) -> Option<&str> {
    connection
        .api_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .or_else(|| setting(connection, "api_key"))
}

/// The base URL a connection reaches: its endpoint, or the adapter's
/// default, validated as an HTTP(S) URL with a host. The API key never
/// appears in the error.
pub(crate) fn resolve_base(
    spec: &AdapterSpec,
    connection: &ProviderConnectionConfig,
) -> Result<String> {
    let endpoint = connection
        .endpoint
        .as_deref()
        .filter(|endpoint| !endpoint.trim().is_empty())
        .or_else(|| setting(connection, "endpoint"))
        .or(spec.default_endpoint);
    let Some(endpoint) = endpoint else {
        return Err(anyhow!("the '{}' adapter requires an endpoint", spec.id));
    };
    let url = url::Url::parse(endpoint.trim())
        .map_err(|_| anyhow!("the endpoint of the '{}' adapter is not a URL", spec.id))?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "the endpoint of the '{}' adapter must use http or https",
        spec.id
    );
    ensure!(
        url.host_str().is_some(),
        "the endpoint of the '{}' adapter must name a host",
        spec.id
    );
    Ok(endpoint.trim().trim_end_matches('/').to_owned())
}

/// The `api_mode` a connection speaks, resolved against the adapter's
/// declared choices.
pub(crate) fn api_mode<'a>(
    spec: &AdapterSpec,
    connection: &'a ProviderConnectionConfig,
) -> &'a str {
    setting(connection, "api_mode")
        .filter(|mode| spec.api_modes.iter().any(|(value, _)| value == mode))
        .or(spec.default_api_mode)
        .unwrap_or("chat_completions")
}

/// The header the connection's key travels in, sensitive so logs redact it.
pub(crate) fn auth_header(
    spec: &AdapterSpec,
    key: Option<&str>,
) -> Result<Option<(HeaderName, HeaderValue)>> {
    let (name, value) = match (spec.auth, key) {
        (Auth::None, _) | (_, None) => return Ok(None),
        (Auth::Bearer, Some(key)) => ("authorization", format!("Bearer {key}")),
        (Auth::XApiKey, Some(key)) => ("x-api-key", key.to_owned()),
        (Auth::XGoogApiKey, Some(key)) => ("x-goog-api-key", key.to_owned()),
    };
    let mut value = HeaderValue::from_str(&value).map_err(|_| {
        anyhow!(
            "the API key of the '{}' adapter is not valid header text",
            spec.id
        )
    })?;
    value.set_sensitive(true);
    Ok(Some((HeaderName::from_static(name), value)))
}

/// Whether the adapter serves the modality a call asks for.
pub(crate) fn serves(spec: &AdapterSpec, modality: Modality) -> bool {
    spec.modalities.contains(&modality)
}

/// The vector space an embedding call lands in: derived from the adapter,
/// the normalized endpoint and the model, never from the connection name or
/// the API key, so a key rotation keeps the space stable.
pub(crate) fn space_id(spec: &AdapterSpec, base: &str, model: &str) -> String {
    // FNV-1a over the space's identity, formatted so the adapter stays
    // readable next to the hash.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in format!("{}\n{base}\n{model}\nv1", spec.id).bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}-{:016x}", spec.id, hash)
}
