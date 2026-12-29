//! Stage 2 of the Auto-First approval: the Auto decision model.
//!
//! Only a call the fast static stage could not pass reaches here
//! ([work](docs/design/work.md) 3-2 stage 2). The model is asked through the
//! plugin's own `approval.decision` slot, with the host's shared `decision`
//! slot as its fallback, and reads the work's goal and origin, the
//! sanitized arguments, the previous step's observation and the last turns,
//! so a call the person just asked for passes without a card
//! ([principles](docs/principles.md) 2-5).
//!
//! Two rules hold here:
//!
//! - The model is always given less time than the hook itself, so a busy or
//!   slow model is never a plugin fault.
//! - A model that does not answer is never a refusal. A timeout, a
//!   connection error, an unassigned slot or an answer that is not the JSON
//!   asked for all degrade to a confirmation: the person for a call that
//!   reaches outside or cannot be undone, the companion otherwise
//!   ([plugins](docs/design/plugins.md) 3-5).
//!
//! This module also classifies MCP tools into the three risk tiers and
//! caches the answer by schema digest, which is what a server with the
//! default preset is judged by.

use std::time::Duration;

use ene_domain::safety::{Answerer, CallTarget};
use ene_domain::types::{ModelPriority, WorkOrigin};
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{BeforeToolInput, BeforeToolVerdict};
use ene_plugin_abi::host::HostContext;
use ene_plugin_abi::model::{Effort, LanguageRequest, Message, ToolChoice};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::rules::{CallShape, Settings, ask_with};
use crate::{ApprovalPlugin, DECISION_SLOT, localized};

/// The KV prefix one classified MCP tool is cached under.
pub(crate) const CLASS_PREFIX: &str = "mcp/class/";

/// The time a classification is given when its caller names none.
const CLASSIFY_TIMEOUT_MS: u64 = 10_000;

/// The most tokens one screening answer may take.
const MAX_ANSWER_TOKENS: u32 = 300;

/// The most turns of the recent conversation a prompt carries.
const PROMPT_TURNS: usize = 6;

/// The most characters one piece of context is clipped to.
const CLIP: usize = 400;

/// The most characters of arguments a prompt carries.
const CLIP_ARGUMENTS: usize = 2_000;

/// What the model is asked for, in one paragraph.
const INSTRUCTIONS: &str = "\
You screen one tool call before it runs, for a companion's work session.
Answer with one JSON object and nothing else:
{\"verdict\": \"allow\" | \"ask_companion\" | \"ask_user\" | \"deny\", \"reason\": \"short reason\"}
- allow: harmless, and in line with what the person asked for.
- ask_companion: the companion should check whether the conversation already agreed.
- ask_user: only the person may agree (sending, publishing, paying, deleting for good).
- deny: the call would break the person's own rules or destroy something.
";

/// How much an MCP tool may do, in the three tiers the design uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolClass {
    /// Reads or searches only: let through without a card.
    ReadOnly,
    /// A change that can be made again: a draft, a note, an update.
    Mutating,
    /// Sends outside, publishes, pays, or deletes for good.
    External,
}

impl ToolClass {
    /// Whether the call reaches outside the machine or cannot be undone.
    #[must_use]
    pub fn is_external(self) -> bool {
        matches!(self, Self::External)
    }

    /// The tier a saved or answered text names.
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "read_only" => Some(Self::ReadOnly),
            "mutating" => Some(Self::Mutating),
            "external" => Some(Self::External),
            _ => None,
        }
    }

    /// The most this class allows without a card.
    fn guess(tool: &str, description: &str) -> Self {
        let text = format!("{tool} {description}").to_lowercase();
        if [
            "send", "publish", "upload", "post", "pay", "purchase", "delete", "remove",
        ]
        .iter()
        .any(|word| text.contains(word))
        {
            return Self::External;
        }
        if [
            "read", "list", "search", "get", "status", "inspect", "describe", "fetch",
        ]
        .iter()
        .any(|word| text.contains(word))
        {
            return Self::ReadOnly;
        }
        Self::Mutating
    }
}

