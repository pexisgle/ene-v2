//! The single `PluginDescriptor` every Host plugin declares at startup, and
//! the declarative `plugin.json` manifest an external package is installed
//! from.
//!
//! A built-in plugin (`crates/ene-plugin-*`) builds its descriptor in code
//! and is wired in-process by `apps/ene-host`. A `plugin.json` package
//! declares what it bundles instead of a program that answers a protocol:
//! MCP servers, an external ACP agent, one-roundtrip hook commands or URLs,
//! a `skills/` directory and its `SettingField` settings
//! ([plugins](docs/design/plugins.md) 5-2).

use ene_domain::id::{PluginId, validate_plugin_id};
use ene_domain::safety::StimulusKind;
use ene_domain::settings::SettingField;
use ene_domain::types::{LocalizedText, Modality, ToolDef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The version of this contract (`ene-plugin-abi`). A plugin whose `abi`
/// differs from the host's is not loaded.
pub const PLUGIN_ABI_VERSION: u32 = 1;

/// The default `timeout_ms` of a hook subscription: 10 seconds.
pub fn default_hook_timeout_ms() -> u32 {
    10_000
}

/// The `abi` a manifest takes when it does not declare one.
fn default_abi() -> u32 {
    PLUGIN_ABI_VERSION
}

/// Whether a plugin stores conversation-derived data when it does not say.
fn default_stores_conversation_data() -> bool {
    true
}

/// The empty description a manifest takes when it does not declare one.
fn default_description() -> LocalizedText {
    LocalizedText::Plain(String::new())
}

/// The `skills/` directory a package takes when it does not name one.
fn default_skills_dir() -> String {
    "skills".to_owned()
}

/// One hook a plugin subscribes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    /// A stimulus reached the attention layer.
    OnStimulus,
    /// A dialogue turn's (or work session's) prompt is being built.
    BeforeTurn,
    /// A work session is about to run an external tool.
    BeforeTool,
    /// A tool run finished (notification only).
    AfterTool,
    /// Background conversation compaction ran, in parallel with the core
    /// summary.
    OnCompact,
    /// `POST /v1/plugins/{id}/action` was called.
    OnAction,
    /// History was erased or the plugin's data was reset.
    OnHistoryErased,
    /// A companion was deleted.
    OnCompanionDeleted,
}

/// One hook subscription inside a [`PluginDescriptor`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookSubscription {
    pub event: HookEvent,
    /// For `on_stimulus`: only the stimulus kinds to invoke the hook for.
    /// Empty subscribes to every kind.
    #[serde(default)]
    pub kinds: Vec<StimulusKind>,
    /// A `critical` hook of an enabled plugin blocks the call while the
    /// plugin is down (fail-closed); an advisory one only logs a warning.
    #[serde(default)]
    pub critical: bool,
    /// Hooks run by ascending `priority`, then by plugin id.
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_hook_timeout_ms")]
    pub timeout_ms: u32,
}

/// One model use slot a plugin declares (`model_slots`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelSlotDecl {
    /// The slot id, e.g. `approval.decision`.
    pub id: String,
    pub modality: Modality,
    /// The next slot to try when this one is unassigned, e.g. `decision`.
    #[serde(default)]
    pub fallback: Option<String>,
    /// Whether a companion may override the assignment.
    #[serde(default)]
    pub companion_overridable: bool,
}

/// An optional capability a plugin declares next to the standard hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginCapability {
    /// The plugin owns provider install / removal and asks the core to
    /// update `model_assignments` when a catalog model lands.
    ModelLifecycle,
}

/// One provider type a plugin offers (`providers`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderDecl {
    pub id: String,
    pub label: LocalizedText,
    pub modalities: Vec<Modality>,
    /// The connection-layer settings this provider type declares.
    #[serde(default)]
    pub settings: Vec<SettingField>,
}

/// One work strategy (`WorkHarness`) a plugin offers (`work_harnesses`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkHarnessDecl {
    pub id: String,
    pub label: LocalizedText,
    pub description: LocalizedText,
}

/// Which side of a history erase a stored value belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DataClass {
    /// Derived from conversation: removed by a history erase.
    #[default]
    Conversation,
    /// Settings-like data (schedules, approval rules, audit logs): kept.
    Settings,
}

