//! The tools a turn or a work run offers its model: one table of what the model
//! reads and what runs, so a tool's definition and its implementation never
//! have to be joined by name.

use crate::{
    actor::{Actor, Host},
    approval::Operation,
    chat::Dialogue,
    error::{denied, missing},
    model::ToolOutput,
};
use anyhow::Result;
use ene_rpc as w;
use futures_util::future::BoxFuture;
use rig_core::{
    completion::ToolDefinition,
    message::{ToolCall, ToolName},
};
use serde_json::{Map, Value};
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
            Self::Dialogue(dialogue) => Operation {
                companion: dialogue.companion.clone(),
                run: dialogue.turn.clone(),
                brief: dialogue.direct().unwrap_or_default().to_owned(),
                cancel: dialogue.cancel.clone(),
            },
            Self::Work(operation) => operation.clone(),
        }
    }

    /// Whether this caller may still act: a turn that was superseded or lost its
    /// group cannot, and neither can a run that has ended.
    pub(crate) async fn check(&self, actor: &mut Actor, claim: bool) -> Result<()> {
        match self {
            Self::Dialogue(dialogue) => crate::chat::check_tool(actor, dialogue, claim).await,
            Self::Work(operation) => {
                if operation.cancel.is_cancelled() {
                    return Err(denied("work cancelled"));
                }
                if !actor.touch_work(&operation.run) {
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

/// What one tool runs with, given the host, the caller and the arguments.
type Run = dyn Fn(Host, Caller, Map<String, Value>) -> BoxFuture<'static, Result<ToolOutput>>
    + Send
    + Sync;

/// What a tool's body does in one actor turn: the text the model reads.
type Body = dyn for<'a> Fn(&'a mut Actor, Caller, Map<String, Value>) -> BoxFuture<'a, Result<String>>
    + Send
    + Sync;

/// One tool: what the model reads and what runs.
pub(crate) struct Tool {
    definition: ToolDefinition,
    run: Box<Run>,
}

impl Tool {
    pub(crate) fn new(
        name: &str,
        description: &str,
        schema: Value,
        run: impl Fn(Host, Caller, Map<String, Value>) -> BoxFuture<'static, Result<ToolOutput>>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self> {
        Ok(Self {
            definition: ToolDefinition::new(ToolName::new(name)?, description.to_owned(), schema),
            run: Box::new(run),
        })
    }

    fn name(&self) -> &ToolName {
        &self.definition.name
    }
}

/// A tool whose whole body is one actor turn, answering the text the model
/// reads.
///
/// The turn or run that calls it is known to still be able to act before the
/// body runs, in the same actor turn, so no tool of this kind can be left out of
/// that check. A tool that claims the utterance calls `Caller::check` itself.
pub(crate) fn actor_tool(
    name: &str,
    description: &str,
    schema: Value,
    run: impl for<'a> Fn(&'a mut Actor, Caller, Map<String, Value>) -> BoxFuture<'a, Result<String>>
    + Send
    + Sync
    + 'static,
) -> Result<Tool> {
    let run: Arc<Body> = Arc::new(run);
    Tool::new(name, description, schema, move |host, caller, args| {
        let run = run.clone();
        Box::pin(async move {
            let asked = caller.clone();
            let text = host
                .call(move |actor| {
                    Box::pin(async move {
                        asked.check(actor, false).await?;
                        run(actor, asked, args).await
                    })
                })
                .await?;
            Ok(ToolOutput::from(text))
        })
    })
}

/// The tools of one turn or run, in the order the model is offered them.
pub(crate) struct Toolset(Vec<Tool>);

impl Toolset {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    /// Adds a tool. A name already taken is refused rather than silently
    /// replaced: the model calls a tool by its name, and an approval is bound to
    /// what that name ran.
    pub(crate) fn push(&mut self, tool: Tool) {
        if self.0.iter().any(|seen| seen.name() == tool.name()) {
            tracing::warn!(
                tool = tool.name().as_str(),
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

    /// Runs the call the model made. A name no tool of this set has runs
    /// nothing.
    pub(crate) async fn call(
        &self,
        host: &Host,
        caller: &Caller,
        call: ToolCall,
    ) -> Result<ToolOutput> {
        let tool = self
            .0
            .iter()
            .find(|tool| *tool.name() == call.function.name)
            .ok_or_else(|| missing("tool not available"))?;
        (tool.run)(host.clone(), caller.clone(), call.function.arguments).await
    }
}

/// The one spelling of a tool's name on the wire: the parts joined by `__`,
/// with every character outside `[A-Za-z0-9_-]` replaced by `_`.
///
/// A name that sanitising changed, or one longer than a provider accepts, is cut
/// and ends in `_` and the first eight hex digits of the SHA-256 of the original
/// parts, so two names never collapse into one.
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
    use sha2::{Digest as _, Sha256};
    let digest = hex::encode(Sha256::digest(joined.as_bytes()));
    let kept = sanitised.len().min(MAX_WIRE_NAME - 9);
    format!("{}_{}", &sanitised[..kept], &digest[..8])
}

fn text<'a>(args: &'a Map<String, Value>, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// One tool per capability the companion's active device offers: the ones a
/// dialogue may call when `dialogue_only` is set, and every callable capability
/// of a work run otherwise.
///
/// The tool holds the capability's name and resolves it again when it is called,
/// so a device that changed underneath is answered as it is now.
pub(crate) async fn devices(
    host: &Host,
    companion: &str,
    dialogue_only: bool,
) -> Result<Vec<Tool>> {
    let target = companion.to_owned();
    let capabilities = host
        .call(move |actor| {
            Box::pin(async move {
                Ok::<Vec<w::Capability>, anyhow::Error>(
                    actor
                        .activations
                        .get(target.as_str())
                        .and_then(|active| actor.devices.get(active.device_id.as_str()))
                        .map_or_else(Vec::new, |device| {
                            device
                                .callable()
                                .filter(|capability| !dialogue_only || capability.dialogue)
                                .cloned()
                                .collect()
                        }),
                )
            })
        })
        .await?;
    capabilities.iter().map(device_tool).collect()
}

fn device_tool(capability: &w::Capability) -> Result<Tool> {
    let mut description = capability.description.clone();
    if !capability.presets.is_empty() {
        description.push_str(" Presets: ");
        description.push_str(&capability.presets.join(", "));
    }
    let name = Arc::new(capability.name.clone());
    Tool::new(
        &wire_name(&["device", name.as_str()]),
        &description,
        serde_json::from_str(&capability.schema_json)?,
        move |host, caller, args| {
            let capability = name.clone();
            Box::pin(async move {
                let operation = caller.operation();
                let asked = caller.clone();
                let action = host
                    .call(move |actor| {
                        Box::pin(async move {
                            let action = crate::device::prepare_device(
                                actor,
                                asked.companion(),
                                capability.as_str(),
                                args,
                            )?;
                            // The call is offered only after the turn or run
                            // that makes it is known to still be able to act.
                            asked.check(actor, true).await?;
                            Ok(action)
                        })
                    })
                    .await?;
                let response = host.run_device(&operation, action).await?;
                Ok(ToolOutput {
                    text: response.result_json,
                    frame: response.frame.into_option(),
                })
            })
        },
    )
}

/// Listing, reading and recording a proven procedure, which both the dialogue
/// and a work run may do.
pub(crate) fn skill() -> Result<Tool> {
    actor_tool(
        "skill",
        "List reusable skills, read one, or record a proven procedure",
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {"enum": ["list", "get", "save"]},
                "name": {"type": "string"},
                "overview": {"type": "string"},
                "instructions": {"type": "string"}
            },
            "required": ["action"],
            "additionalProperties": false
        }),
        |actor, caller, args| {
            Box::pin(async move {
                // Only recording a skill changes anything, so only that claims
                // the utterance.
                if text(&args, "action") == "save" {
                    caller.check(actor, true).await?;
                }
                let companion = caller.companion().to_owned();
                crate::skills::skill(actor, &companion, &args).await
            })
        },
    )
}

/// The one way to search memories, for the turn that speaks and for a run.
pub(crate) fn memory_search() -> Result<Tool> {
    Tool::new(
        "memory_search",
        "Search the companion's memories for facts relevant to this turn or this work",
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 20}
            },
            "required": ["query"],
            "additionalProperties": false
        }),
        |host, caller, args| {
            Box::pin(async move {
                let cancel = caller.operation().cancel;
                let query = w::MemoryQuery {
                    companion_id: caller.companion().to_owned(),
                    query: text(&args, "query").to_owned(),
                    limit: args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .and_then(|limit| u32::try_from(limit).ok())
                        .unwrap_or(10),
                    ..Default::default()
                };
                let asked = caller.clone();
                host.call(move |actor| Box::pin(async move { asked.check(actor, true).await }))
                    .await?;
                let memories = host.search_memories(query, &cancel).await?;
                Ok(serde_json::to_string(&memories)?.into())
            })
        },
    )
}

