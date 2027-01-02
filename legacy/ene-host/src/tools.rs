//! The tools a turn or a work run offers its model: one table of what the model
//! reads and what runs, so a tool's definition and its implementation never
//! have to be joined by name.
//!
//! A tool's arguments are a type, and one place reads them: [`Toolset::call`]
//! parses a call and has its caller checked before anything runs.

use crate::{
    actor::{Actor, Host},
    agent::ToolOutput,
    approval::Operation,
    chat::Dialogue,
    error::{denied, invalid, missing},
};
use anyhow::Result;
use ene_rpc as w;
use ene_workspace::tools::schema;
use futures_util::future::BoxFuture;
use rig_core::{
    completion::ToolDefinition,
    message::{ToolCall, ToolName},
};
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use std::sync::Arc;

/// The longest tool name a provider accepts.
const MAX_WIRE_NAME: usize = 64;

/// Who calls a tool: the turn that speaks, or a work run.
#[derive(Clone)]
pub(crate) enum Caller {
    Dialogue(Arc<Dialogue>),
    Work(Operation),
}

impl Caller {
    pub(crate) fn companion(&self) -> &str {
        match self {
            Self::Dialogue(dialogue) => &dialogue.companion,
            Self::Work(operation) => &operation.companion,
        }
    }

    /// What an approval of a call is bound to: the turn that speaks, or the run.
    pub(crate) fn operation(&self) -> Operation {
        match self {
            Self::Dialogue(dialogue) => Operation::turn(
                &dialogue.companion,
                &dialogue.turn,
                dialogue.direct().unwrap_or_default(),
                dialogue.cancel.clone(),
            ),
            Self::Work(operation) => operation.clone(),
        }
    }

    /// Refuses a turn that was superseded or lost its group, and a run that
    /// ended. `acts` says whether the call does something, so a call that only
    /// reads never claims an utterance another companion may answer.
    pub(crate) async fn check(&self, actor: &mut Actor, acts: bool) -> Result<()> {
        match self {
            Self::Dialogue(dialogue) => crate::chat::check_tool(actor, dialogue, acts).await,
            Self::Work(operation) => {
                if operation.cancel.is_cancelled() {
                    return Err(denied("work cancelled"));
                }
                if !actor.touch_work(&operation.scope) {
                    return Err(denied("work run no longer active"));
                }
                Ok(())
            }
        }
    }

    /// The turn that speaks, which only a dialogue's own tools see.
    pub(crate) fn dialogue(&self) -> Result<&Arc<Dialogue>> {
        match self {
            Self::Dialogue(dialogue) => Ok(dialogue),
            Self::Work(_) => Err(missing("tool not available")),
        }
    }
}

/// The arguments of one of the host's own tools. Its schema, with the doc
/// comments of the fields, is what the model reads.
///
/// Providers refuse a schema whose top offers alternatives, so a tool of several
/// actions is one struct that names the action, not an enum of them: what only
/// some actions need is an `Option`, and [`crate::error::required`] refuses a call
/// that leaves it out.
pub(crate) trait Arguments: DeserializeOwned + JsonSchema + Send + 'static {
    /// Whether a call with these arguments does something. One that only reads
    /// never claims an utterance another companion may answer.
    fn acts(&self) -> bool {
        true
    }
}

/// What a tool declared outside this code takes. Nothing of it says whether the
/// call only reads, so every call acts.
impl Arguments for Map<String, Value> {}

/// One tool of the table: what the model reads, and what runs a call of it.
pub(crate) struct Tool {
    definition: ToolDefinition,
    run: Box<Run>,
}

type Run = dyn Fn(Host, Caller, Value) -> BoxFuture<'static, Result<ToolOutput>> + Send + Sync;

impl Tool {
    /// A tool whose whole body is one actor turn: its caller is checked in that
    /// same turn, so nothing changes between the check and the work.
    pub(crate) fn turn<A: Arguments>(
        name: &str,
        description: &str,
        run: impl AsyncFn(&mut Actor, Caller, A) -> Result<String> + Clone + Send + Sync + 'static,
    ) -> Result<Self> {
        Ok(Self {
            definition: definition(name, description, schema::<A>())?,
            run: Box::new(move |host, caller, arguments| {
                let run = run.clone();
                Box::pin(async move {
                    let arguments: A = parse(arguments)?;
                    let text = host
                        .call(async move |actor| {
                            caller.check(actor, arguments.acts()).await?;
                            run(actor, caller, arguments).await
                        })
                        .await?;
                    Ok(text.into())
                })
            }),
        })
    }