/// The single declaration every Host plugin makes at startup. The host owns
/// the registry in memory and never rescans disk per call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginDescriptor {
    /// The contract version; must equal [`PLUGIN_ABI_VERSION`].
    pub abi: u32,
    pub id: PluginId,
    pub name: LocalizedText,
    pub version: String,
    pub description: LocalizedText,
    #[serde(default)]
    pub settings: Vec<SettingField>,
    #[serde(default)]
    pub model_slots: Vec<ModelSlotDecl>,
    #[serde(default)]
    pub capabilities: Vec<PluginCapability>,
    /// Standard action set id -> the action names the plugin implements.
    #[serde(default)]
    pub action_sets: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub hooks: Vec<HookSubscription>,
    #[serde(default)]
    pub tools: Vec<ToolDef>,
    #[serde(default)]
    pub providers: Vec<ProviderDecl>,
    #[serde(default)]
    pub work_harnesses: Vec<WorkHarnessDecl>,
    /// Whether the plugin emits stimuli on its own (e.g. schedules).
    #[serde(default)]
    pub stimulus_sources: bool,
    /// Whether the plugin stores conversation-derived data; `false` takes it
    /// out of history erases.
    #[serde(default = "default_stores_conversation_data")]
    pub stores_conversation_data: bool,
}

impl PluginDescriptor {
    /// A descriptor at the current ABI version with every declaration empty.
    pub fn new(
        id: PluginId,
        name: LocalizedText,
        version: &str,
        description: LocalizedText,
    ) -> Self {
        Self {
            abi: PLUGIN_ABI_VERSION,
            id,
            name,
            version: version.to_owned(),
            description,
            settings: Vec::new(),
            model_slots: Vec::new(),
            capabilities: Vec::new(),
            action_sets: BTreeMap::new(),
            hooks: Vec::new(),
            tools: Vec::new(),
            providers: Vec::new(),
            work_harnesses: Vec::new(),
            stimulus_sources: false,
            stores_conversation_data: true,
        }
    }
}

/// A command a `plugin.json` package starts: one flat argv, or one argv per
/// OS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PluginCommand {
    /// The same argv on every OS.
    Flat(Vec<String>),
    /// An argv per OS; the host picks the one for the OS it runs on.
    PerOs(OsCommands),
}

impl PluginCommand {
    /// The argv for `os` (`windows`, `linux` or `macos`). A flat command
    /// answers for every OS.
    pub fn for_os(&self, os: &str) -> Option<&[String]> {
        match self {
            Self::Flat(command) => Some(command),
            Self::PerOs(commands) => match os {
                "windows" => commands.windows.as_deref(),
                "linux" => commands.linux.as_deref(),
                "macos" => commands.macos.as_deref(),
                _ => None,
            },
        }
    }

    /// Every declared argv, for validation.
    fn all_argv(&self) -> Vec<&[String]> {
        match self {
            Self::Flat(command) => vec![command],
            Self::PerOs(commands) => [
                commands.windows.as_deref(),
                commands.linux.as_deref(),
                commands.macos.as_deref(),
            ]
            .into_iter()
            .flatten()
            .collect(),
        }
    }
}

/// The per-OS argv of a [`PluginCommand::PerOs`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OsCommands {
    #[serde(default)]
    pub windows: Option<Vec<String>>,
    #[serde(default)]
    pub linux: Option<Vec<String>>,
    #[serde(default)]
    pub macos: Option<Vec<String>>,
}

/// One MCP server a declarative package bridges (`mcp_servers`): a local
/// `stdio` child process, started inside `ene-sidecar`, or a remote server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct McpServerDecl {
    pub command: PluginCommand,
    /// Extra environment variables. Secrets reach the process only through
    /// `env`, never through command-line arguments.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// The external ACP agent a package adds as a work harness choice
/// (`acp_agent`). Its tool permissions come back as `before_tool` hooks; the
/// calls it makes without asking are neither approved nor audited, which the
/// connection's settings screen states.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AcpAgentDecl {
    pub command: PluginCommand,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// One one-roundtrip external hook a package declares (`hooks`): a command