/// Reporting progress on a work run.
pub(crate) fn progress() -> Result<Tool> {
    actor_tool(
        "progress",
        "Report useful progress or a question to the companion",
        serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
        |actor, caller, args| {
            Box::pin(async move {
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| crate::error::invalid("progress text required"))?;
                let text = crate::model::truncate(text, 2000).to_owned();
                actor.conversations.report(
                    caller.companion().to_owned(),
                    format!("[Work progress] {text}"),
                );
                Ok("Progress recorded.".into())
            })
        },
    )
}

/// Watching the device's own perception for a window, which a run has only
/// while its device has a granted sense.
///
/// A watch sends the device's window titles to the model, so it is approved like
/// every other call: a saved rule may ask or deny it, the plugins see it, and it
/// is audited. It is bound to the companion's active device as `device/{id}`, so
/// the watch belongs to the activation it was approved for.
pub(crate) fn watch() -> Result<Tool> {
    Tool::new(
        "watch",
        "Watch for a window becoming active, losing focus, or changing title, and report it as soon as it matches.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "target_pattern":{"type":"string","description":"A substring or regular expression matched against the window title or app id."},
                "match_kind":{"type":"string","enum":["title","app_id"]},
                "notify_on":{"type":"string","enum":["focus","blur","title_change"]},
                "enabled":{"type":"boolean"}
            },
            "required":["target_pattern","match_kind","notify_on","enabled"],
            "additionalProperties":false
        }),
        |host, caller, args| {
            Box::pin(async move {
                // Read before a card is raised, so a call the tool cannot parse
                // is refused without asking anyone.
                let rule: crate::device::perception::Watch =
                    serde_json::from_value(Value::Object(args.clone()))?;
                let operation = caller.operation();
                let companion = caller.companion().to_owned();
                let asked = caller.clone();
                let intent = {
                    let (companion, arguments) = (companion.clone(), args.clone());
                    host.call(move |actor| {
                        Box::pin(async move {
                            crate::device::prepare_watch(actor, &companion, arguments)
                        })
                    })
                    .await?
                };
                let recorded = crate::approval::guarded(
                    &host,
                    &operation,
                    intent,
                    move |actor| {
                        Box::pin(async move {
                            asked.check(actor, false).await?;
                            // The device may have lost its sense, or moved,
                            // since the run began; the watches belong to the
                            // device it is on now, and the approval was bound to
                            // that one.
                            if !crate::device::senses(actor, &companion) {
                                return Err(denied("the device has no sense to watch with"));
                            }
                            crate::device::perception::watch(actor, &companion, &rule).await
                        })
                    },
                    |()| async { Ok("Watch recorded.".to_owned()) },
                )
                .await?;
                Ok(ToolOutput::from(recorded))
            })
        },
    )
}