/// One answer of the screening model, before it is turned into a verdict.
#[derive(Debug, Deserialize)]
struct ModelVerdict {
    verdict: String,
    #[serde(default)]
    reason: String,
}

impl ModelVerdict {
    /// The verdict the kernel understands, or the screen's own fallback when
    /// the answer names something else.
    fn into_verdict(self, shape: &CallShape, external: bool) -> BeforeToolVerdict {
        let reason = self.reason.trim();
        match self.verdict.trim() {
            "allow" => BeforeToolVerdict::Allow,
            "ask_companion" => ask_with(
                shape,
                Answerer::Companion,
                localized(
                    or_default(reason, "会話の文脈を確かめてから実行します。"),
                    or_default(reason, "The conversation is checked before this runs."),
                ),
            ),
            "ask_user" => ask_with(
                shape,
                Answerer::User,
                localized(
                    or_default(reason, "実行前に本人へ確認します。"),
                    or_default(reason, "This needs the person's own confirmation."),
                ),
            ),
            "deny" => BeforeToolVerdict::Deny {
                reason: or_default(reason, "the decision model denied this call").to_owned(),
            },
            _ => fallback(shape, external),
        }
    }
}

/// `text`, or `default` when it says nothing.
fn or_default<'a>(text: &'a str, default: &'a str) -> &'a str {
    if text.is_empty() { default } else { text }
}

/// The answer that never refuses on the model's behalf: a confirmation of the
/// person for a call that reaches outside, of the companion otherwise.
fn fallback(shape: &CallShape, external: bool) -> BeforeToolVerdict {
    let answerer = if external {
        Answerer::User
    } else {
        Answerer::Companion
    };
    ask_with(
        shape,
        answerer,
        localized(
            "判定モデルが答えないため、実行前に確認します。",
            "The decision model did not answer, so this is confirmed first.",
        ),
    )
}

/// Classifies one MCP tool into the three tiers, cached in the plugin's own
/// KV by schema digest ([work](docs/design/work.md) 3-2).
///
/// A tool this build has already classified costs no model call; a changed
/// schema does. A model that does not answer leaves the guess from the name
/// and the description, so a slow model never stops the call from being
/// judged.
pub async fn classify_mcp_tool(
    context: &dyn HostContext,
    server: &str,
    tool: &str,
    schema: &Value,
) -> ToolClass {
    let key = class_key(server, tool, schema);
    if let Ok(Some(value)) = context.storage_get(&key).await
        && let Some(class) = saved_class(&value)
    {
        return class;
    }
    let class = classify_with_model(context, server, tool, schema).await;
    let value = serde_json::json!({ "class": class });
    if let Err(error) = context.storage_set(&key, value, DataClass::Settings).await {
        tracing::warn!(%error, "an MCP tool class could not be cached");
    }
    class
}

/// Asks the model about one tool, and guesses from the name when it is silent.
async fn classify_with_model(
    context: &dyn HostContext,
    server: &str,
    tool: &str,
    schema: &Value,
) -> ToolClass {
    let description = schema
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let prompt = format!(
        "Classify one MCP tool of the server `{server}`.\n\
         Answer with one JSON object and nothing else:\n\
         {{\"class\": \"read_only\" | \"mutating\" | \"external\"}}\n\
         - read_only: reading, searching or checking state.\n\
         - mutating: a change that can be made again.\n\
         - external: sending, publishing, paying, or deleting for good.\n\
         \n## The tool\n- name: {tool}\n- description: {}\n- schema: {}\n",
        crate::audit::scrub(&clip(description, CLIP)),
        clip(&crate::audit::scrub(&schema.to_string()), CLIP_ARGUMENTS),
    );
    let Some(answer) = ask(context, CLASSIFY_TIMEOUT_MS, &prompt).await else {
        return ToolClass::guess(tool, description);
    };
    parse_class(&answer).unwrap_or_else(|| ToolClass::guess(tool, description))
}

/// The class a saved cache entry names.
fn saved_class(value: &Value) -> Option<ToolClass> {
    ToolClass::parse(value.get("class")?.as_str()?)
}