    /// A tool whose body works off the actor: its caller is checked in an actor
    /// turn before the body starts, and an approval checks it again at the
    /// commit.
    pub(crate) fn off<A: Arguments, Run: Future<Output = Result<ToolOutput>> + Send>(
        name: &str,
        description: &str,
        run: impl Fn(Host, Caller, A) -> Run + Clone + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::checked(name, description, schema::<A>(), run)
    }

    /// A tool that works off the actor and whose schema comes from outside its
    /// code: a device's capability, an MCP server's tool, or the workspace's
    /// table.
    pub(crate) fn external<Run: Future<Output = Result<ToolOutput>> + Send>(
        name: &str,
        description: &str,
        schema: Value,
        run: impl Fn(Host, Caller, Map<String, Value>) -> Run + Clone + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::checked(name, description, schema, run)
    }

    fn checked<A: Arguments, Run: Future<Output = Result<ToolOutput>> + Send>(
        name: &str,
        description: &str,
        schema: Value,
        run: impl Fn(Host, Caller, A) -> Run + Clone + Send + Sync + 'static,
    ) -> Result<Self> {
        Ok(Self {
            definition: definition(name, description, schema)?,
            run: Box::new(move |host, caller, arguments| {
                let run = run.clone();
                Box::pin(async move {
                    let arguments: A = parse(arguments)?;
                    let (checked, acts) = (caller.clone(), arguments.acts());
                    host.call(async move |actor| checked.check(actor, acts).await)
                        .await?;
                    run(host, caller, arguments).await
                })
            }),
        })
    }
}

fn definition(name: &str, description: &str, schema: Value) -> Result<ToolDefinition> {
    Ok(ToolDefinition::new(
        ToolName::new(name)?,
        description.to_owned(),
        schema,
    ))
}

/// A call's arguments, as its tool declared them. A call the tool cannot read is
/// refused without quoting what the model sent.
fn parse<A: DeserializeOwned>(arguments: Value) -> Result<A> {
    serde_json::from_value(arguments)
        .map_err(|_| invalid("arguments do not match the tool's schema"))
}

/// The tools of one turn or run, in the order the model is offered them.
#[derive(Default)]
pub(crate) struct Toolset(Vec<Tool>);

impl Toolset {
    /// Adds a tool, refusing a name already taken: what a name runs must not
    /// change under the model that calls it.
    pub(crate) fn push(&mut self, tool: Tool) {
        if self.find(&tool.definition.name).is_some() {
            tracing::warn!(
                tool = tool.definition.name.as_str(),
                "refused a tool whose name is already taken"
            );
            return;
        }
        self.0.push(tool);
    }

    pub(crate) fn extend(&mut self, tools: impl IntoIterator<Item = Tool>) {
        for tool in tools {
            self.push(tool);
        }
    }

    pub(crate) fn definitions(&self) -> Vec<ToolDefinition> {
        self.0.iter().map(|tool| tool.definition.clone()).collect()
    }

    fn find(&self, name: &ToolName) -> Option<&Tool> {
        self.0.iter().find(|tool| tool.definition.name == *name)
    }

    /// The one path of a call: the arguments are read here, the caller is
    /// checked once, and the tool runs.
    pub(crate) async fn call(
        &self,
        host: &Host,
        caller: &Caller,
        call: &ToolCall,
    ) -> Result<ToolOutput> {
        let tool = self
            .find(&call.function.name)
            .ok_or_else(|| missing("tool not available"))?;
        let arguments = Value::Object(call.function.arguments.clone());
        (tool.run)(host.clone(), caller.clone(), arguments).await
    }
}