/// Reading the companion's mind, which a run may do and never writes.
pub(crate) fn mind_read() -> Result<Tool> {
    actor_tool(
        "mind_read",
        "Read the companion's current mind state: emotion, relationship, tendencies and interests",
        serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
        |actor, caller, _args| {
            Box::pin(async move {
                let companion = caller.companion().to_owned();
                Ok(serde_json::to_string(
                    &crate::memory::mind(actor, &companion).await?,
                )?)
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::Actor;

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

    /// A run that has ended, with a device that still offers a capability.
    async fn ended_run(host: &Host) -> Result<(Operation, Caller)> {
        let operation = Operation {
            companion: "ene".into(),
            run: "gone".into(),
            brief: String::new(),
            cancel: host.shutdown.child_token(),
        };
        operation.cancel.cancel();
        Ok((operation.clone(), Caller::Work(operation)))
    }

    async fn device(host: &Host) -> Result<()> {
        host.call(|actor| {
            Box::pin(async move {
                let (_, inbox) =
                    crate::device::connect(actor, "desk", vec![capability("eye.screen")]).await?;
                crate::device::activate(
                    actor,
                    w::ActivationRequest {
                        companion_id: "ene".into(),
                        device_id: "desk".into(),
                        ..Default::default()
                    },
                )
                .await?;
                drop(inbox);
                Ok(())
            })
        })
        .await
    }

    /// A device that reports by itself, with the sense it watches with granted,
    /// which is what a watch runs on.
    async fn watching(host: &Host) -> Result<()> {
        let reported = w::Capability {
            sense: true,
            ..capability("eye.sense")
        };
        host.call(move |actor| {
            Box::pin(async move {
                actor.device_grants = vec!["eye.sense".into()];
                let (_, inbox) = crate::device::connect(actor, "desk", vec![reported]).await?;
                crate::device::activate(
                    actor,
                    w::ActivationRequest {
                        companion_id: "ene".into(),
                        device_id: "desk".into(),
                        ..Default::default()
                    },
                )
                .await?;
                drop(inbox);
                Ok(())
            })
        })
        .await
    }

    /// A work run that has not ended, which this test answers itself.
    async fn live(host: &Host) -> Result<Caller> {
        let operation = host
            .call(|actor| Box::pin(async move { Ok(actor.test_run("ene")) }))
            .await?;
        Ok(Caller::Work(operation))
    }

    /// The window watches kept for the companion.
    async fn watches(host: &Host) -> Result<Vec<crate::device::perception::Watch>> {
        host.call(|actor| {
            Box::pin(async move {
                let mut db = actor.db.acquire().await?;
                Ok::<_, anyhow::Error>(
                    crate::store::get(&mut db, "watch", "ene")
                        .await?
                        .unwrap_or_default(),
                )
            })
        })
        .await
    }

    /// A plain name is its parts joined by `__`.
    #[test]
    fn a_plain_wire_name_is_its_parts_joined() {
        assert_eq!(wire_name(&["work"]), "work");
        assert_eq!(wire_name(&["work", "start"]), "work__start");
        assert_eq!(
            wire_name(&["device", "body_look_at"]),
            "device__body_look_at"
        );
    }

    /// A name sanitising changed keeps its readable spelling and names the
    /// original it came from, so it never collides with the sanitised one.
    #[test]
    fn a_sanitised_wire_name_is_marked() {
        let dotted = wire_name(&["device", "body.look_at"]);
        assert!(dotted.starts_with("device__body_look_at_"), "{dotted}");
        assert!(dotted.len() <= MAX_WIRE_NAME);
        assert_ne!(dotted, wire_name(&["device", "body_look_at"]));
    }

    /// Two names that sanitise to the same string are still told apart.
    #[test]
    fn two_names_that_sanitise_alike_differ() {
        assert_ne!(
            wire_name(&["device", "body.look_at"]),
            wire_name(&["device", "body/look_at"])
        );
    }

    /// A name longer than a provider accepts is cut, and still distinct.
    #[test]
    fn an_over_long_wire_name_is_cut_and_marked() {
        let long = "x".repeat(200);
        let named = wire_name(&["mcp", &long, "tool"]);
        assert_eq!(named.len(), MAX_WIRE_NAME);
        assert!(
            named.starts_with(&format!("mcp__{}", "x".repeat(50))),
            "{named}"
        );
        assert!(named.ends_with(|c: char| c.is_ascii_hexdigit()));
        assert_ne!(named, wire_name(&["mcp", &"y".repeat(200), "tool"]));
    }

    /// A name already taken is refused, never silently replaced: the model calls
    /// a tool by its name, and what that name runs must not change under it.
    #[test]
    fn a_duplicate_name_is_refused() -> Result<()> {
        let tool = |description: &'static str| {
            Tool::new("only", description, serde_json::json!({}), |_, _, _| {
                Box::pin(async { Ok(ToolOutput::from("ran".to_owned())) })
            })
        };
        let mut tools = Toolset::new();
        tools.push(tool("the first")?);
        tools.push(tool("the second")?);
        let definitions = tools.definitions();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].description, "the first");
        Ok(())
    }

    /// An unknown name runs nothing.
    #[tokio::test]
    async fn an_unknown_name_runs_nothing() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        let mut tools = Toolset::new();
        tools.push(skill()?);
        let (_, caller) = ended_run(&host).await?;
        let refused = tools
            .call(&host, &caller, call("nothing", serde_json::json!({})))
            .await;
        assert_eq!(
            refused.map(|_| ()).unwrap_err().to_string(),
            "tool not available"
        );
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    /// A run that ended runs none of its tools: not a skill, not a device
    /// capability, not a step of the work folder, not the mind, not a report and
    /// not a memory search.
    #[tokio::test]
    async fn a_work_call_after_its_run_ended_is_refused() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        device(&host).await?;
        let (_, caller) = ended_run(&host).await?;
        let mut tools = Toolset::new();
        tools.push(skill()?);
        tools.push(mind_read()?);
        tools.push(progress()?);
        tools.push(memory_search()?);
        tools.extend(devices(&host, "ene", false).await?);
        tools.extend(crate::workspace::tools()?);
        for (name, arguments) in [
            ("skill", serde_json::json!({"action": "list"})),
            ("mind_read", serde_json::json!({})),
            ("progress", serde_json::json!({"text": "still here"})),
            ("memory_search", serde_json::json!({"query": "notes"})),
            (&wire_name(&["device", "eye.screen"]), serde_json::json!({})),
            ("read", serde_json::json!({"path": "notes.md"})),
        ] {
            let refused = tools.call(&host, &caller, call(name, arguments)).await;
            assert_eq!(
                refused.map(|_| ()).unwrap_err().to_string(),
                "work cancelled",
                "{name}"
            );
        }
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    /// The dialogue is offered its device's dialogue capabilities alone, and a
    /// capability it is not offered cannot be called by its name.
    #[tokio::test]
    async fn a_capability_the_dialogue_may_not_call_is_not_offered() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let gesture = w::Capability {
                    dialogue: true,
                    ..capability("body.motion")
                };
                let (_closed, inbox) =
                    crate::device::connect(actor, "desk", vec![gesture, capability("eye.screen")])
                        .await?;
                drop(inbox);
                crate::device::activate(
                    actor,
                    w::ActivationRequest {
                        companion_id: "ene".into(),
                        device_id: "desk".into(),
                        ..Default::default()
                    },
                )
                .await
            })
        })
        .await?;
        let mut only_dialogue = Toolset::new();
        only_dialogue.extend(devices(&host, "ene", true).await?);
        let offered: Vec<String> = only_dialogue
            .definitions()
            .into_iter()
            .map(|definition| definition.name.as_str().to_owned())
            .collect();
        assert_eq!(offered, [wire_name(&["device", "body.motion"])]);
        // A work run is offered both, as the dialogue never was.
        let mut all = Toolset::new();
        all.extend(devices(&host, "ene", false).await?);
        assert_eq!(all.definitions().len(), 2);
        // The dialogue cannot call what it is not offered.
        let refused = only_dialogue
            .call(
                &host,
                &Caller::Work(Operation {
                    companion: "ene".into(),
                    run: String::new(),
                    brief: String::new(),
                    cancel: host.shutdown.child_token(),
                }),
                call(&wire_name(&["device", "eye.screen"]), serde_json::json!({})),
            )
            .await;
        assert_eq!(
            refused.map(|_| ()).unwrap_err().to_string(),
            "tool not available"
        );
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    /// A watch sends what the device sees to the model, so it is approved like
    /// any other call: a saved deny refuses it and stores nothing, and without a
    /// rule it runs without a card, since it changes nothing.
    #[tokio::test]
    async fn a_saved_deny_refuses_a_watch_and_without_one_it_runs() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        watching(&host).await?;
        let caller = live(&host).await?;
        let mut tools = Toolset::new();
        tools.push(watch()?);
        let asked = |target: &str| {
            serde_json::json!({
                "target_pattern": target,
                "match_kind": "title",
                "notify_on": "focus",
                "enabled": true
            })
        };
        let recorded = tools
            .call(&host, &caller, call("watch", asked("Mail")))
            .await?;
        assert_eq!(recorded.text, "Watch recorded.");
        assert_eq!(watches(&host).await?.len(), 1, "the watch is kept");
        // A saved rule reaches the watch, which it could not when the tool built
        // no intent of its own.
        host.call(|actor| {
            Box::pin(async move {
                actor
                    .put_rule(w::Rule {
                        operation: "watch".into(),
                        effect: w::RuleEffect::Deny.into(),
                        ..Default::default()
                    })
                    .await
                    .map(|_| ())
            })
        })
        .await?;
        let refused = tools
            .call(&host, &caller, call("watch", asked("Calendar")))
            .await;
        assert_eq!(
            refused.map(|_| ()).unwrap_err().to_string(),
            "operation prohibited"
        );
        assert_eq!(
            watches(&host).await?.len(),
            1,
            "the refused watch is not stored"
        );
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