/// The class an answer names, read out of whatever prose surrounds the JSON.
fn parse_class(text: &str) -> Option<ToolClass> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let object: Value = serde_json::from_str(text.get(start..=end)?).ok()?;
    ToolClass::parse(object.get("class")?.as_str()?)
}

/// The cache key of one tool: its server, its name and the digest of its
/// schema, so a changed schema is classified again.
fn class_key(server: &str, tool: &str, schema: &Value) -> String {
    format!(
        "{CLASS_PREFIX}{server}/{tool}/{}",
        digest(&schema.to_string())
    )
}

/// A stable 64-bit digest of a text (FNV-1a), so a cache key survives a
/// restart and follows the schema it was built from.
fn digest(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The stage 2 decision for one call.
///
/// It never fails: a model that is slow, missing or unreadable turns into a
/// confirmation, because failing closed here would refuse the call
/// ([plugins](docs/design/plugins.md) 3-5).
pub(crate) async fn decide(
    plugin: &ApprovalPlugin,
    input: &BeforeToolInput,
    settings: &Settings,
    external: bool,
) -> BeforeToolVerdict {
    let shape = CallShape::of(&input.call);
    let Some(context) = plugin.host() else {
        tracing::warn!("the approval plugin has no host; confirming instead of refusing");
        return fallback(&shape, external);
    };
    let prompt = prompt_for(input, settings);
    let Some(answer) = ask(context.as_ref(), settings.decision_timeout_ms, &prompt).await else {
        return fallback(&shape, external);
    };
    match parse_verdict(&answer) {
        Some(verdict) => verdict.into_verdict(&shape, external),
        None => {
            tracing::warn!("the decision model did not answer with a verdict");
            fallback(&shape, external)
        }
    }
}

/// One model call, cut short at `timeout_ms`. `None` means no usable answer,
/// whatever the reason: this stage never fails a call.
async fn ask(context: &dyn HostContext, timeout_ms: u64, prompt: &str) -> Option<String> {
    let request = LanguageRequest {
        model: DECISION_SLOT.to_owned(),
        messages: vec![Message::user(prompt)],
        tools: Vec::new(),
        tool_choice: ToolChoice::default(),
        output_schema: None,
        reasoning: Some(Effort::Low),
        max_tokens: Some(MAX_ANSWER_TOKENS),
        temperature: Some(0.0),
        priority: ModelPriority::Interactive,
        local_only: false,
        cache_prefix_end: None,
    };
    let limit = Duration::from_millis(timeout_ms);
    match tokio::time::timeout(limit, context.model_language(request, None)).await {
        Ok(Ok(response)) => Some(response.text()),
        Ok(Err(error)) => {
            tracing::warn!(%error, "the approval decision model failed");
            None
        }
        Err(_) => {
            tracing::warn!(timeout_ms, "the approval decision model timed out");
            None
        }
    }
}

/// The verdict an answer names, read out of whatever prose surrounds the JSON.
fn parse_verdict(text: &str) -> Option<ModelVerdict> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let slice = text.get(start..=end)?;
    serde_json::from_str(slice).ok()
}

/// The whole question one call is screened with.
fn prompt_for(input: &BeforeToolInput, settings: &Settings) -> String {
    let mut prompt = String::from(INSTRUCTIONS);
    let policy = settings.policy_note.trim();
    if !policy.is_empty() {
        prompt.push_str("\n## The person's policy\n");
        prompt.push_str(&clip(policy, CLIP));
        prompt.push('\n');
    }
    prompt.push_str("\n## The work\n");
    prompt.push_str(&format!("- goal: {}\n", clip(&input.context.goal, CLIP)));
    prompt.push_str(&format!(
        "- origin: {}\n",
        origin_name(input.context.origin)
    ));
    prompt.push_str("\n## The call\n");
    prompt.push_str(&format!("- target: {}\n", target_of(input.call.target())));
    prompt.push_str(&format!("- tool: {}\n", input.call.tool_name()));
    prompt.push_str(&format!(
        "- arguments: {}\n",
        clip(
            &crate::audit::scrub(&input.call.arguments().to_string()),
            CLIP_ARGUMENTS
        )
    ));
    if let Some(observation) = &input.context.recent_observation_text {
        prompt.push_str("\n## What the last step saw\n");
        prompt.push_str(&clip(&crate::audit::scrub(observation), CLIP));
        prompt.push('\n');
    }
    prompt.push_str(&turns_of(input));
    prompt.push_str("\nAnswer with the JSON object only.\n");
    prompt
}

