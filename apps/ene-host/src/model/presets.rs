//! The connection choices advertised by this host's SettingsService.
use ene_rpc::{ProviderKind, ProviderList, ProviderPreset, model_selection::Role};

pub(super) const SAKURA_EMBEDDINGS: [(&str, u32); 2] = [
    ("multilingual-e5-large", 1024),
    ("qwen3-embedding-4b", 2560),
];

fn preset(
    label: &str,
    kind: ProviderKind,
    adapter: &str,
    endpoint: &str,
    signup_url: &str,
) -> ProviderPreset {
    ProviderPreset {
        label: label.into(),
        kind: kind.into(),
        adapter: adapter.into(),
        endpoint: endpoint.into(),
        signup_url: signup_url.into(),
        ..Default::default()
    }
}

fn openai(label: &str) -> ProviderPreset {
    preset(
        label,
        ProviderKind::OpenaiCompatible,
        "",
        "https://api.openai.com/v1",
        "https://platform.openai.com/api-keys",
    )
}

fn gemini(label: &str) -> ProviderPreset {
    preset(
        label,
        ProviderKind::Native,
        "gcp.gemini",
        "https://generativelanguage.googleapis.com",
        "https://aistudio.google.com/apikey",
    )
}

fn sakura(label: &str) -> ProviderPreset {
    preset(
        label,
        ProviderKind::OpenaiCompatible,
        "sakura",
        "https://api.ai.sakura.ad.jp/v1",
        "https://www.sakura.ad.jp/aipf/",
    )
}

fn chat() -> Vec<ProviderPreset> {
    vec![
        preset(
            "OpenRouter",
            ProviderKind::Native,
            "openrouter",
            "https://openrouter.ai/api/v1",
            "https://openrouter.ai/keys",
        ),
        openai("OpenAI"),
        preset(
            "Anthropic",
            ProviderKind::Native,
            "anthropic",
            "https://api.anthropic.com",
            "https://console.anthropic.com/settings/keys",
        ),
        gemini("Google Gemini"),
        preset(
            "Google Agent Platform",
            ProviderKind::Native,
            ene_domain::agent_platform::ADAPTER,
            super::agent_platform::ENDPOINT,
            "https://console.cloud.google.com/apis/credentials",
        ),
        sakura("さくらのAI Engine"),
        preset(
            "Ollama（ローカル）",
            ProviderKind::OpenaiCompatible,
            "",
            "http://127.0.0.1:11434/v1",
            "",
        ),
        preset("OpenAI 互換", ProviderKind::OpenaiCompatible, "", "", ""),
    ]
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
    .map(|(label, adapter, endpoint, signup)| {
        preset(label, ProviderKind::Search, adapter, endpoint, signup)
    })
    .collect()
}

pub(crate) fn list() -> ProviderList {
    let groups: [(&[Role], Vec<ProviderPreset>); 5] = [
        (
            &[
                Role::Dialogue,
                Role::Work,
                Role::Reflection,
                Role::Perception,
                Role::Policy,
            ],
            chat(),
        ),
        (
            &[Role::Synthesis],
            vec![
                preset(
                    "VOICEVOX（ローカル）",
                    ProviderKind::Voicevox,
                    "",
                    "http://127.0.0.1:50021",
                    "https://voicevox.hiroshiba.jp/",
                ),
                ProviderPreset {
                    options_json: r#"{"protocol":"sakura"}"#.into(),
                    ..sakura("さくらのAI Engine TTS")
                },
                openai("OpenAI TTS"),
                gemini("Google Gemini TTS"),
            ],
        ),
        (
            &[Role::Transcription],
            vec![
                sakura("さくらのAI Engine STT"),
                openai("OpenAI Whisper"),
                gemini("Google Gemini STT"),
                ProviderPreset {
                    options_json: r#"{"protocol":"raw","path":"/asr"}"#.into(),
                    ..preset(
                        "ローカル Raw STT",
                        ProviderKind::OpenaiCompatible,
                        "raw",
                        "http://127.0.0.1:8080",
                        "",
                    )
                },
            ],
        ),
        (
            &[Role::Embedding],
            vec![
                ProviderPreset {
                    embedding_dimensions: 1024,
                    model_embedding_dimensions: SAKURA_EMBEDDINGS
                        .into_iter()
                        .map(|(model, width)| (model.into(), width))
                        .collect(),
                    ..sakura("さくらのAI Engine Embedding")
                },
                ProviderPreset {
                    embedding_dimensions: 1536,
                    ..openai("OpenAI Embedding")
                },
            ],
        ),
        (&[], search()),
    ];
    let presets = groups
        .into_iter()
        .flat_map(|(roles, group)| {
            group.into_iter().map(move |mut preset| {
                preset.roles = roles.iter().copied().map(Into::into).collect();
                preset
            })
        })
        .collect();
    ProviderList {
        presets,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_advertises_role_presets_and_model_dimensions() {
        let list = list();
        let for_role = |role: Role| {
            list.presets
                .iter()
                .filter(move |row| row.roles.contains(&role.into()))
        };
        for role in [
            Role::Dialogue,
            Role::Work,
            Role::Reflection,
            Role::Perception,
            Role::Policy,
        ] {
            assert_eq!(for_role(role).count(), 8);
            assert_eq!(
                for_role(role).next().map(|p| p.adapter.as_str()),
                Some("openrouter")
            );
        }
        assert_eq!(for_role(Role::Synthesis).count(), 4);
        assert_eq!(
            for_role(Role::Synthesis).next().map(|p| p.kind),
            Some(ProviderKind::Voicevox.into())
        );
        assert_eq!(for_role(Role::Transcription).count(), 4);
        assert!(for_role(Role::Transcription).any(|p| p.options_json.contains("raw")));
        let widths = for_role(Role::Embedding)
            .map(|p| (p.adapter.as_str(), p.embedding_dimensions))
            .collect::<Vec<_>>();
        assert_eq!(widths, [("sakura", 1024), ("", 1536)]);
        assert!(
            for_role(Role::Embedding)
                .any(|p| p.model_embedding_dimensions.get("qwen3-embedding-4b") == Some(&2560))
        );
        let search = list
            .presets
            .iter()
            .filter(|p| p.kind == ProviderKind::Search && p.roles.is_empty());
        assert_eq!(
            search.map(|p| p.label.as_str()).collect::<Vec<_>>(),
            ["Mwmbl", "SearXNG", "Brave Search", "Tavily", "Exa"]
        );
    }
}