/// that reads the hook's input JSON on stdin and answers its output JSON on
/// stdout once, or a local URL that answers one POST. There is no callback
/// into the host, and a response that does not fit the hook's typed output
/// counts as that hook's failure, so a `critical` one fails closed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExternalHookDecl {
    pub event: HookEvent,
    /// A `critical` hook of an enabled package blocks the call while it is
    /// down (fail-closed); an advisory one only logs a warning.
    #[serde(default)]
    pub critical: bool,
    #[serde(default = "default_hook_timeout_ms")]
    pub timeout_ms: u32,
    /// The command whose `stdin`/`stdout` carries the one roundtrip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<PluginCommand>,
    /// The local URL that answers the one roundtrip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// The `plugin.json` an external or bundled package is installed from.
///
/// A package bundles standard parts, not a program that answers a plugin
/// protocol: MCP servers, an ACP agent, one-roundtrip hooks, `SKILL.md`
/// documents and settings. `POST /v1/plugins/install` takes it as a zip
/// checked for path traversal, symlinks and size; a package that
/// [`spawns_local_command`](PluginManifest::spawns_local_command) is only
/// installed with local authorization.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginManifest {
    #[serde(default = "default_abi")]
    pub abi: u32,
    pub id: PluginId,
    pub name: LocalizedText,
    pub version: String,
    #[serde(default = "default_description")]
    pub description: LocalizedText,
    #[serde(default = "default_stores_conversation_data")]
    pub stores_conversation_data: bool,
    #[serde(default)]
    pub settings: Vec<SettingField>,
    /// The MCP servers this package bridges, by name.
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerDecl>,
    /// The one external ACP agent this package adds, when it adds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_agent: Option<AcpAgentDecl>,
    /// The one-roundtrip external hooks this package adds.
    #[serde(default)]
    pub hooks: Vec<ExternalHookDecl>,
    /// Where the bundled `SKILL.md` documents live, relative to the package
    /// root. Defaults to `skills`.
    #[serde(default = "default_skills_dir")]
    pub skills_dir: String,
}

impl PluginManifest {
    /// Parses and validates a `plugin.json`: the plugin id must be valid and
    /// no declared command may contain `..` (path traversal).
    pub fn parse(json: &str) -> anyhow::Result<Self> {
        let manifest: Self = serde_json::from_str(json)?;
        validate_plugin_id(manifest.id.as_str())?;
        for (name, server) in &manifest.mcp_servers {
            validate_commands(&server.command)
                .map_err(|error| error.context(format!("mcp_servers.{name}")))?;
        }
        if let Some(agent) = &manifest.acp_agent {
            validate_commands(&agent.command).map_err(|error| error.context("acp_agent"))?;
        }
        for (index, hook) in manifest.hooks.iter().enumerate() {
            if let Some(command) = &hook.command {
                validate_commands(command)
                    .map_err(|error| error.context(format!("hooks[{index}]")))?;
            }
        }
        Ok(manifest)
    }

    /// Whether installing this package starts a local child process: a
    /// `stdio` MCP server, an ACP agent, or a hook command. The host only
    /// installs one of those with local authorization, since a remote
    /// `presence` must not make the host run a program
    /// ([api](docs/api.md) 2-1).
    pub fn spawns_local_command(&self) -> bool {
        !self.mcp_servers.is_empty()
            || self.acp_agent.is_some()
            || self.hooks.iter().any(|hook| hook.command.is_some())
    }
}