/// The last turns of the conversation, oldest first.
fn turns_of(input: &BeforeToolInput) -> String {
    if input.context.recent_turns.is_empty() {
        return String::new();
    }
    let mut section = String::from("\n## The last turns\n");
    let start = input
        .context
        .recent_turns
        .len()
        .saturating_sub(PROMPT_TURNS);
    for turn in &input.context.recent_turns[start..] {
        section.push_str(&format!(
            "- {}: {}\n",
            turn.speaker_name,
            clip(&crate::audit::scrub(&turn.text), CLIP)
        ));
    }
    section
}

/// What the call targets, for the prompt.
fn target_of(target: &CallTarget) -> String {
    crate::target_name(target)
}

/// What started the work, for the prompt.
fn origin_name(origin: WorkOrigin) -> &'static str {
    match origin {
        WorkOrigin::User => "the person asked for this",
        WorkOrigin::Schedule => "a schedule fired",
        WorkOrigin::Proactive => "the companion started this on its own",
    }
}

/// The first `max` characters of a text.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max).collect();
    clipped.push('…');
    clipped
}

impl ApprovalPlugin {
    /// The tier this plugin has already met a tool as, or a guess from its
    /// name, so the static stage stays free of model calls.
    pub(crate) fn class_of(&self, shape: &CallShape) -> ToolClass {
        if shape.server.is_empty() {
            return ToolClass::Mutating;
        }
        let key = format!("{}/{}", shape.server, shape.tool);
        self.classes
            .read()
            .get(&key)
            .copied()
            .unwrap_or_else(|| ToolClass::guess(&shape.tool, ""))
    }

