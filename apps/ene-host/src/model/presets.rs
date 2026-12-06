//! The providers the host ships with, and those enabled plugins add.
//!
//! A built-in provider is named by its connection `adapter`: `openai`
//! (OpenAI's own API), `openai-compatible` (any other server that speaks its
//! protocol, on the API its options name), `openrouter`, `anthropic`, `gemini`, `sakura`
//! (OpenAI-compatible with its own quirks; its speech is VOICEVOX-compatible),
//! `voicevox` and `raw` (a local endpoint that turns a WAV body into text).
//! A plugin's command provider uses the adapter `plugin`.
use crate::plugins::{Installed, manifest::Modality};
use ene_rpc::{ProviderKind, ProviderList, ProviderPreset, model_selection::Role};

const CHAT: &[Role] = &[
    Role::Dialogue,
    Role::Work,
    Role::Reflection,
    Role::Perception,
    Role::Policy,
];

const VOICEVOX_VOICES: &[&str] = &[
    "3:ずんだもん（ノーマル）",
    "2:四国めたん（ノーマル）",
    "8:春日部つむぎ（ノーマル）",
    "10:雨晴はう（ノーマル）",
    "9:波音リツ（ノーマル）",
    "14:冥鳴ひまり（ノーマル）",
    "16:九州そら（ノーマル）",
    "67:WhiteCUL（ノーマル）",
    "27:後鬼（人間ver.）",
    "29:No.7（ノーマル）",
    "43:櫻歌ミコ（ノーマル）",
    "46:小夜/SAYO（ノーマル）",
    "47:ナースロボ＿タイプＴ（ノーマル）",
    "54:春歌ナナ（ノーマル）",
    "55:猫使アル（ノーマル）",
    "61:中国うさぎ（ノーマル）",
];

/// Every role the host's local runtime can fill.
const LOCAL_ROLES: &[Role] = &[
    Role::Dialogue,
    Role::Work,
    Role::Reflection,
    Role::Perception,
    Role::Policy,
    Role::Embedding,
    Role::Transcription,
];

const OPENAI: &str = "https://api.openai.com/v1";
const SAKURA: &str = "https://api.ai.sakura.ad.jp/v1";
const GEMINI: &str = "https://generativelanguage.googleapis.com";
const LOCAL: &str = "http://localhost:8000/v1";

/// (label, adapter, endpoint, signup page, roles)
type Row = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static [Role],
);

const BUILT_IN: &[Row] = &[
    (
        "OpenRouter",
        "openrouter",
        "https://openrouter.ai/api/v1",
        "https://openrouter.ai/keys",
        CHAT,
    ),
    (
        "OpenAI",
        "openai",
        OPENAI,
        "https://platform.openai.com/api-keys",
        CHAT,
    ),
    (
        "Anthropic",
        "anthropic",
        "https://api.anthropic.com",
        "https://console.anthropic.com/",
        CHAT,
    ),
    (
        "Google Gemini",
        "gemini",
        GEMINI,
        "https://aistudio.google.com/apikey",
        CHAT,
    ),
    (
        "さくらのAI Engine",
        "sakura",
        SAKURA,
        "https://www.sakura.ad.jp/aipf/",
        CHAT,
    ),
    (
        "Ollama（ローカル）",
        "openai-compatible",
        "http://127.0.0.1:11434/v1",
        "",
        CHAT,
    ),
    ("OpenAI 互換", "openai-compatible", LOCAL, "", CHAT),
    (
        "ローカル（ene 管理）",
        crate::local::ADAPTER,
        crate::local::ENDPOINT,
        "",
        LOCAL_ROLES,
    ),
    (
        "さくらのAI Engine Embedding",
        "sakura",
        SAKURA,
        "https://www.sakura.ad.jp/aipf/",
        &[Role::Embedding],
    ),
    (
        "OpenAI Embedding",
        "openai",
        OPENAI,
        "https://platform.openai.com/api-keys",
        &[Role::Embedding],
    ),
    (
        "OpenAI 互換 Embedding",
        "openai-compatible",
        LOCAL,
        "",
        &[Role::Embedding],
    ),
    (
        "VOICEVOX（ローカル）",
        "voicevox",
        "http://127.0.0.1:50021",
        "https://voicevox.hiroshiba.jp/",
        &[Role::Synthesis],
    ),
    (
        "Irodori-TTS（ローカル）",
        "openai-compatible",
        "http://127.0.0.1:8088/v1",
        "https://github.com/Aratako/Irodori-TTS",
        &[Role::Synthesis],
    ),
    (
        "さくらのAI Engine TTS",
        "sakura",
        SAKURA,
        "https://www.sakura.ad.jp/aipf/",
        &[Role::Synthesis],
    ),
    (
        "OpenAI TTS",
        "openai",
        OPENAI,
        "https://platform.openai.com/api-keys",
        &[Role::Synthesis],
    ),
    (
        "Google Gemini TTS",
        "gemini",
        GEMINI,
        "https://aistudio.google.com/apikey",
        &[Role::Synthesis],
    ),
    (
        "OpenAI 互換 TTS",
        "openai-compatible",
        LOCAL,
        "",
        &[Role::Synthesis],
    ),
    (
        "さくらのAI Engine STT",
        "sakura",
        SAKURA,
        "https://www.sakura.ad.jp/aipf/",
        &[Role::Transcription],
    ),
    (
        "OpenAI Whisper",
        "openai",
        OPENAI,
        "https://platform.openai.com/api-keys",
        &[Role::Transcription],
    ),
    (
        "Google Gemini STT",
        "gemini",
        GEMINI,
        "https://aistudio.google.com/apikey",
        &[Role::Transcription],
    ),
    (
        "ローカル Raw STT",
        "raw",
        "http://127.0.0.1:8080",
        "",
        &[Role::Transcription],
    ),
    (
        "OpenAI 互換 STT",
        "openai-compatible",
        LOCAL,
        "",
        &[Role::Transcription],
    ),
];