/// Rejects empty argv and any argument containing `..`.
fn validate_commands(command: &PluginCommand) -> anyhow::Result<()> {
    for argv in command.all_argv() {
        anyhow::ensure!(!argv.is_empty(), "plugin command must not be empty");
        for argument in argv {
            anyhow::ensure!(
                !argument.contains(".."),
                "plugin command argument must not contain `..`: {argument}"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The argv of `command` for `os`, owned for easy comparison.
    fn argv(command: &PluginCommand, os: &str) -> Option<Vec<String>> {
        command.for_os(os).map(<[String]>::to_vec)
    }

    #[test]
    fn manifest_defaults_abi_conversation_flag_and_skills_dir() -> anyhow::Result<()> {
        let manifest = PluginManifest::parse(
            &json!({
                "id": "ene.local-runtime",
                "name": "ローカル推論ランタイム",
                "version": "1.0.0"
            })
            .to_string(),
        )?;
        assert_eq!(manifest.abi, PLUGIN_ABI_VERSION);
        assert!(manifest.stores_conversation_data);
        assert_eq!(manifest.mcp_servers, BTreeMap::new());
        assert_eq!(manifest.acp_agent, None);
        assert_eq!(manifest.hooks, Vec::new());
        assert_eq!(manifest.skills_dir, "skills");
        assert!(
            !manifest.spawns_local_command(),
            "a package that starts nothing needs no local authorization"
        );
        Ok(())
    }

    #[test]
    fn manifest_parses_mcp_servers_an_acp_agent_and_hooks() -> anyhow::Result<()> {
        let manifest = PluginManifest::parse(
            &json!({
                "id": "web-search",
                "name": "Web 検索",
                "version": "1.0.0",
                "stores_conversation_data": false,
                "skills_dir": "docs/skills",
                "mcp_servers": {
                    "search": {
                        "command": { "windows": ["run.exe"], "linux": ["./run"] },
                        "env": { "KEY": "${secret.api_key}" }
                    }
                },
                "acp_agent": {
                    "command": ["claude-code", "--acp"],
                    "env": { "A": "1" }
                },
                "hooks": [
                    {
                        "event": "before_tool",
                        "critical": true,
                        "timeout_ms": 5000,
                        "command": ["python3", "./guard.py"]
                    },
                    { "event": "after_tool", "url": "http://127.0.0.1:43117/audit" }
                ]
            })
            .to_string(),
        )?;
        assert!(!manifest.stores_conversation_data);
        assert_eq!(manifest.skills_dir, "docs/skills");
        let search = manifest
            .mcp_servers
            .get("search")
            .expect("mcp server parsed");
        assert_eq!(
            argv(&search.command, "windows"),
            Some(vec!["run.exe".to_owned()])
        );
        assert_eq!(
            argv(&search.command, "linux"),
            Some(vec!["./run".to_owned()])
        );
        let agent = manifest.acp_agent.as_ref().expect("acp agent parsed");
        assert_eq!(agent.env.get("A").map(String::as_str), Some("1"));
        assert_eq!(
            argv(&agent.command, "macos"),
            Some(vec!["claude-code".to_owned(), "--acp".to_owned()])
        );
        let guard = manifest.hooks.first().expect("the guard hook parsed");
        assert_eq!(guard.event, HookEvent::BeforeTool);
        assert!(guard.critical);
        assert_eq!(guard.timeout_ms, 5_000);
        assert_eq!(
            guard
                .command
                .as_ref()
                .and_then(|command| argv(command, "linux")),
            Some(vec!["python3".to_owned(), "./guard.py".to_owned()])
        );
        let audit = manifest.hooks.last().expect("the audit hook parsed");
        assert_eq!(audit.event, HookEvent::AfterTool);
        assert_eq!(audit.timeout_ms, default_hook_timeout_ms());
        assert_eq!(audit.command, None);
        assert_eq!(audit.url.as_deref(), Some("http://127.0.0.1:43117/audit"));
        assert!(manifest.spawns_local_command());
        Ok(())
    }

    #[test]
    fn spawns_local_command_separates_declared_urls_from_programs() -> anyhow::Result<()> {
        let hook_only_url = PluginManifest::parse(
            &json!({
                "id": "ene.x",
                "name": "x",
                "version": "1.0.0",
                "hooks": [{ "event": "after_tool", "url": "http://127.0.0.1:1/a" }]
            })
            .to_string(),
        )?;
        assert!(!hook_only_url.spawns_local_command());

        let hook_command = PluginManifest::parse(
            &json!({
                "id": "ene.x",
                "name": "x",
                "version": "1.0.0",
                "hooks": [{ "event": "before_tool", "command": ["./guard"] }]
            })
            .to_string(),
        )?;
        assert!(hook_command.spawns_local_command());

        let agent = PluginManifest::parse(
            &json!({
                "id": "ene.x",
                "name": "x",
                "version": "1.0.0",
                "acp_agent": { "command": ["claude-code"] }
            })
            .to_string(),
        )?;
        assert!(agent.spawns_local_command());
        Ok(())
    }

    #[test]
    fn manifest_rejects_invalid_plugin_ids() {
        for bad in ["Ene", "ene..approval", "ene_approval", ".ene", ""] {
            let json = json!({
                "id": bad,
                "name": "x",
                "version": "1.0.0"
            })
            .to_string();
            assert!(PluginManifest::parse(&json).is_err(), "{bad}");
        }
    }

    #[test]
    fn manifest_rejects_dotdot_in_commands() {
        let flat_json = json!({
            "id": "ene.x",
            "name": "x",
            "version": "1.0.0",
            "mcp_servers": { "s": { "command": ["../evil"] } }
        })
        .to_string();
        assert!(PluginManifest::parse(&flat_json).is_err());

        let os_json = json!({
            "id": "ene.x",
            "name": "x",
            "version": "1.0.0",
            "acp_agent": { "command": { "linux": ["ok", ".."] } }
        })
        .to_string();
        assert!(PluginManifest::parse(&os_json).is_err());

        let hook_json = json!({
            "id": "ene.x",
            "name": "x",
            "version": "1.0.0",
            "hooks": [{ "event": "before_tool", "command": ["../evil"] }]
        })
        .to_string();
        assert!(PluginManifest::parse(&hook_json).is_err());

        let empty_json = json!({
            "id": "ene.x",
            "name": "x",
            "version": "1.0.0",
            "mcp_servers": { "s": { "command": [] } }
        })
        .to_string();
        assert!(PluginManifest::parse(&empty_json).is_err());
    }

    #[test]
    fn hook_subscription_defaults() -> anyhow::Result<()> {
        let subscription: HookSubscription =
            serde_json::from_value(json!({ "event": "before_tool" }))?;
        assert_eq!(subscription.event, HookEvent::BeforeTool);
        assert_eq!(subscription.kinds, Vec::new());
        assert!(!subscription.critical);
        assert_eq!(subscription.priority, 0);
        assert_eq!(subscription.timeout_ms, default_hook_timeout_ms());

        let critical: HookSubscription = serde_json::from_value(json!({
            "event": "on_stimulus",
            "kinds": ["presence.observation", "node.event"],
            "critical": true,
            "priority": 100,
            "timeout_ms": 15000
        }))?;
        assert_eq!(
            critical.kinds,
            vec![StimulusKind::PresenceObservation, StimulusKind::NodeEvent]
        );
        assert!(critical.critical);
        assert_eq!(critical.priority, 100);
        assert_eq!(critical.timeout_ms, 15_000);
        Ok(())
    }

    #[test]
    fn hook_events_use_snake_case() -> anyhow::Result<()> {
        assert_eq!(
            serde_json::to_value(HookEvent::OnHistoryErased)?,
            json!("on_history_erased")
        );
        assert_eq!(
            serde_json::to_value(HookEvent::OnCompanionDeleted)?,
            json!("on_companion_deleted")
        );
        Ok(())
    }

    #[test]
    fn descriptor_roundtrips_and_defaults_stores_conversation_data() -> anyhow::Result<()> {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("ene.approval"),
            LocalizedText::Plain("操作の確認と監査".to_owned()),
            "1.0.0",
            LocalizedText::Plain("tools を見守ります".to_owned()),
        );
        descriptor.hooks.push(HookSubscription {
            event: HookEvent::BeforeTool,
            kinds: Vec::new(),
            critical: true,
            priority: 100,
            timeout_ms: 15_000,
        });
        descriptor
            .action_sets
            .insert("audit.v1".to_owned(), vec!["audit.list".to_owned()]);
        descriptor
            .capabilities
            .push(PluginCapability::ModelLifecycle);

        let value = serde_json::to_value(&descriptor)?;
        assert_eq!(value["abi"], json!(PLUGIN_ABI_VERSION));
        let decoded: PluginDescriptor = serde_json::from_value(value)?;
        assert_eq!(decoded, descriptor);

        let minimal: PluginDescriptor = serde_json::from_value(json!({
            "abi": 1,
            "id": "ene.x",
            "name": "x",
            "version": "1.0.0",
            "description": "x"
        }))?;
        assert!(minimal.stores_conversation_data);
        assert!(!minimal.stimulus_sources);
        assert_eq!(minimal.hooks, Vec::new());
        Ok(())
    }

    #[test]
    fn data_class_defaults_to_conversation() -> anyhow::Result<()> {
        assert_eq!(
            serde_json::from_value::<DataClass>(json!("conversation"))?,
            DataClass::Conversation
        );
        assert_eq!(DataClass::default(), DataClass::Conversation);
        assert_eq!(
            serde_json::to_value(DataClass::Settings)?,
            json!("settings")
        );
        Ok(())
    }
}