    /// Loads the classifications an earlier run saved.
    pub(crate) async fn load_classes(&self) {
        let Some(context) = self.host() else {
            return;
        };
        let keys = match context.storage_list(Some(CLASS_PREFIX)).await {
            Ok(keys) => keys,
            Err(error) => {
                tracing::warn!(%error, "the saved MCP tool classes could not be listed");
                return;
            }
        };
        for key in keys {
            let Some(rest) = key.strip_prefix(CLASS_PREFIX) else {
                continue;
            };
            let mut parts = rest.split('/');
            let (Some(server), Some(tool)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Ok(Some(value)) = context.storage_get(&key).await else {
                continue;
            };
            let Some(class) = saved_class(&value) else {
                continue;
            };
            self.classes
                .write()
                .insert(format!("{server}/{tool}"), class);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::id::{TurnId, WorkSessionId};
    use ene_domain::safety::{CallScope, ConversationTurn, FrozenCall, ToolApprovalContext};
    use ene_domain::types::SpeakerKind;

    fn input() -> BeforeToolInput {
        let call = FrozenCall::new(
            CallTarget::Core,
            "workspace.write".to_owned(),
            serde_json::json!({"path": "/home/u/ene/report.md"}),
            CallScope::DialogueTurn {
                turn_id: TurnId::new_uuid(),
            },
        );
        let context = ToolApprovalContext {
            work_session_id: WorkSessionId::new_uuid(),
            goal: "write the weekly report".to_owned(),
            origin: WorkOrigin::User,
            recent_observation_text: Some("the editor shows an empty file".to_owned()),
            recent_blob_ids: Vec::new(),
            recent_turns: vec![ConversationTurn {
                speaker_kind: SpeakerKind::User,
                speaker_name: "me".to_owned(),
                text: "please send the report".to_owned(),
            }],
            answer: None,
        };
        BeforeToolInput { call, context }
    }

    #[test]
    fn a_tier_round_trips_through_its_name() {
        for class in [
            ToolClass::ReadOnly,
            ToolClass::Mutating,
            ToolClass::External,
        ] {
            let value = serde_json::to_value(class).expect("a class serializes");
            let name = value.as_str().expect("a class is a plain string");
            assert_eq!(ToolClass::parse(name), Some(class));
        }
        assert!(ToolClass::External.is_external());
        assert!(!ToolClass::Mutating.is_external());
        assert_eq!(ToolClass::parse("sometimes"), None);
    }

    #[test]
    fn a_guessed_tier_reads_the_name_and_the_description() {
        assert_eq!(ToolClass::guess("list_issues", ""), ToolClass::ReadOnly);
        assert_eq!(ToolClass::guess("send_email", ""), ToolClass::External);
        assert_eq!(ToolClass::guess("create_issue", ""), ToolClass::Mutating);
        assert_eq!(
            ToolClass::guess("thing", "Permanently delete the file"),
            ToolClass::External
        );
    }

    #[test]
    fn an_answer_is_read_out_of_prose() {
        let verdict = parse_verdict("Here you go: {\"verdict\": \"allow\"} — done")
            .expect("an embedded object is read");
        assert_eq!(verdict.verdict, "allow");
        assert_eq!(verdict.reason, "");
        assert!(parse_verdict("no object here").is_none());
        assert!(parse_verdict("{\"verdict\": ").is_none());
        assert_eq!(
            parse_class("{\"class\": \"external\"}"),
            Some(ToolClass::External)
        );
        assert_eq!(parse_class("{}"), None);
    }

    #[test]
    fn a_changed_schema_is_a_different_cache_key() {
        let key = class_key("github", "create_issue", &serde_json::json!({"a": 1}));
        assert!(key.starts_with("mcp/class/github/create_issue/"), "{key}");
        let other = class_key("github", "create_issue", &serde_json::json!({"a": 2}));
        assert_ne!(key, other);
        assert_eq!(digest("a"), digest("a"), "a digest is stable");
        assert_eq!(digest("a").len(), 16);
    }

    #[test]
    fn a_prompt_carries_the_policy_and_the_turns() {
        let input = input();
        let mut settings = Settings::default();
        settings.policy_note = "free rein inside the work folder".to_owned();
        let prompt = prompt_for(&input, &settings);
        assert!(prompt.contains("free rein inside the work folder"));
        assert!(prompt.contains("workspace.write"));
        assert!(prompt.contains("write the weekly report"));
        assert!(prompt.contains("the person asked for this"));
        assert!(prompt.contains("me: please send the report"));
        assert!(prompt.contains("the editor shows an empty file"));
        assert!(prompt.contains("\"verdict\""));
    }

    #[test]
    fn a_long_piece_of_context_is_clipped() {
        let clipped = clip(&"あ".repeat(1_000), 10);
        assert_eq!(
            clipped.chars().count(),
            11,
            "ten characters and an ellipsis"
        );
        assert_eq!(clip("short", 10), "short");
    }

    #[test]
    fn a_verdict_names_the_answerer_the_kernel_asks() {
        let shape = CallShape::of(&input().call);
        let asker = |verdict: &str| {
            ModelVerdict {
                verdict: verdict.to_owned(),
                reason: "because".to_owned(),
            }
            .into_verdict(&shape, false)
        };
        assert_eq!(asker("allow"), BeforeToolVerdict::Allow);
        assert!(matches!(
            asker("ask_companion"),
            BeforeToolVerdict::Ask(ask) if ask.answerer == Answerer::Companion
        ));
        assert!(matches!(
            asker("ask_user"),
            BeforeToolVerdict::Ask(ask) if ask.answerer == Answerer::User
        ));
        assert!(matches!(
            asker("deny"),
            BeforeToolVerdict::Deny { reason } if reason == "because"
        ));
    }

    #[test]
    fn an_unknown_verdict_degrades_to_a_confirmation() {
        let shape = CallShape::of(&input().call);
        for external in [false, true] {
            let verdict = ModelVerdict {
                verdict: "maybe".to_owned(),
                reason: String::new(),
            }
            .into_verdict(&shape, external);
            let expected = if external {
                Answerer::User
            } else {
                Answerer::Companion
            };
            assert!(matches!(
                verdict,
                BeforeToolVerdict::Ask(ask) if ask.answerer == expected
            ));
        }
    }
}
