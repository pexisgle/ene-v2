//! `plugin.json`: what a host plugin adds and the commands that serve it.

use crate::model::adapters::adapter_of;
use anyhow::{Context as _, Result, ensure};
use ene_rpc::{
    Command as Program, ModelKind, NumberRange, SettingChoice, SettingField, plugin::Part,
};
use ene_sidecar::template;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// What the plugin asks the person to fill in, which its servers name as
    /// `${user_config.<key>}`.
    pub user_config: BTreeMap<String, Setting>,
    pub providers: Vec<Provider>,
    pub mcp_servers: BTreeMap<String, Server>,
    pub agents: Vec<Agent>,
    pub hooks: BTreeMap<HookEvent, Vec<Command>>,
}

/// One setting the plugin declares, after the `user_config` block of MCPB bundles.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Setting {
    pub title: String,
    pub description: String,
    /// Whether the value is kept in the credential store and never sent back.
    pub sensitive: bool,
    /// Whether the plugin's servers need a value to start.
    pub required: bool,
    pub default: Option<String>,
    /// The values to pick from; free text when empty.
    pub choices: Vec<String>,
    /// The least and the most a number may be, which makes the setting a number.
    pub range: Option<[f64; 2]>,
}

/// The fields the person is asked to fill in for `settings`.
pub(crate) fn fields(settings: &BTreeMap<String, Setting>) -> Vec<SettingField> {
    settings
        .iter()
        .map(|(key, setting)| setting.field(key))
        .collect()
}

impl Setting {
    /// The field the person is asked to fill in.
    pub(crate) fn field(&self, key: &str) -> SettingField {
        use ene_rpc::setting_field::Type;
        let choices: Vec<SettingChoice> = self
            .choices
            .iter()
            .map(|choice| SettingChoice {
                value: choice.clone(),
                label: choice.clone(),
                ..Default::default()
            })
            .collect();
        let kind = if self.sensitive {
            Type::Secret
        } else if !choices.is_empty() {
            Type::Choice
        } else if self.range.is_some() {
            Type::Number
        } else {
            Type::Text
        };
        SettingField {
            key: key.into(),
            label: self.title.clone(),
            r#type: kind.into(),
            choices,
            default_value: self.default.clone().unwrap_or_default(),
            description: self.description.clone(),
            required: self.required,
            range: self
                .range
                .map(|[min, max]| NumberRange {
                    min,
                    max,
                    ..Default::default()
                })
                .into(),
            ..Default::default()
        }
    }

    /// Checks that the host can keep the setting and offer its default.
    fn check(&self, key: &str) -> Result<()> {
        ensure!(slug(key, b'_'), "setting keys are lowercase, digits and _");
        ensure!(!self.title.is_empty(), "setting {key} needs a title");
        // A secret's value only ever comes from the keychain, so neither fixed
        // choices nor a default could reach a server.
        let fixes = !self.choices.is_empty() || self.default.is_some();
        ensure!(!(self.sensitive && fixes), "the secret {key} fixes a value");
        let ordered = self.range.is_none_or(|[min, max]| min <= max);
        ensure!(ordered, "{key} ends before it begins");
        let default = self
            .default
            .iter()
            .map(|value| (key.to_owned(), value.clone()));
        crate::settings::check(&[self.field(key)], &default.collect())
            .with_context(|| format!("{key} has a foreign default"))
    }
}

/// A model provider: a server that speaks an API the host knows, which the plugin
/// may bring along.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Provider {
    pub id: String,
    pub name: String,
    /// The kinds of model it serves, in the contract's own words.
    pub kinds: Vec<ModelKind>,
    /// The API it speaks: `openai`, `anthropic`, `gemini` or `voicevox`.
    pub api: String,
    /// Where it answers, which may name the port its program was given.
    pub endpoint: String,
    /// The program that answers there; none for a server that already runs
    /// somewhere.
    pub server: Option<Server>,
    #[serde(default)]
    pub signup_url: String,
    /// What a connection to it says from the start, among what its API declares.
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    /// What a voice of its speech models may say, declared as in `user_config`: a
    /// request carries every answer under its key.
    #[serde(default)]
    pub voice: BTreeMap<String, Setting>,
}

