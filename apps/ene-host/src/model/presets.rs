//! The providers the host ships with, and those enabled plugins add.
//!
//! A built-in provider is one row per service, serving every kind of model that
//! service answers, and named by the connection `adapter` the table in
//! [`super::adapters`] gives it. A plugin's command provider uses the adapter
//! `plugin`.
use crate::{
    model::adapters::{AdapterKind, adapter_of},
    plugins::{Installed, manifest::Modality},
};
use ene_rpc::{ModelKind, ProviderKind, ProviderList, ProviderPreset};

/// The kinds of model a preset serves: the service's own set, and all of them
/// for a service that answers every role.
const LANGUAGE: &[ModelKind] = &[ModelKind::Language];
const SYNTHESIS: &[ModelKind] = &[ModelKind::Synthesis];
const TRANSCRIPTION: &[ModelKind] = &[ModelKind::Transcription];
const EVERY_KIND: &[ModelKind] = &[
    ModelKind::Language,
    ModelKind::Embedding,
    ModelKind::Synthesis,
    ModelKind::Transcription,
];

pub(super) const OPENAI: &str = "https://api.openai.com/v1";
const SAKURA: &str = "https://api.ai.sakura.ad.jp/v1";
const GEMINI: &str = "https://generativelanguage.googleapis.com";
const LOCAL: &str = "http://localhost:8000/v1";

/// (label, adapter, endpoint, signup page, model kinds)
type Row = (
    &'static str,
    AdapterKind,
    &'static str,
    &'static str,
    &'static [ModelKind],
);

/// One row per service, in the order the owner sees them: the first preset of
/// each role is the one a new assignment starts from, so a conversation starts
/// on OpenRouter and a voice on the host's own runtime.
const BUILT_IN: &[Row] = &[
    (
        "OpenRouter",
        AdapterKind::OpenRouter,
        "https://openrouter.ai/api/v1",
        "https://openrouter.ai/keys",
        LANGUAGE,
    ),
    (
        "ローカル（ene 管理）",
        AdapterKind::Local,
        crate::local::ENDPOINT,
        "",
        EVERY_KIND,
    ),
    (
        "Anthropic",
        AdapterKind::Anthropic,
        "https://api.anthropic.com",
        "https://console.anthropic.com/",
        LANGUAGE,
    ),
    (
        "OpenAI",
        AdapterKind::OpenAi,
        OPENAI,
        "https://platform.openai.com/api-keys",
        EVERY_KIND,
    ),
    (
        "Google Gemini",
        AdapterKind::Gemini,
        GEMINI,
        "https://aistudio.google.com/apikey",
        &[
            ModelKind::Language,
            ModelKind::Synthesis,
            ModelKind::Transcription,
        ],
    ),
    (
        "さくらのAI Engine",
        AdapterKind::Sakura,
        SAKURA,
        "https://www.sakura.ad.jp/aipf/",
        EVERY_KIND,
    ),
    (
        "Ollama（ローカル）",
        AdapterKind::Compatible,
        "http://127.0.0.1:11434/v1",
        "",
        LANGUAGE,
    ),
    (
        "OpenAI 互換",
        AdapterKind::Compatible,
        LOCAL,
        "",
        EVERY_KIND,
    ),
    (
        "VOICEVOX 互換（URL を指定）",
        AdapterKind::Voicevox,
        "http://127.0.0.1:50021",
        "https://voicevox.hiroshiba.jp/",
        SYNTHESIS,
    ),
    (
        "Irodori-TTS（ローカル）",
        AdapterKind::Compatible,
        "http://127.0.0.1:8088/v1",
        "https://github.com/Aratako/Irodori-TTS",
        SYNTHESIS,
    ),
    (
        "ローカル Raw STT",
        AdapterKind::Raw,
        "http://127.0.0.1:8080",
        "",
        TRANSCRIPTION,
    ),
];

