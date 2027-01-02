//! The providers the host ships with, and those enabled plugins add: one row per
//! service, named by the adapter row in [`super::adapters`], offered as the
//! template a new connection is made from.

use crate::{
    model::adapters::{self, Adapter},
    plugins::Installed,
};
use ene_rpc::{
    Command, Connection, ModelKind, ModelProvider, PluginProvider, ProviderPreset, SettingField,
    connection::Target, model_provider::At, model_selection::Role,
};

/// The kinds of model a preset serves: the service's own set, and all of them for
/// a service that answers every role.
const LANGUAGE: &[ModelKind] = &[ModelKind::Language];
const SYNTHESIS: &[ModelKind] = &[ModelKind::Synthesis];
const TRANSCRIPTION: &[ModelKind] = &[ModelKind::Transcription];
const EVERY_KIND: &[ModelKind] = &[
    ModelKind::Language,
    ModelKind::Embedding,
    ModelKind::Synthesis,
    ModelKind::Transcription,
];

/// The model provider reached at `endpoint` over `adapter`.
fn provider(adapter: Adapter, endpoint: &str) -> ModelProvider {
    ModelProvider {
        adapter: adapter.name.into(),
        at: Some(At::Endpoint(endpoint.into())),
        ..Default::default()
    }
}

/// The connection a preset hands out: its name, and the one thing it reaches.
fn template(name: &str, target: impl Into<Target>) -> Connection {
    Connection {
        name: name.into(),
        target: Some(target.into()),
        ..Default::default()
    }
}

/// The preset of a service that serves models.
fn preset(
    connection: Connection,
    settings: Vec<SettingField>,
    signup: &str,
    kinds: &[ModelKind],
) -> ProviderPreset {
    ProviderPreset {
        connection: Some(connection).into(),
        signup_url: signup.into(),
        roles: kinds
            .iter()
            .flat_map(|kind| kind.roles())
            .map(Into::into)
            .collect(),
        settings,
        ..Default::default()
    }
}

/// The preset of a service a person adds: the name they see, how it is spoken to,
/// where it is reached, its sign-up page, and the kinds of model it serves.
fn service(
    name: &str,
    adapter: Adapter,
    endpoint: &str,
    signup: &str,
    kinds: &[ModelKind],
) -> ProviderPreset {
    preset(
        template(name, provider(adapter, endpoint)),
        adapter.settings(),
        signup,
        kinds,
    )
}

/// The services the host ships with, in the order the owner sees them: the first
/// preset of each role is the one a new assignment starts from.
fn built_in() -> [ProviderPreset; 11] {
    [
        service(
            "OpenRouter",
            adapters::OPENROUTER,
            "https://openrouter.ai/api/v1",
            "https://openrouter.ai/keys",
            LANGUAGE,
        ),
        // The host keeps the connection to its own runtime from the start.
        preset(
            crate::local::connection(),
            adapters::LOCAL.settings(),
            "",
            EVERY_KIND,
        ),
        service(
            "Anthropic",
            adapters::ANTHROPIC,
            "https://api.anthropic.com",
            "https://console.anthropic.com/",
            LANGUAGE,
        ),
        service(
            "OpenAI",
            adapters::OPENAI,
            "https://api.openai.com/v1",
            "https://platform.openai.com/api-keys",
            EVERY_KIND,
        ),
        service(
            "Google Gemini",
            adapters::GEMINI,
            "https://generativelanguage.googleapis.com",
            "https://aistudio.google.com/apikey",
            &[
                ModelKind::Language,
                ModelKind::Synthesis,
                ModelKind::Transcription,
            ],
        ),
        service(
            "さくらのAI Engine",
            adapters::SAKURA,
            "https://api.ai.sakura.ad.jp/v1",
            "https://www.sakura.ad.jp/aipf/",
            EVERY_KIND,
        ),
        service(
            "Ollama（ローカル）",
            adapters::COMPATIBLE,
            "http://127.0.0.1:11434/v1",
            "",
            LANGUAGE,
        ),
        service(
            "OpenAI 互換",
            adapters::COMPATIBLE,
            "http://localhost:8000/v1",
            "",
            EVERY_KIND,
        ),
        service(
            "VOICEVOX 互換（URL を指定）",
            adapters::VOICEVOX,
            "http://127.0.0.1:50021",
            "https://voicevox.hiroshiba.jp/",
            SYNTHESIS,
        ),
        service(
            "Irodori-TTS（ローカル）",
            adapters::COMPATIBLE,
            "http://127.0.0.1:8088/v1",
            "https://github.com/Aratako/Irodori-TTS",
            SYNTHESIS,
        ),
        service(
            "ローカル Raw STT",
            adapters::RAW,
            "http://127.0.0.1:8080",
            "",
            TRANSCRIPTION,
        ),
    ]
}

/// The presets of the providers a plugin declares, then those of its agents.
fn declared(plugin: &Installed) -> impl Iterator<Item = ProviderPreset> {
    let providers = plugin.manifest.providers.iter().filter_map(|declared| {
        let adapter = adapters::adapter_of(&declared.api)?;
        let provider = ModelProvider {
            adapter: adapter.name.into(),
            at: PluginProvider {
                plugin_id: plugin.manifest.id.clone(),
                provider: declared.id.clone(),
                ..Default::default()
            }
            .into(),
            settings: declared.settings.clone().into_iter().collect(),
            ..Default::default()
        };
        Some(preset(
            template(&declared.name, provider),
            adapter.settings(),
            &declared.signup_url,
            &declared.kinds,
        ))
    });
    let agents = plugin.manifest.agents.iter().filter_map(|agent| {
        let (program, args) = agent.command.resolve(&plugin.dir).ok()?;
        let command = Command {
            program,
            args,
            cwd: plugin.dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        Some(ProviderPreset {
            connection: Some(template(&agent.name, command)).into(),
            // An agent is the harness the work role runs, and no other.
            roles: vec![Role::Work.into()],
            ..Default::default()
        })
    });
    providers.chain(agents)
}

/// Every service a new connection can start from: the host's own list, then what
/// the plugins declare.
pub(crate) fn list<'a>(plugins: impl Iterator<Item = &'a Installed>) -> Vec<ProviderPreset> {
    built_in()
        .into_iter()
        .chain(plugins.flat_map(declared))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::check;
    use std::collections::BTreeSet;

    /// Every role has a service to start from, which is one row however many
    /// roles it serves.
    #[test]
    fn every_role_starts_from_a_built_in_service() {
        let list = list(std::iter::empty());
        let first = |role: Role| {
            let row = list.iter().find(|row| row.roles.contains(&role.into()))?;
            let provider = row.connection.as_option()?.model()?;
            Some(provider.adapter.as_str())
        };
        for role in ModelKind::Language.roles() {
            assert_eq!(first(role), Some("openrouter"), "{role:?}");
        }
        for role in [Role::Embedding, Role::Synthesis, Role::Transcription] {
            assert_eq!(first(role), Some("local"), "{role:?}");
        }
        let names: BTreeSet<_> = list.iter().map(|row| &*row.connection.name).collect();
        assert_eq!(names.len(), list.len());
    }

    /// The host takes the connection of every preset as it stands, and keeps none
    /// but the one to its own runtime already.
    #[test]
    fn every_preset_is_a_connection_the_host_takes() {
        for row in built_in() {
            let mut connection = row.connection.into_option().expect("a connection");
            let kept = connection.model().is_some_and(|model| model.at.is_none());
            assert_eq!(connection.id.is_empty(), !kept, "{connection:?}");
            assert!(check(&mut connection).is_ok(), "{connection:?}");
        }
    }
}