/// A program the host starts for the plugin, whose words and variables may name
/// `${user_config.<key>}`.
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
    /// The words this OS runs.
    fn words(&self) -> Result<&[String]> {
        match self {
            Self::Plain(words) => Ok(words),
            Self::PerOs(by_os) => by_os
                .get(std::env::consts::OS)
                .map(Vec::as_slice)
                .context("the plugin has no command for this OS"),
        }
    }

    /// Every word of the command, whichever OS it is for.
    fn every_word(&self) -> Vec<&str> {
        match self {
            Self::Plain(words) => words.iter().map(String::as_str).collect(),
            Self::PerOs(by_os) => by_os.values().flatten().map(String::as_str).collect(),
        }
    }

    /// The executable and arguments for this OS.
    pub(crate) fn resolve(&self, dir: &Path) -> Result<(String, Vec<String>)> {
        let words = self.words()?;
        let (program, args) = words.split_first().context("empty plugin command")?;
        let program = program_path(program, dir, super::exe_dir().as_deref())?;
        Ok((program, args.to_vec()))
    }
}

/// Whether `text` is a name the host can keep: at most 64 bytes of lowercase
/// letters, digits and `extra`.
fn slug(text: &str, extra: u8) -> bool {
    let kept = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == extra;
    !text.is_empty() && text.len() <= 64 && text.bytes().all(kept)
}

/// Where a command's program is: a relative path in the plugin's folder, a bare
/// name's copy beside the host executable, or PATH. It may not leave the folder.
fn program_path(program: &str, dir: &Path, beside: Option<&Path>) -> Result<String> {
    let path = Path::new(program);
    let leaves = |part| part == std::path::Component::ParentDir;
    let inside = !path.components().any(leaves);
    ensure!(inside, "the plugin command leaves its folder");
    if !path.is_relative() {
        return Ok(program.to_owned());
    }
    if path.components().count() > 1 {
        return Ok(dir.join(path).to_string_lossy().into_owned());
    }
    // Windows needs `program.exe` for the copy the host ships.
    let shipped = [program.to_owned(), format!("{program}.exe")];
    let shipped = shipped.iter().map(|name| beside.map(|dir| dir.join(name)));
    let shipped = shipped.flatten().find(|path| path.is_file());
    let found = shipped.map(|path| path.to_string_lossy().into_owned());
    Ok(found.unwrap_or_else(|| program.to_owned()))
}

impl Manifest {
    /// Reads the manifest, together with the bytes it was read from, so a change
    /// to anything in the file can be told apart.
    pub(crate) fn read_with_bytes(dir: &Path) -> Result<(Self, Vec<u8>)> {
        let bytes = std::fs::read(dir.join("plugin.json"))?;
        let manifest: Self = serde_json::from_slice(&bytes)?;
        let kept = slug(&manifest.id, b'-');
        ensure!(kept, "plugin ids use lowercase letters, digits and hyphens");
        ensure!(!manifest.name.is_empty(), "a plugin needs a name");
        manifest.check()?;
        Ok((manifest, bytes))
    }

    /// Checks what the host would otherwise meet later: a `user_config` block it
    /// can keep, servers that name only that, and providers it can speak to.
    fn check(&self) -> Result<()> {
        for (key, setting) in &self.user_config {
            setting.check(key)?;
        }
        for (name, server) in &self.mcp_servers {
            self.check_server(name, server)?;
        }
        for provider in &self.providers {
            let id = &provider.id;
            let adapter = adapter_of(&provider.api);
            let adapter = adapter.with_context(|| format!("provider {id} names an unknown api"))?;
            self.check_names(id, &provider.endpoint, false)?;
            if let Some(server) = &provider.server {
                self.check_server(id, server)?;
            }
            let answers = provider.settings.clone().into_iter().collect();
            crate::settings::check(&adapter.settings(), &answers)?;
            // Only OpenAI's protocol carries a field its server alone knows.
            let carried = provider.voice.is_empty() || adapter.is_compatible();
            ensure!(carried, "the api of {id} takes no voice of its own");
            for (key, setting) in &provider.voice {
                setting.check(key)?;
                ensure!(!setting.sensitive, "a voice keeps no secret {key}");
            }
        }
        let named = self.agents.iter().all(|agent| !agent.name.is_empty());
        ensure!(named, "an agent needs a name");
        Ok(())
    }

