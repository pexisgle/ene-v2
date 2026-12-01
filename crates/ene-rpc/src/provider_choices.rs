//! Curated connection presets, grouped by the role they serve.
//!
//! Each preset fills the endpoint, adapter and, where the wire needs it, the
//! `options_json` block the host reads. The groups map onto the role table:
//! chat/work, speech synthesis, transcription and embeddings.

use crate::ProviderKind;

#[derive(Clone, Copy, Debug)]
pub struct Preset {
    pub label: &'static str,
    pub kind: ProviderKind,
    pub adapter: &'static str,
    pub endpoint: &'static str,
    pub signup_url: &'static str,
    /// The `options_json` the connection needs, when the wire differs from the
    /// OpenAI default (Sakura's VOICEVOX protocol, a raw transcription path).
    pub options: &'static str,
    /// Default vector width for embedding presets, `0` for every other group.
    pub dimensions: u32,
}

impl Preset {
    const fn new(
        label: &'static str,
        kind: ProviderKind,
        adapter: &'static str,
        endpoint: &'static str,
        signup_url: &'static str,
    ) -> Self {
        Self {
            label,
            kind,
            adapter,
            endpoint,
            signup_url,
            options: "",
            dimensions: 0,
        }
    }
}

const OPENAI: Preset = Preset::new(
    "OpenAI",
    ProviderKind::OpenaiCompatible,
    "",
    "https://api.openai.com/v1",
    "https://platform.openai.com/api-keys",
);

const GEMINI: Preset = Preset::new(
    "Google Gemini",
    ProviderKind::Native,
    "gcp.gemini",
    "https://generativelanguage.googleapis.com",
    "https://aistudio.google.com/apikey",
);

const SAKURA: Preset = Preset::new(
    "さくらのAI Engine",
    ProviderKind::OpenaiCompatible,
    "sakura",
    "https://api.ai.sakura.ad.jp/v1",
    "https://www.sakura.ad.jp/aipf/",
);

pub const CHAT: &[Preset] = &[
    Preset::new(
        "OpenRouter",
        ProviderKind::Native,
        "openrouter",
        "https://openrouter.ai/api/v1",
        "https://openrouter.ai/keys",
    ),
    OPENAI,
    Preset::new(
        "Anthropic",
        ProviderKind::Native,
        "anthropic",
        "https://api.anthropic.com",
        "https://console.anthropic.com/settings/keys",
    ),
    GEMINI,
    Preset::new(
        "Google Agent Platform",
        ProviderKind::Native,
        ene_domain::agent_platform::ADAPTER,
        ene_domain::agent_platform::ENDPOINT,
        "https://console.cloud.google.com/apis/credentials",
    ),
    SAKURA,
    Preset::new(
        "Ollama（ローカル）",
        ProviderKind::OpenaiCompatible,
        "",
        "http://127.0.0.1:11434/v1",
        "",
    ),
    Preset::new("OpenAI 互換", ProviderKind::OpenaiCompatible, "", "", ""),
];

/// The local speech synthesis engine.
pub const VOICEVOX: Preset = Preset::new(
    "VOICEVOX（ローカル）",
    ProviderKind::Voicevox,
    "",
    "http://127.0.0.1:50021",
    "https://voicevox.hiroshiba.jp/",
);

/// Speech synthesis engines, local and remote.
pub const TTS: &[Preset] = &[
    VOICEVOX,
    Preset {
        label: "さくらのAI Engine TTS",
        options: r#"{"protocol":"sakura"}"#,
        ..SAKURA
    },
    Preset {
        label: "OpenAI TTS",
        ..OPENAI
    },
    Preset {
        label: "Google Gemini TTS",
        ..GEMINI
    },
];

/// Transcription engines, including a raw endpoint that answers plain text.
pub const STT: &[Preset] = &[
    Preset {
        label: "さくらのAI Engine STT",
        ..SAKURA
    },
    Preset {
        label: "OpenAI Whisper",
        ..OPENAI
    },
    Preset {
        label: "Google Gemini STT",
        ..GEMINI
    },
    Preset {
        options: r#"{"protocol":"raw","path":"/asr"}"#,
        ..Preset::new(
            "ローカル Raw STT",
            ProviderKind::OpenaiCompatible,
            "raw",
            "http://127.0.0.1:8080",
            "",
        )
    },
];

/// Embedding engines; the preset carries the vector width the engine defaults to.
pub const EMBEDDING: &[Preset] = &[
    Preset {
        label: "さくらのAI Engine Embedding",
        dimensions: 1024,
        ..SAKURA
    },
    Preset {
        label: "OpenAI Embedding",
        dimensions: 1536,
        ..OPENAI
    },
];

pub const SEARCH: &[Preset] = &[
    Preset::new(
        "Mwmbl",
        ProviderKind::Search,
        "mwmbl",
        "https://api.mwmbl.org/api/v2/search/",
        "",
    ),
    Preset::new("SearXNG", ProviderKind::Search, "searxng", "", ""),
    Preset::new(
        "Brave Search",
        ProviderKind::Search,
        "brave",
        "https://api.search.brave.com/res/v1/web/search",
        "https://api.search.brave.com/",
    ),
    Preset::new(
        "Tavily",
        ProviderKind::Search,
        "tavily",
        "https://api.tavily.com/search",
        "https://app.tavily.com/",
    ),
    Preset::new(
        "Exa",
        ProviderKind::Search,
        "exa",
        "https://api.exa.ai/search",
        "https://dashboard.exa.ai/",
    ),
];

/// The search preset a connection's adapter names, if any.
pub fn search_preset(adapter: &str) -> Option<Preset> {
    SEARCH
        .iter()
        .copied()
        .find(|preset| preset.adapter == adapter)
}

/// The embedding default for an adapter, or zero if none is known.
pub fn embedding_dimensions(adapter: &str) -> u32 {
    EMBEDDING
        .iter()
        .find(|preset| preset.adapter == adapter)
        .map_or(0, |preset| preset.dimensions)
}

/// The fixed width of a named embedding model, if its provider publishes one.
pub fn embedding_model_dimensions(adapter: &str, model: &str) -> u32 {
    if adapter != "sakura" {
        return 0;
    }
    match model
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "multilingual-e5-large" => 1024,
        "qwen3-embedding-4b" => 2560,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedding_presets_carry_the_width_their_engine_defaults_to() {
        assert_eq!(embedding_dimensions("sakura"), 1024);
        assert_eq!(embedding_dimensions(""), 1536);
        assert_eq!(embedding_dimensions("brave"), 0);
    }

    #[test]
    fn the_search_group_names_every_engine_the_quick_card_offers() {
        let labels: Vec<&str> = SEARCH.iter().map(|preset| preset.label).collect();
        assert_eq!(
            labels,
            ["Mwmbl", "SearXNG", "Brave Search", "Tavily", "Exa"]
        );
        assert_eq!(
            search_preset("brave").map(|preset| preset.label),
            Some("Brave Search")
        );
        assert!(search_preset("").is_none());
    }

    #[test]
    fn speech_presets_are_grouped_by_the_role_they_serve() {
        assert_eq!(TTS.len(), 4);
        assert_eq!(STT.len(), 4);
        assert_eq!(TTS[0].kind, ProviderKind::Voicevox);
        assert!(STT.iter().any(|preset| preset.options.contains("raw")));
    }
}
