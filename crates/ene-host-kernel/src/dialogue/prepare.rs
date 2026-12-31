//! What one turn reads before the model is called: the companion, the summary,
//! the projected history, the model the slot resolves to, the hook prefixes and
//! tails, and the tools the head keeps. The prompt is built here too.

use super::{
    PreparedTurn, QUIET, SESSION_SEARCH, TurnContext, TurnPlan, history,
    prompt::{DialoguePrompt, build_dialogue_messages},
};
use crate::{
    KernelInner,
    error::{KernelError, KernelResult},
    models::SLOT_LANGUAGE,
    resident::clock::now_in_timezone,
    settings,
};
use ene_domain::{
    expression::ExpressionParser,
    id::{PluginId, TurnId},
    types::{BodyCatalog, LocalizedText, Modality, Risk, ToolDef, ToolExposure},
};
use ene_plugin_abi::{hooks::BeforeTurnInput, model::Message};
use ene_store::{
    timeline::StoredMessage,
    turns::{TurnRecord, TurnStepRecord},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio_util::sync::CancellationToken;

use super::stream::append_images;

/// How many messages of the timeline one turn is shown at most.
const HISTORY_MESSAGES: u32 = 200;
/// The plugin id the loop's own notes are labelled with.
const KERNEL_NOTES: &str = "ene.kernel";

/// Reads everything one turn needs before the model is called. Answers nothing
/// when the person's words were erased while this turn waited.
pub(super) async fn prepare(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    turn_id: &TurnId,
    said: Option<&StoredMessage>,
    cancel: &CancellationToken,
) -> KernelResult<Option<PreparedTurn>> {
    if let Some(said) = said
        && inner.store.message_seq(&said.id).await?.is_none()
    {
        return Ok(None);
    }
    let companion = inner
        .store
        .get_companion(&plan.companion_id)
        .await?
        .ok_or_else(|| KernelError::not_found(format!("companion {}", plan.companion_id)))?;
    let body = inner.with_state(|state| {
        state
            .presence_of(&plan.companion_id)
            .map_or_else(BodyCatalog::default, |presence| presence.body.clone())
    });
    let shared_presence = inner.with_state(|state| state.companions_on(&plan.client_id).len() > 1);
    let summary_record = inner.store.get_summary(&plan.companion_id).await?;
    let summary = summary_record
        .as_ref()
        .map(|record| record.summary_text.clone());
    let covered = summary_record
        .as_ref()
        .map(|record| record.up_to_message_seq);
    let page = inner
        .store
        .list_history(
            Some(&plan.companion_id),
            said.map(|said| said.seq),
            None,
            HISTORY_MESSAGES,
        )
        .await?;
    let older_messages_missing = page.has_more
        && page
            .messages
            .first()
            .is_some_and(|first| covered.is_none_or(|up_to| first.seq > up_to));
    // What the summary covers is read once, in the summary.
    let mut timeline = page.messages;
    timeline.retain(|message| covered.is_none_or(|up_to| message.seq > up_to));
    let model = inner
        .router
        .resolve_slot(
            SLOT_LANGUAGE,
            Some(&plan.companion_id),
            Modality::Language,
            plan.local_only,
        )
        .await?;
    // This turn has no place in its own history yet, and a turn that comes
    // after the message being answered cannot be part of it.
    let turns: Vec<(TurnRecord, Vec<TurnStepRecord>)> = inner
        .store
        .list_turns_with_steps(&plan.companion_id, covered)
        .await?
        .into_iter()
        .filter(|(turn, _)| {
            &turn.id != turn_id && said.is_none_or(|said| turn.after_seq < said.seq)
        })
        .collect();
    let history = history::project(
        &plan.companion_id,
        &timeline,
        &turns,
        covered,
        older_messages_missing,
        &model,
    );
    let input = BeforeTurnInput {
        companion_id: plan.companion_id.clone(),
        is_work_session: false,
        user_text: said.is_some().then(|| plan.text.clone()),
        recent_summary: summary.clone(),
        // What woke the companion when it was not the person, for recall only:
        // a stimulus that only reaches a local model is not news to keep.
        stimulus_text: (said.is_none() && !plan.local_only).then(|| plan.text.clone()),
        // The head acts on nothing but the conversation itself.
        context_scopes: Vec::new(),
    };
    let (static_prefixes, mut dynamic_tails) = inner.plugins.run_before_turn(&input, cancel).await;
    if plan.gesture_only {
        // Only a gesture will be shown, so the model is told before it answers
        // rather than after its words were thrown away.
        dynamic_tails.push((
            PluginId::from(KERNEL_NOTES),
            "（今回は言葉を出さず、仕草だけで応えます）".to_owned(),
        ));
    }
    if !plan.notes.is_empty() {
        // What the loop kept for this turn is neither the person's words nor a
        // plugin's, so it carries its own label.
        dynamic_tails.push((PluginId::from(KERNEL_NOTES), plan.notes.join("\n\n")));
    }
    let (tools, pinned_owners) = head_tools(inner);
    let timezone = settings::load(&inner.settings).timezone;
    Ok(Some(PreparedTurn {
        companion,
        summary,
        history,
        timezone,
        body,
        shared_presence,
        tools,
        pinned_owners,
        static_prefixes,
        dynamic_tails,
    }))
}

/// The tools the head keeps: the built-in search and quiet deadline, and the
/// approved pinned ones, with the plugin that owns each pinned one.
fn head_tools(inner: &Arc<KernelInner>) -> (Vec<ToolDef>, BTreeMap<String, PluginId>) {
    let mut tools = vec![session_search_tool(), quiet_tool()];
    let mut owners = BTreeMap::new();
    for (plugin_id, tool) in inner.plugins.head_pinned_tools() {
        owners.insert(tool.name.clone(), plugin_id);
        tools.push(tool);
    }
    (tools, owners)
}

/// One of the two tools the head always keeps.
fn head_tool(
    name: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    risk: Risk,
) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        title: LocalizedText::Plain(title.to_owned()),
        description: description.to_owned(),
        input_schema,
        exposure: ToolExposure::HeadPinned,
        risk,
        annotations: Some(risk.default_annotations()),
        command: false,
        external_io: false,
        timeout_ms: Some(3_000),
        subjects: Vec::new(),
        immediate: true,
    }
}