    /// Checks what a server is started with: a secret may only be in a variable,
    /// since anyone may read a command line.
    fn check_server(&self, name: &str, server: &Server) -> Result<()> {
        for word in server.command.every_word() {
            self.check_names(name, word, false)?;
        }
        for value in server.env.values() {
            self.check_names(name, value, true)?;
        }
        Ok(())
    }

    fn check_names(&self, name: &str, text: &str, secrets: bool) -> Result<()> {
        for key in template::names(text).filter_map(|name| name.strip_prefix(SETTING)) {
            let setting = self.user_config.get(key);
            let setting = setting.with_context(|| format!("{name} names {key} undeclared"))?;
            ensure!(
                secrets || !setting.sensitive,
                "{name} shows the secret {key}"
            );
        }
        Ok(())
    }

    /// What the plugin adds.
    pub(crate) fn parts(&self) -> impl Iterator<Item = Part> {
        [
            (Part::Provider, !self.providers.is_empty()),
            (Part::Mcp, !self.mcp_servers.is_empty()),
            (Part::Agent, !self.agents.is_empty()),
            (Part::Hook, !self.hooks.is_empty()),
        ]
        .into_iter()
        .filter_map(|(part, added)| added.then_some(part))
    }
}

impl Server {
    /// The program as it starts from the plugin folder `dir`, with every
    /// placeholder `values` holds filled in. A secret's is left for the keychain.
    pub(crate) fn launch(&self, dir: &Path, values: &BTreeMap<String, String>) -> Result<Program> {
        let words = self.command.words()?.iter();
        let words = words.map(|word| template::fill(word, values)).collect();
        let (program, args) = Command::Plain(words).resolve(dir)?;
        let env = self.env.iter();
        let env = env.map(|(variable, value)| (variable.clone(), template::fill(value, values)));
        Ok(Program {
            program,
            args,
            cwd: dir.to_string_lossy().into_owned(),
            env: env.collect(),
            ..Default::default()
        })
    }
}

/// The placeholder of the port a provider's program was given.
pub(super) const PORT: &str = "port";
/// What the placeholder of every setting starts with.
const SETTING: &str = "user_config.";

/// The placeholder of the setting `key`.
pub(super) fn placeholder(key: &str) -> String {
    format!("{SETTING}{key}")
}