fn preset(
    label: &str,
    kind: AdapterKind,
    endpoint: &str,
    signup: &str,
    kinds: &[ModelKind],
) -> ProviderPreset {
    ProviderPreset {
        kind: ProviderKind::Model.into(),
        label: label.into(),
        adapter: kind.as_str().into(),
        endpoint: endpoint.into(),
        signup_url: signup.into(),
        roles: kinds
            .iter()
            .flat_map(|kind| kind.roles())
            .map(Into::into)
            .collect(),
        options_json: kind.options_json().into(),
        ..Default::default()
    }
}

/// The kind of model a plugin's declared modality serves.
fn kind_of(modality: Modality) -> ModelKind {
    match modality {
        Modality::Llm => ModelKind::Language,
        Modality::Embedding => ModelKind::Embedding,
        Modality::Tts => ModelKind::Synthesis,
        Modality::Stt => ModelKind::Transcription,
    }
}

/// The built-in presets, then those of the enabled plugins.
pub(crate) fn list(plugins: &[Installed]) -> ProviderList {
    let mut presets: Vec<_> = BUILT_IN
        .iter()
        .map(|(label, kind, endpoint, signup, kinds)| preset(label, *kind, endpoint, signup, kinds))
        .collect();
    for plugin in plugins {
        for provider in &plugin.manifest.providers {
            let kind = provider
                .api
                .as_deref()
                .and_then(adapter_of)
                .unwrap_or(AdapterKind::Plugin);
            let kinds: Vec<ModelKind> = provider.kinds.iter().map(|kind| kind_of(*kind)).collect();
            let mut row = preset(
                &provider.name,
                kind,
                &provider.endpoint,
                &provider.signup_url,
                &kinds,
            );
            row.suggested_models.clone_from(&provider.models);
            if kind == AdapterKind::Plugin {
                row.plugin_id.clone_from(&plugin.record.id);
                row.provider.clone_from(&provider.id);
            }
            presets.push(row);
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
    ProviderList {
        presets,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use ene_rpc::model_selection::Role;

    use super::*;

    #[test]
    fn every_role_has_built_in_presets() {
        let list = list(&[]);
        let for_role = |role: Role| {
            list.presets
                .iter()
                .filter(move |row| row.roles.contains(&role.into()))
        };
        for role in ModelKind::Language.roles() {
            assert_eq!(for_role(role).count(), 8, "{role:?}");
            assert_eq!(
                for_role(role).next().map(|p| p.adapter.as_str()),
                Some("openrouter")
            );
        }
        // Any provider that serves a conversation model serves the quick reply
        // too.
        let openai = list
            .presets
            .iter()
            .find(|p| p.label == "OpenAI")
            .expect("openai");
        assert!(openai.roles.contains(&Role::QuickReply.into()));
        // A service is one row, however many kinds it serves.
        assert_eq!(
            list.presets.iter().filter(|p| p.label == "OpenAI").count(),
            1
        );
        assert!(openai.roles.contains(&Role::Embedding.into()));
        assert!(openai.roles.contains(&Role::Synthesis.into()));
        assert!(openai.roles.contains(&Role::Transcription.into()));
        // The host's own engine comes first; another VOICEVOX by its URL.
        assert_eq!(
            for_role(Role::Synthesis).next().map(|p| p.adapter.as_str()),
            Some(crate::local::ADAPTER)
        );
        assert!(for_role(Role::Synthesis).any(|p| p.adapter == "voicevox"));
        // A local engine that speaks OpenAI's speech protocol sits beside it.
        let irodori = for_role(Role::Synthesis)
            .find(|p| p.label == "Irodori-TTS（ローカル）")
            .expect("irodori");
        assert_eq!(irodori.adapter, "openai-compatible");
        assert_eq!(irodori.endpoint, "http://127.0.0.1:8088/v1");
        assert_eq!(irodori.signup_url, "https://github.com/Aratako/Irodori-TTS");
        // A raw transcription endpoint answers on the path its preset names.
        let raw = for_role(Role::Transcription)
            .find(|p| p.adapter == "raw")
            .expect("raw");
        assert_eq!(raw.options_json, r#"{"path":"/asr"}"#);
    }
}