/// A tool's name as providers accept it: the parts joined by `__`, other
/// characters replaced by `_`. A name this changed or cut ends in a digest of the
/// original, so two names never collapse into one.
pub(crate) fn wire_name(parts: &[&str]) -> String {
    let joined = parts.join("__");
    let sanitised: String = joined
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    if sanitised == joined && sanitised.len() <= MAX_WIRE_NAME {
        return sanitised;
    }
    let digest = hex::encode(Sha256::digest(joined.as_bytes()));
    let kept = sanitised.len().min(MAX_WIRE_NAME - 9);
    format!("{}_{}", &sanitised[..kept], &digest[..8])
}

/// One tool per capability the companion's active device offers. A tool keeps
/// only the name and resolves it when called, so a changed device is met as it is.
pub(crate) async fn devices(
    host: &Host,
    companion: &str,
    dialogue_only: bool,
) -> Result<Vec<Tool>> {
    let target = companion.to_owned();
    host.call(async move |actor| {
        let Some(active) = actor.activations.get(target.as_str()) else {
            return Ok(Vec::new());
        };
        let Some(device) = actor.devices.get(active.device_id.as_str()) else {
            return Ok(Vec::new());
        };
        device
            .callable()
            .filter(|capability| !dialogue_only || capability.dialogue)
            .map(device_tool)
            .collect()
    })
    .await
}

fn device_tool(capability: &w::Capability) -> Result<Tool> {
    let mut description = capability.description.clone();
    if !capability.presets.is_empty() {
        description.push_str(" Presets: ");
        description.push_str(&capability.presets.join(", "));
    }
    let name = capability.name.clone();
    Tool::external(
        &wire_name(&["device", &name]),
        &description,
        serde_json::from_str(&capability.schema_json)?,
        move |host, caller, arguments| {
            let name = name.clone();
            async move { host.run_device(&caller.operation(), name, arguments).await }
        },
    )
}

pub(crate) fn skill() -> Result<Tool> {
    Tool::turn::<crate::skills::SkillCall>(
        "skill",
        "List reusable skills, read one, or record a proven procedure",
        async move |actor, caller, call| {
            crate::skills::skill(actor, caller.companion(), call).await
        },
    )
}

pub(crate) fn memory_search() -> Result<Tool> {
    Tool::off::<MemorySearchCall, _>(
        "memory_search",
        "Search the companion's memories for facts relevant to this turn or this work",
        |host, caller, call| async move {
            let query = w::MemoryQuery {
                companion_id: caller.companion().to_owned(),
                query: call.query,
                limit: call.limit.unwrap_or(10),
                ..Default::default()
            };
            let memories = crate::memory::search(&host, query).await?;
            Ok(serde_json::to_string(&memories)?.into())
        },
    )
}

/// What the `memory_search` tool asks for.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct MemorySearchCall {
    /// What to look for.
    query: String,
    /// How many memories to answer with, ten when left out.
    limit: Option<u32>,
}

impl Arguments for MemorySearchCall {
    fn acts(&self) -> bool {
        false
    }
}

pub(crate) fn progress() -> Result<Tool> {
    Tool::turn::<ProgressCall>(
        "progress",
        "Report useful progress or a question to the companion",
        async move |actor, caller, call| {
            let source = caller.operation();
            let text = ene_core::text::truncate(&call.text, 2000).to_owned();
            crate::inbox::push(
                &mut *actor.db.acquire().await?,
                &source.companion,
                source.scope.id(),
                &ene_core::event::Event::WorkProgress { text },
            )
            .await?;
            Ok("Progress recorded.".into())
        },
    )
}

/// What the `progress` tool reports.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ProgressCall {
    /// What to tell the companion, in a sentence or two.
    text: String,
}

impl Arguments for ProgressCall {}

/// Watching the device's windows. A watch sends their titles to the model, so it
/// is approved like every other call on the device it is bound to.
pub(crate) fn watch() -> Result<Tool> {
    Tool::off::<crate::device::perception::WatchCall, _>(
        "watch",
        "Watch for a window becoming active, losing focus, or changing title, and report it as soon as it matches.",
        |host, caller, call| async move { host.set_watch(&caller.operation(), call).await },
    )
}

pub(crate) fn mind_read() -> Result<Tool> {
    Tool::turn::<MindRead>(
        "mind_read",
        "Read the companion's current mind state: emotion, relationship, tendencies and interests",
        async move |actor, caller, _| {
            let mind = crate::memory::mind(actor, caller.companion()).await?;
            Ok(serde_json::to_string(&mind)?)
        },
    )
}