/// A plugin folder: `<state>/plugins/<id>`./// A plugin folder: `<state>/plugins/<id>`.
pub(crate) fn folder(state: &Path, id: &str) -> PathBuf {
    state.join("plugins").join(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the manifest `text` from a folder of its own.
    fn read(text: &str) -> Result<Manifest> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("plugin.json"), text)?;
        Ok(Manifest::read_with_bytes(dir.path())?.0)
    }

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        let pair = |(key, value): &(&str, &str)| (placeholder(key), (*value).to_owned());
        pairs.iter().map(pair).collect()
    }

    /// A command resolves in the plugin's folder, beside the host or on PATH, and
    /// may not leave the plugin's folder.
    #[test]
    fn commands_resolve_in_the_plugin_folder_beside_the_host_or_on_path() -> Result<()> {
        let dir = Path::new("/plugins/acme");
        let beside = tempfile::tempdir()?;
        std::fs::write(beside.path().join("ene-web-search"), "")?;
        let beside = beside.path();
        let local = Command::Plain(vec!["./tts".into(), "--fast".into()]);
        let tts = dir.join("./tts").to_string_lossy().into_owned();
        assert_eq!(local.resolve(dir)?, (tts, vec!["--fast".to_owned()]));
        assert_eq!(Command::Plain(vec!["uvx".into()]).resolve(dir)?.0, "uvx");
        assert_eq!(
            program_path("ene-web-search", dir, Some(beside))?,
            beside.join("ene-web-search").to_string_lossy()
        );
        let here = std::env::consts::OS.to_owned();
        let per_os = Command::PerOs(BTreeMap::from([(here, vec!["bin/tool".to_owned()])]));
        let tool = dir.join("bin/tool").to_string_lossy().into_owned();
        assert_eq!(per_os.resolve(dir)?.0, tool);
        let escaping = Command::Plain(vec!["../escape".into()]);
        assert!(escaping.resolve(dir).is_err());
        Ok(())
    }

    /// Every shape of manifest the host refuses.
    #[test]
    fn what_the_host_cannot_keep_is_refused() -> Result<()> {
        let good = read(
            r#"{"id":"acme","name":"Acme","user_config":{
                "provider":{"title":"Provider","choices":["a","b"],"default":"a"},
                "endpoint":{"title":"Endpoint"},
                "api_key":{"title":"Key","sensitive":true,"required":true}}}"#,
        )?;
        assert_eq!(good.user_config.len(), 3);
        for text in [
            // A name, an id, and a key the host cannot keep.
            r#"{"id":"acme"}"#,
            r#"{"id":"Acme","name":"Acme"}"#,
            r#"{"id":"acme","name":"Acme","user_config":{"Bad-Key":{"title":"x"}}}"#,
            // A default outside the choices.
            r#"{"id":"acme","name":"Acme","user_config":{"key":{"title":"x","choices":["a"],"default":"b"}}}"#,
            // A secret with choices, and one with a default: neither reaches the
            // person or the server.
            r#"{"id":"acme","name":"Acme","user_config":{"key":{"title":"x","sensitive":true,"choices":["a"]}}}"#,
            r#"{"id":"acme","name":"Acme","user_config":{"key":{"title":"x","sensitive":true,"default":"a"}}}"#,
            // A secret on a command line, and a key no setting declares.
            r#"{"id":"acme","name":"Acme","user_config":{"k":{"title":"x","sensitive":true}},
                "mcp_servers":{"s":{"command":["./search","${user_config.k}"]}}}"#,
            r#"{"id":"acme","name":"Acme","mcp_servers":{"s":{"command":["./search"],
                "env":{"K":"${user_config.gone}"}}}}"#,
            // An api the host does not speak, one that takes no such setting or
            // voice, and an address that shows a secret.
            r#"{"id":"acme","name":"Acme","providers":[{"id":"p","name":"P","kinds":["language"],
                "api":"nonesuch","endpoint":"http://127.0.0.1:1"}]}"#,
            r#"{"id":"acme","name":"Acme","providers":[{"id":"p","name":"P","kinds":["language"],
                "api":"anthropic","endpoint":"http://127.0.0.1:1","settings":{"api":"chat"}}]}"#,
            r#"{"id":"acme","name":"Acme","providers":[{"id":"p","name":"P","kinds":["synthesis"],
                "api":"voicevox","endpoint":"http://127.0.0.1:1","voice":{"style":{"title":"x"}}}]}"#,
            r#"{"id":"acme","name":"Acme","user_config":{"k":{"title":"x","sensitive":true}},
                "providers":[{"id":"p","name":"P","kinds":["language"],"api":"openai",
                "endpoint":"http://127.0.0.1:1/${user_config.k}"}]}"#,
        ] {
            assert!(read(text).is_err(), "{text} is refused");
        }
        Ok(())
    }

    /// A server launches with the values the person saved, and keeps a secret's
    /// placeholder for the keychain.
    #[test]
    fn a_server_launches_with_its_settings_and_leaves_a_secret_to_the_keychain() -> Result<()> {
        let manifest = read(
            r#"{"id":"acme","name":"Acme","user_config":{
                "provider":{"title":"Provider","default":"mwmbl"},
                "api_key":{"title":"Key","sensitive":true},
                "optional":{"title":"Optional"}},
                "mcp_servers":{"search":{
                    "command":["./search","--provider","${user_config.provider}"],
                    "env":{"KEY":"${user_config.api_key}","EMPTY":"x${user_config.optional}"}}}}"#,
        )?;
        let dir = Path::new("/plugins/acme");
        let search = &manifest.mcp_servers["search"];
        let saved = values(&[("provider", "brave"), ("optional", "")]);
        let started = search.launch(dir, &saved)?;
        assert_eq!(started.program, dir.join("./search").to_string_lossy());
        assert_eq!(started.cwd, dir.to_string_lossy());
        assert_eq!(started.args, ["--provider", "brave"]);
        // The keychain fills a secret in when the server starts.
        assert_eq!(started.env["KEY"], "${user_config.api_key}");
        assert_eq!(started.env["EMPTY"], "x");
        // A value the host does not hold leaves its placeholder.
        let unset = search.launch(dir, &values(&[]))?;
        assert_eq!(unset.args, ["--provider", "${user_config.provider}"]);
        Ok(())
    }
}
