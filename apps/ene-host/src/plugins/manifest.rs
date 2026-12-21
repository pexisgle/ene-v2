//! `plugin.json`: what a host plugin adds and the commands that serve it.
use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub providers: Vec<Provider>,
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, Server>,
    #[serde(default)]
    pub agents: Vec<Agent>,
    #[serde(default)]
    pub hooks: BTreeMap<HookEvent, Vec<Command>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Modality {
    Llm,
    Embedding,
    Tts,
    Stt,
}

/// A model provider: either a known API at an endpoint, or a command that
/// answers the provider methods over JSON-RPC.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Provider {
    pub id: String,
    pub name: String,
    pub kinds: Vec<Modality>,
    /// A built-in adapter (`openai`, `anthropic`, `gemini`, `voicevox`).
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub command: Option<Command>,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub signup_url: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// Whether the command answers `synthesize/open` with a session that takes
    /// the utterance's text as it arrives, instead of one call per sentence.
    #[serde(default)]
    pub streaming_tts: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Server {
    pub command: Command,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Agent {
    pub id: String,
    pub name: String,
    pub command: Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HookEvent {
    Perception,
    BeforeSpeech,
    BeforeTool,
    AfterTool,
    Activated,
    ConversationFinished,
}

/// An executable and its arguments, or one per OS (`windows`, `linux`, `macos`).
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum Command {
    Plain(Vec<String>),
    PerOs(BTreeMap<String, Vec<String>>),
}

impl Command {
    /// The executable and arguments for this OS. A program named by a relative
    /// path (`./tool`, `bin/tool`) is resolved in the plugin's folder; a bare
    /// name is looked up on PATH.
    pub(crate) fn resolve(&self, dir: &Path) -> Result<(String, Vec<String>)> {
        let words = match self {
            Self::Plain(words) => words,
            Self::PerOs(by_os) => by_os
                .get(std::env::consts::OS)
                .context("the plugin has no command for this OS")?,
        };
        let (program, args) = words.split_first().context("empty plugin command")?;
        let relative = Path::new(program);
        let program = if relative.components().count() > 1 && relative.is_relative() {
            let path = dir.join(relative);
            ensure!(
                !relative
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir)),
                "plugin command leaves the plugin folder"
            );
            path.to_string_lossy().into_owned()
        } else {
            program.clone()
        };
        Ok((program, args.to_vec()))
    }
}

impl Manifest {
    pub(crate) fn read(dir: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(dir.join("plugin.json"))?;
        let manifest: Self = serde_json::from_str(&text)?;
        ensure!(
            !manifest.id.is_empty()
                && manifest.id.len() <= 64
                && manifest
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "plugin ids use lowercase letters, digits and hyphens"
        );
        for provider in &manifest.providers {
            ensure!(
                provider.api.is_some() != provider.command.is_some(),
                "provider {} needs either api or command",
                provider.id
            );
            if let Some(api) = &provider.api {
                ensure!(
                    crate::model::presets::adapter_of(api).is_some(),
                    "provider {} names an unknown api",
                    provider.id
                );
            }
        }
        Ok(manifest)
    }

    pub(crate) fn capabilities(&self) -> Vec<String> {
        [
            ("provider", !self.providers.is_empty()),
            ("mcp", !self.mcp_servers.is_empty()),
            ("agent", !self.agents.is_empty()),
            ("hook", !self.hooks.is_empty()),
        ]
        .into_iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| name.to_owned())
        .collect()
    }

    pub(crate) fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|provider| provider.id == id)
    }
}

/// A plugin folder: `<state>/plugins/<id>`.
pub(crate) fn folder(state: &Path, id: &str) -> PathBuf {
    state.join("plugins").join(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_provider_says_whether_it_streams_speech_and_defaults_to_no() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("plugin.json"),
            r#"{"id":"acme","name":"Acme","providers":[
                {"id":"acme-tts","name":"Acme","kinds":["tts"],"command":["./tts"],"streaming_tts":true},
                {"id":"acme-voice","name":"Acme","kinds":["tts"],"command":["./voice"]}]}"#,
        )?;
        let manifest = Manifest::read(dir.path())?;
        assert!(
            manifest
                .provider("acme-tts")
                .context("no streaming provider")?
                .streaming_tts
        );
        assert!(
            !manifest
                .provider("acme-voice")
                .context("no sentence provider")?
                .streaming_tts,
            "a provider only streams speech when it says so"
        );
        Ok(())
    }

    #[test]
    fn commands_resolve_in_the_plugin_folder_or_on_path() -> Result<()> {
        let dir = Path::new("/plugins/acme");
        let local = Command::Plain(vec!["./tts".into(), "--fast".into()]);
        assert_eq!(
            local.resolve(dir)?,
            (
                dir.join("./tts").to_string_lossy().into_owned(),
                vec!["--fast".to_owned()]
            )
        );
        assert_eq!(
            Command::Plain(vec!["uvx".into()]).resolve(dir)?.0,
            "uvx".to_owned()
        );
        assert!(
            Command::Plain(vec!["../escape".into()])
                .resolve(dir)
                .is_err()
        );
        let per_os = Command::PerOs(BTreeMap::from([(
            std::env::consts::OS.to_owned(),
            vec!["bin/tool".to_owned()],
        )]));
        assert_eq!(
            per_os.resolve(dir)?.0,
            dir.join("bin/tool").to_string_lossy()
        );
        Ok(())
    }
}