/// The adapter a plugin's declared `api` selects. A plugin's own server only
/// speaks OpenAI's protocol, so `openai` there is `openai-compatible`.
pub(crate) fn adapter_of(api: &str) -> Option<&'static str> {
    match api {
        "openai" => Some("openai-compatible"),
        _ => ["anthropic", "gemini", "voicevox"]
            .into_iter()
            .find(|known| *known == api),
    }
}

/// Whether `adapter` names a built-in provider.
pub(crate) fn is_adapter(adapter: &str) -> bool {
    [
        "openai",
        "openai-compatible",
        "openrouter",
        "anthropic",
        "gemini",
        "sakura",
        "voicevox",
        "raw",
        crate::local::ADAPTER,
    ]
    .contains(&adapter)
}

/// The vector width a known embedding model answers with; zero when unknown.
pub(crate) fn embedding_width(adapter: &str, endpoint: &str, model: &str) -> u32 {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    match (adapter, name.as_str()) {
        (crate::local::ADAPTER, _) => {
            crate::local::catalog::spec(&name).map_or(0, |spec| spec.dimensions)
        }
        ("sakura", "qwen3-embedding-4b") => 2560,
        ("sakura", _) => 1024,
        ("openai", _) if endpoint.trim_end_matches('/') == OPENAI => 1536,
        _ => 0,
    }
}

fn preset(
    label: &str,
    adapter: &str,
    endpoint: &str,
    signup: &str,
    roles: &[Role],
) -> ProviderPreset {
    let embedding = roles.contains(&Role::Embedding);
    ProviderPreset {
        kind: ProviderKind::Model.into(),
        label: label.into(),
        adapter: adapter.into(),
        endpoint: endpoint.into(),
        signup_url: signup.into(),
        roles: roles.iter().copied().map(Into::into).collect(),
        embedding_dimensions: if embedding {
            embedding_width(adapter, endpoint, "")
        } else {
            0
        },
        model_embedding_dimensions: if adapter == crate::local::ADAPTER {
            crate::local::catalog::MODELS
                .iter()
                .filter(|spec| spec.dimensions > 0)
                .map(|spec| (spec.id.to_owned(), spec.dimensions))
                .collect()
        } else if embedding && adapter == "sakura" {
            [
                ("multilingual-e5-large", 1024),
                ("qwen3-embedding-4b", 2560),
            ]
            .into_iter()
            .map(|(name, width)| (name.to_owned(), width))
            .collect()
        } else {
            Default::default()
        },
        suggested_models: if adapter == "voicevox" {
            VOICEVOX_VOICES
                .iter()
                .map(|voice| (*voice).to_owned())
                .collect()
        } else {
            Vec::new()
        },
        options_json: if adapter == "raw" {
            r#"{"path":"/asr"}"#.into()
        } else {
            String::new()
        },
        ..Default::default()
    }
}