/// What the `mind_read` tool takes: nothing at all.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct MindRead {}

impl Arguments for MindRead {
    fn acts(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        device::perception::{Watch, Watches},
        testing::{TestHost, activate, connect, refusal},
    };
    use serde_json::json;

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall::from_wire(
            "call".to_owned(),
            rig_core::message::ToolFunction::new(
                ToolName::new(name).expect("a tool name"),
                arguments,
            ),
        )
    }

    fn capability(name: &str) -> w::Capability {
        w::Capability {
            name: name.into(),
            schema_json: r#"{"type":"object"}"#.into(),
            read_only: true,
            ..Default::default()
        }
    }

    /// A run that has ended.
    fn ended_run(host: &Host) -> Caller {
        let operation = Operation::run("ene", "gone", String::new(), host.shutdown.child_token());
        operation.cancel.cancel();
        Caller::Work(operation)
    }

    /// `desk` connected to the companion, granting what it offers before the
    /// person changes anything.
    async fn connected(host: &Host, capabilities: Vec<w::Capability>) -> Result<()> {
        let grants: Vec<String> = capabilities
            .iter()
            .map(|capability| capability.name.clone())
            .collect();
        host.call(async move |actor| {
            actor.grants.names = grants;
            let (_, inbox) = connect(actor, "desk", capabilities).await?;
            drop(inbox);
            activate(actor, "ene", "desk").await
        })
        .await?;
        Ok(())
    }

    /// A work run that has not ended, which this test answers itself.
    async fn live(host: &Host) -> Result<Caller> {
        let operation = host
            .call(async move |actor| Ok(actor.test_run("ene")))
            .await?;
        Ok(Caller::Work(operation))
    }

    /// The window watches kept for the companion.
    async fn watches(host: &Host) -> Result<Vec<Watch>> {
        host.call(async move |actor| {
            let mut db = actor.db.acquire().await?;
            let kept: Option<Watches> = crate::store::get(&mut db, "ene").await?;
            Ok(kept.unwrap_or_default().0)
        })
        .await
    }

    /// A tool's name on the wire is its parts joined by `__`; a name that
    /// sanitising changed or cut ends in a digest of the original, so two names
    /// never collapse into one.
    #[test]
    fn a_wire_name_is_its_parts_and_marked_when_it_had_to_change() {
        assert_eq!(wire_name(&["work"]), "work");
        assert_eq!(wire_name(&["work", "start"]), "work__start");
        assert_eq!(
            wire_name(&["device", "body_look_at"]),
            "device__body_look_at"
        );
        let dotted = wire_name(&["device", "body.look_at"]);
        assert!(dotted.starts_with("device__body_look_at_"), "{dotted}");
        assert!(dotted.len() <= MAX_WIRE_NAME);
        assert_ne!(dotted, wire_name(&["device", "body/look_at"]));
        let long = wire_name(&["mcp", &"x".repeat(200), "tool"]);
        assert_eq!(long.len(), MAX_WIRE_NAME);
        assert_ne!(long, wire_name(&["mcp", &"y".repeat(200), "tool"]));
    }

    /// A name already taken is refused, never silently replaced: the model calls
    /// a tool by its name, and what that name runs must not change under it.
    #[test]
    fn a_duplicate_name_is_refused() -> Result<()> {
        let tool = |description: &'static str| {
            Tool::off::<MindRead, _>("only", description, async |_, _, _| {
                Ok(ToolOutput::from("ran".to_owned()))
            })
        };
        let mut tools = Toolset::default();
        tools.push(tool("the first")?);
        tools.push(tool("the second")?);
        let definitions = tools.definitions();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].description, "the first");
        Ok(())
    }

    /// A call the tool cannot read is refused before anything runs, and without
    /// quoting what the model sent.
    #[tokio::test]
    async fn unreadable_arguments_are_refused_without_quoting_them() -> Result<()> {
        let host = TestHost::new().await?;
        let caller = live(&host).await?;
        let mut tools = Toolset::default();
        tools.push(progress()?);
        let call = call("progress", json!({"text": 7}));
        assert_eq!(
            refusal(tools.call(&host, &caller, &call).await),
            "arguments do not match the tool's schema"
        );
        Ok(())
    }

    /// A run that ended runs none of its tools: not a skill, not a device
    /// capability, not a step of the work folder, not the mind, not a report and
    /// not a memory search.
    #[tokio::test]
    async fn a_work_call_after_its_run_ended_is_refused() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let host = TestHost::new().await?;
        connected(&host, vec![capability("eye.screen")]).await?;
        let caller = ended_run(&host);
        let mut tools = Toolset::default();
        tools.push(skill()?);
        tools.push(mind_read()?);
        tools.push(progress()?);
        tools.push(memory_search()?);
        tools.extend(devices(&host, "ene", false).await?);
        tools.extend(crate::workspace::Workspace::open(folder.path())?.tools()?);
        for (name, arguments) in [
            ("skill", json!({"action": "list"})),
            ("mind_read", json!({})),
            ("progress", json!({"text": "still here"})),
            ("memory_search", json!({"query": "notes"})),
            (&wire_name(&["device", "eye.screen"]), json!({})),
            ("read", json!({"path": "notes.md"})),
        ] {
            assert_eq!(
                refusal(tools.call(&host, &caller, &call(name, arguments)).await),
                "work cancelled",
                "{name}"
            );
        }
        // A name no tool of this set has runs nothing either.
        let nothing = call("nothing", json!({}));
        assert_eq!(
            refusal(tools.call(&host, &caller, &nothing).await),
            "tool not available"
        );
        Ok(())
    }

    /// The dialogue is offered its device's dialogue capabilities alone, and a
    /// capability it is not offered cannot be called by its name.
    #[tokio::test]
    async fn a_capability_the_dialogue_may_not_call_is_not_offered() -> Result<()> {
        let host = TestHost::new().await?;
        let gesture = w::Capability {
            dialogue: true,
            ..capability("body.motion")
        };
        let offered = vec![gesture, capability("eye.screen")];
        connected(&host, offered).await?;
        let mut only_dialogue = Toolset::default();
        only_dialogue.extend(devices(&host, "ene", true).await?);
        let named: Vec<String> = only_dialogue
            .definitions()
            .into_iter()
            .map(|definition| definition.name.as_str().to_owned())
            .collect();
        assert_eq!(named, [wire_name(&["device", "body.motion"])]);
        // A work run is offered both, as the dialogue never was.
        let mut all = Toolset::default();
        all.extend(devices(&host, "ene", false).await?);
        assert_eq!(all.definitions().len(), 2);
        // The dialogue cannot call what it is not offered.
        let caller = live(&host).await?;
        let screen = wire_name(&["device", "eye.screen"]);
        let call = call(&screen, json!({}));
        assert_eq!(
            refusal(only_dialogue.call(&host, &caller, &call).await),
            "tool not available"
        );
        Ok(())
    }

    /// A watch sends what the device sees to the model, so it is approved like
    /// any other call: a saved deny refuses it and stores nothing, and without a
    /// rule it runs without a card, since it changes nothing.
    #[tokio::test]
    async fn a_saved_deny_refuses_a_watch_and_without_one_it_runs() -> Result<()> {
        let host = TestHost::new().await?;
        let reported = w::Capability {
            sense: true,
            ..capability("eye.sense")
        };
        connected(&host, vec![reported]).await?;
        let caller = live(&host).await?;
        let mut tools = Toolset::default();
        tools.push(watch()?);
        let asked = |target: &str| {
            json!({
                "target_pattern": target,
                "match_kind": "title",
                "notify_on": "focus",
                "enabled": true
            })
        };
        let recorded = tools
            .call(&host, &caller, &call("watch", asked("Mail")))
            .await?;
        assert_eq!(recorded.text, "Watch recorded.");
        assert_eq!(watches(&host).await?.len(), 1, "the watch is kept");
        // A saved rule reaches the watch, which it could not when the tool built
        // no intent of its own.
        host.rule(w::RuleEffect::Deny, "watch").await?;
        let calendar = call("watch", asked("Calendar"));
        assert_eq!(
            refusal(tools.call(&host, &caller, &calendar).await),
            "operation prohibited"
        );
        assert_eq!(
            watches(&host).await?.len(),
            1,
            "the refused watch is not stored"
        );
        Ok(())
    }
}