fn session_search_tool() -> ToolDef {
    head_tool(
        SESSION_SEARCH,
        "過去の会話を検索",
        "自分のタイムラインから過去のやり取りを全文検索します。数字や固有名詞を確かめたいときに使います。",
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer" }
            },
            "required": ["query"]
        }),
        Risk::ReadOnly,
    )
}

/// The deadline a companion stays quiet until, read from the person's words.
fn quiet_tool() -> ToolDef {
    head_tool(
        QUIET,
        "静かにしておく期限",
        "利用者が「静かにして」「しばらく話しかけないで」など、自分から声をかけられるのを止めてほしいと言ったときに使います。期限までは、見守りや時間経過からの声かけを止めます。期限を言われなければ 2 時間にします。",
        json!({
            "type": "object",
            "properties": {
                "until": {
                    "type": "string",
                    "description": "静かにしておく期限。RFC 3339（例: 2026-01-02T21:00:00+09:00）か、ホストのタイムゾーンでの日時（例: 2026-01-02T21:00）"
                },
                "cancel": {
                    "type": "boolean",
                    "description": "true なら、静かにしておく期限を取り消す"
                }
            },
            "required": []
        }),
        Risk::Mutating,
    )
}

/// The parser for one reply, with the body the presence can show. The self-name
/// strip is armed only in a shared presence: there a reply may copy the history
/// label, and the strip would eat a reply that opens with a `[[expr:...]]` tag.
pub(super) fn parser_for(prepared: &PreparedTurn) -> ExpressionParser {
    let catalog = (!prepared.body.is_empty()).then(|| prepared.body.clone());
    let self_name = prepared
        .shared_presence
        .then(|| prepared.companion.profile.name.clone());
    ExpressionParser::new(catalog, self_name)
}

fn prompt_for<'a>(
    plan: &'a TurnPlan,
    prepared: &'a PreparedTurn,
    now: &'a str,
) -> DialoguePrompt<'a> {
    DialoguePrompt {
        profile: &prepared.companion.profile,
        body: &prepared.body,
        now,
        summary: prepared.summary.as_deref(),
        history: &prepared.history.messages,
        static_prefixes: &prepared.static_prefixes,
        dynamic_tails: &prepared.dynamic_tails,
        latest: &plan.text,
    }
}

/// Builds this turn's prompt. Only the person's own input is recorded with the
/// turn: this turn's `dynamic_tail` is never written back.
pub(super) fn open_prompt(context: &TurnContext<'_>) -> Vec<Message> {
    let now = now_in_timezone(&context.prepared.timezone);
    let mut messages = build_dialogue_messages(&prompt_for(context.plan, context.prepared, &now));
    append_images(&mut messages, &context.plan.blob_ids);
    messages
}