fn roles(kind: Modality) -> &'static [Role] {
    match kind {
        Modality::Llm => CHAT,
        Modality::Embedding => &[Role::Embedding],
        Modality::Tts => &[Role::Synthesis],
        Modality::Stt => &[Role::Transcription],
    }
}

/// The built-in presets, then those of the enabled plugins, then search.
pub(crate) fn list(plugins: &[Installed]) -> ProviderList {
    let mut presets: Vec<_> = BUILT_IN
        .iter()
        .map(|(label, adapter, endpoint, signup, roles)| {
            preset(label, adapter, endpoint, signup, roles)
        })
        .collect();
    for plugin in plugins {
        for provider in &plugin.manifest.providers {
            let adapter = provider
                .api
                .as_deref()
                .and_then(adapter_of)
                .unwrap_or("plugin");
            for kind in &provider.kinds {
                let mut row = preset(
                    &provider.name,
                    adapter,
                    &provider.endpoint,
                    &provider.signup_url,
                    roles(*kind),
                );
                row.suggested_models.clone_from(&provider.models);
                if adapter == "plugin" {
                    row.plugin_id.clone_from(&plugin.record.id);
                    row.provider.clone_from(&provider.id);
                }
                presets.push(row);
            }
        }
        for agent in &plugin.manifest.agents {
            let Ok((command, args)) = agent.command.resolve(&plugin.dir) else {
                continue;
            };
            presets.push(ProviderPreset {
                kind: ProviderKind::Agent.into(),
                label: agent.name.clone(),
                plugin_id: plugin.record.id.clone(),
                provider: agent.id.clone(),
                command,
                args,
                cwd: plugin.dir.to_string_lossy().into_owned(),
                ..Default::default()
            });
        }
    }
    presets.extend(search());
    ProviderList {
        presets,
        ..Default::default()
    }
}

fn search() -> Vec<ProviderPreset> {
    [
        ("Mwmbl", "mwmbl", "https://api.mwmbl.org/api/v2/search/", ""),
        ("SearXNG", "searxng", "", ""),
        (
            "Brave Search",
            "brave",
            "https://api.search.brave.com/res/v1/web/search",
            "https://api.search.brave.com/",
        ),
        (
            "Tavily",
            "tavily",
            "https://api.tavily.com/search",
            "https://app.tavily.com/",
        ),
        (
            "Exa",
            "exa",
            "https://api.exa.ai/search",
            "https://dashboard.exa.ai/",
        ),
    ]
    .into_iter()
    .map(|(label, adapter, endpoint, signup_url)| ProviderPreset {
        label: label.into(),
        kind: ProviderKind::Search.into(),
        adapter: adapter.into(),
        endpoint: endpoint.into(),
        signup_url: signup_url.into(),
        ..Default::default()
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_has_built_in_presets() {
        let list = list(&[]);
        let for_role = |role: Role| {
            list.presets
                .iter()
                .filter(move |row| row.roles.contains(&role.into()))
        };
        for role in CHAT {
            assert_eq!(for_role(*role).count(), 8);
            assert_eq!(
                for_role(*role).next().map(|p| p.adapter.as_str()),
                Some("openrouter")
            );
        }
        assert_eq!(
            for_role(Role::Synthesis).next().map(|p| p.adapter.as_str()),
            Some("voicevox")
        );
        // A local engine that speaks OpenAI's speech protocol sits beside it.
        let irodori = for_role(Role::Synthesis)
            .find(|p| p.label == "Irodori-TTS（ローカル）")
            .expect("irodori");
        assert_eq!(irodori.adapter, "openai-compatible");
        assert_eq!(irodori.endpoint, "http://127.0.0.1:8088/v1");
        assert_eq!(irodori.signup_url, "https://github.com/Aratako/Irodori-TTS");
        assert!(for_role(Role::Transcription).any(|p| p.adapter == "raw"));
        let widths: Vec<_> = for_role(Role::Embedding)
            .map(|p| p.embedding_dimensions)
            .collect();
        assert_eq!(widths, [0, 1024, 1536, 0]);
        assert_eq!(
            embedding_width("sakura", SAKURA, "sakura/qwen3-embedding-4b"),
            2560
        );
        let search: Vec<_> = list
            .presets
            .iter()
            .filter(|p| p.kind == ProviderKind::Search)
            .map(|p| p.label.as_str())
            .collect();
        assert_eq!(
            search,
            ["Mwmbl", "SearXNG", "Brave Search", "Tavily", "Exa"]
        );
    }
}
