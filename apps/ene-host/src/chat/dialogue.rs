use crate::chat::turn::{Draft, TurnRunner};
use crate::inbox;
use crate::voice::latency::TurnTrace;
use ene_core::speech_guide::SpeechGuide;
use std::sync::Arc;

use super::*;

/// What a spoken utterance tells a companion about who else is listening.
const GROUP_INSTRUCTION: &str = "
音声は他のコンパニオンにも届いています。自分宛てか、話題と自分の人格から判断してください。自分宛てでなければ、また「うん」「はい」のような短い相づちや独り言だけで返答を求めていない場合も、ツールを使わず <silent/> とだけ答えてください。";

/// What a spoken utterance tells the one companion who hears it: there is no
/// group to stay quiet for, so only a backchannel that asks for no answer is.
const VOICE_BACKCHANNEL_INSTRUCTION: &str = "
これは音声入力による発話です。「うん」「はい」「なるほど」「ふーん」のような短い相づちや独り言だけで返答を求めていない場合は、ツールを使わず <silent/> とだけ答えるか、一言だけ短く返してください。";

/// What the quick reply is told, in the dynamic tail so the static prefix it
/// shares with the head stays byte for byte the same.
///
/// The quick reply takes the speaker in and answers at once; it never claims an
/// effect it has not confirmed, because the head is the one that acts.
pub(super) const QUICK_REPLY_INSTRUCTION: &str = "
これは即答です。1〜2文ですぐに返してください。依頼には受け止め（例：わかった、見てみるね）、簡単な問いには短く答えてよい。完了や結果を断言しない。実行と詳しい答えはこのあと自分がよく考えて行う。";

/// What the head is told the quick reply was, quoted back after the latest
/// input.
///
/// The quick reply follows the input inside the same user message rather than
/// as a trailing assistant turn: some providers read a trailing assistant turn
/// as a prefill of the answer instead of as something the companion already
/// said.
pub(super) const QUICK_REPLY_ECHO: &str = "[あなたが既に口にした即答]";

/// What the head is told once the quick reply has spoken, right after the echo
/// of what it said: it answers from its own considered turn, corrects the quick
/// reply where it was wrong, and repeats none of it.
pub(super) const HEAD_AFTER_QUICK_REPLY_INSTRUCTION: &str = "
直前の自分の発言は即答です。よく考えた本回答として、必要なら実行し、補足・訂正（間違っていたら自然に言い直す）をしてください。直前と同じことは繰り返さない。付け足すことがなければ <silent/> だけを出力する。";

/// What one dialogue turn is started with.
///
/// A spoken turn brings the timings of the listening half and, when it drafted
/// its quick reply before the speaker finished, the draft itself.
#[derive(Default)]
pub(super) struct TurnStart {
    pub(super) turn: String,
    pub(super) input: String,
    pub(super) trigger: Trigger,
    /// A spoken utterance that one companion alone hears, which is told how
    /// to answer a backchannel instead of how to stay quiet for a group.
    pub(super) single_voice: bool,
    pub(super) trace: Option<Arc<parking_lot::Mutex<TurnTrace>>>,
    pub(super) draft: Option<Draft>,
}

pub(super) async fn start_dialogue(
    actor: &mut Actor,
    companion: w::Companion,
    start: TurnStart,
) -> Result<()> {
    let TurnStart {
        turn,
        input,
        trigger,
        single_voice,
        trace,
        draft,
    } = start;
    actor.cancel_turn(&companion.id).await;
    let connection = actor
        .selection(&companion, model_selection::Role::Dialogue)
        .await;
    let Ok((selection, connection)) = connection else {
        // A retry of an inbox entry already told the person once.
        if !inbox::retried(&mut *actor.db.acquire().await?, &turn).await? {
            actor.emit(Payload::Notice(Box::new(w::Notice {
                companion_id: companion.id.clone(),
                text: "対話モデルを設定してください。".into(),
                ..Default::default()
            })));
        }
        let retracted = actor.retract_failed(&companion.id, &turn, trigger).await;
        actor.turn_state(companion.id, turn, w::Outcome::Failed, retracted);
        return Ok(());
    };
    let history_budget = history_budget(actor, &selection, &connection);
    let mut context = conversation(actor, &companion, &turn, input, history_budget).await?;
    if trigger == Trigger::Group {
        // A spoken turn one companion hears alone is told how to answer a
        // backchannel; a group is told how to stay quiet for the others.
        context.system.push_str(if single_voice {
            VOICE_BACKCHANNEL_INSTRUCTION
        } else {
            GROUP_INSTRUCTION
        });
    }
    let embedding = actor
        .selection(&companion, model_selection::Role::Embedding)
        .await
        .ok();
    // A spoken turn that one companion answers alone opens with its quick
    // reply, when the companion has one. The role has no fallback, so a
    // companion without a quick reply model answers with the head alone.
    let quick_reply = if spoken_alone(trigger, single_voice, trace.as_ref()) {
        actor
            .selection(&companion, model_selection::Role::QuickReply)
            .await
            .ok()
    } else {
        None
    };
    let (speech, guide) = speech(actor, &companion.id, trigger, &mut context.system).await;
    let db = actor.db.clone();
    let cancel = actor.host.shutdown.child_token();
    actor.conversations.turns.insert(
        companion.id.clone(),
        Turn {
            id: turn.clone(),
            cancel: cancel.clone(),
            partial_text: String::new(),
        },
    );
    actor.turn_state(
        companion.id.clone(),
        turn.clone(),
        w::Outcome::Running,
        None,
    );
    let runner = TurnRunner {
        host: actor.host.clone(),
        models: actor.models.clone(),
        db,
        dialogue: (selection, connection),
        embedding,
        quick_reply,
        speech,
    };
    let dialogue = std::sync::Arc::new(Dialogue {
        companion: companion.id,
        turn,
        input: context.input.clone(),
        cancel,
        trigger,
        deferred: Default::default(),
        guide,
    });
    actor.jobs.spawn(async move {
        let result = Box::pin(runner.answer(&dialogue, &mut context, trace, draft)).await;
        let memories = context.memories;
        let _closed = runner
            .host
            .call(move |actor| {
                Box::pin(async move { finish_dialogue(actor, &dialogue, memories, result).await })
            })
            .await;
    });
    Ok(())
}

/// How much history a turn loads while it is still on the actor, from what the
/// host already knows: the number the person set on the assignment, the
/// catalog's row for the vendor, what the model id is known to hold elsewhere,
/// then the default. Nothing is asked of the connection's server here; the
/// prompt is fitted to the window resolved with it once the turn asks.
fn history_budget(
    actor: &Actor,
    selection: &w::ModelSelection,
    connection: &w::Connection,
) -> usize {
    actor.models.catalog.history_window(
        connection,
        &selection.model,
        w::ModelParams::of(selection).context_window,
    ) as usize
}

/// Whether `start` is a spoken turn that one companion answers alone, which is
/// the only turn that opens with a quick reply: a typed message shows its
/// answer as it streams anyway, and a group decides who answers first, so both
/// answer with the head alone.
fn spoken_alone(
    trigger: Trigger,
    single_voice: bool,
    trace: Option<&Arc<parking_lot::Mutex<TurnTrace>>>,
) -> bool {
    trigger == Trigger::Group && single_voice && trace.is_some()
}

/// What a draft of the turn a spoken transcript is about to start answers
/// from, built before the speaker has finished.
///
/// The draft is built from the conversation as it stands: the committed turn
/// adds the user message afterwards and asks the same question, so the draft's
/// answer is the one it would have streamed itself.
pub(super) async fn draft_plan(
    actor: &mut Actor,
    companion: &w::Companion,
    text: String,
) -> Result<DraftPlan> {
    let (selection, connection) = actor
        .selection(companion, model_selection::Role::Dialogue)
        .await?;
    let history_budget = history_budget(actor, &selection, &connection);
    let mut context = conversation(actor, companion, &id(), text, history_budget).await?;
    // A draft is only ever made for the one companion that hears the spoken
    // turn, so it answers with the same single-companion instruction the
    // committed turn will.
    context.system.push_str(VOICE_BACKCHANNEL_INSTRUCTION);
    let embedding = actor
        .selection(companion, model_selection::Role::Embedding)
        .await
        .ok();
    let quick_reply = actor
        .selection(companion, model_selection::Role::QuickReply)
        .await
        .ok();
    Ok(DraftPlan {
        models: actor.models.clone(),
        db: actor.db.clone(),
        companion_id: companion.id.clone(),
        embedding,
        quick_reply,
        context,
    })
}

/// Everything a draft answers from, resolved before the speaker finished.
pub(super) struct DraftPlan {
    pub(super) models: crate::model::Models,
    pub(super) db: sqlx::SqlitePool,
    pub(super) companion_id: String,
    pub(super) embedding: Option<(w::ModelSelection, w::Connection)>,
    pub(super) quick_reply: Option<(w::ModelSelection, w::Connection)>,
    pub(super) context: Conversation,
}

async fn conversation(
    actor: &mut Actor,
    companion: &w::Companion,
    turn: &str,
    input: String,
    history_budget: usize,
) -> Result<Conversation> {
    let mut mind = crate::memory::mind(actor, &companion.id).await?;
    ene_core::mind::expire_emotion(&mut mind.emotion, mind.observed_at, now());
    let memories = crate::memory::recall(actor, &companion.id, &input).await?;
    let notices = actor.stalled(&companion.id);
    let observation = actor
        .activations
        .get(companion.id.as_str())
        .and_then(|active| actor.observations.get(&active.device_id))
        .and_then(|current| current.value.clone());
    let journal = actor.journal(&companion.id).await?;
    journal.restore_summary().await?;
    let summary = journal
        .summary
        .as_ref()
        .map_or("", |summary| summary.text.as_str());
    let history = journal.prompt_history(turn, history_budget).await?;
    Ok(Conversation {
        system: crate::character::persona(companion.name.clone(), (*companion.profile).clone())
            .dialogue_prompt(),
        summary: summary.into(),
        history,
        state: mind,
        observation,
        notices,
        input,
        memories,
        quick_reply: None,
    })
}

async fn finish_dialogue(
    actor: &mut Actor,
    dialogue: &Dialogue,
    memories: Vec<w::Memory>,
    result: Result<(String, bool, crate::model::TurnUsage)>,
) -> Result<()> {
    if !actor.is_current_turn(dialogue) {
        return Ok(());
    }
    let (result, usage) = match result {
        Ok((text, streamed, usage)) => (
            persist_dialogue(actor, dialogue, memories, text, streamed).await,
            Some(usage),
        ),
        Err(error) => (Err(error), None),
    };
    let outcome = match result {
        Ok(()) => w::Outcome::Completed,
        Err(error) => {
            tell_failure(actor, dialogue, &error).await?;
            w::Outcome::Failed
        }
    };
    actor.conversations.turns.remove(&dialogue.companion);
    actor.conversations.clean_group(&dialogue.turn);
    // The turn is over: what a person allowed for it and the cards it left go.
    if actor.approvals.revoke(&dialogue.companion, &dialogue.turn) != 0 {
        actor.announce_snapshot().await?;
    }
    // A turn that failed before anything answered gives its message back; a
    // cancelled or superseded one never reaches here and keeps it.
    let retracted = if outcome == w::Outcome::Failed {
        actor
            .retract_failed(&dialogue.companion, &dialogue.turn, dialogue.trigger)
            .await
    } else {
        None
    };
    actor.turn_state(
        dialogue.companion.clone(),
        dialogue.turn.clone(),
        outcome,
        retracted,
    );
    if outcome == w::Outcome::Completed
        && let Some(usage) = usage
    {
        actor.maybe_reflect(&dialogue.companion, usage).await?;
    }
    Ok(())
}

/// Tells the person a turn failed, unless this is another attempt at an inbox
/// entry: that attempt was already told why it could not be answered.
async fn tell_failure(actor: &mut Actor, dialogue: &Dialogue, error: &anyhow::Error) -> Result<()> {
    if inbox::retried(&mut *actor.db.acquire().await?, &dialogue.turn).await? {
        return Ok(());
    }
    let message = error
        .downcast_ref::<crate::error::ApiError>()
        .map_or("応答を生成できませんでした。", |error| {
            error.1
        });
    actor.emit(Payload::Notice(Box::new(w::Notice {
        companion_id: dialogue.companion.clone(),
        text: message.into(),
        ..Default::default()
    })));
    Ok(())
}

async fn persist_dialogue(
    actor: &mut Actor,
    dialogue: &Dialogue,
    memories: Vec<w::Memory>,
    text: String,
    streamed: bool,
) -> Result<()> {
    record_injection(actor, dialogue, memories).await?;
    let reply =
        !text.trim().is_empty() && text.trim() != "<silent/>" && actor.claim(dialogue).await;
    if reply {
        let shown = dialogue.guide.strip(&text);
        append_reply(actor, dialogue, &shown).await?;
        notify_character(actor, &dialogue.companion, &shown).await;
    }
    // The turn answered whatever it was started for, a silent answer included.
    inbox::acknowledge(&mut *actor.db.acquire().await?, &dialogue.turn).await?;
    if reply && !streamed {
        crate::voice::speak_if_configured(actor, &dialogue.companion, text).await?;
    }
    Ok(())
}

/// Journals the memories the prompt injected, so a later turn can tell what
/// the reply actually saw.
async fn record_injection(
    actor: &mut Actor,
    dialogue: &Dialogue,
    memories: Vec<w::Memory>,
) -> Result<()> {
    if memories.is_empty() {
        return Ok(());
    }
    actor
        .journal(&dialogue.companion)
        .await?
        .append(Record::Injection {
            turn_id: dialogue.turn.clone(),
            memories: memories
                .into_iter()
                .map(|memory| (memory.id, memory.revision))
                .collect(),
        })
        .await
}

/// Appends a reply to the journal, opening it with what started the turn when
/// the turn came from a notice rather than the user.
///
/// The trigger is the turn's own input, so the next prompt reads what this turn
/// actually answered instead of a host event with no content.
async fn append_reply(actor: &mut Actor, dialogue: &Dialogue, text: &str) -> Result<()> {
    if dialogue.direct().is_none()
        && !actor
            .journal(&dialogue.companion)
            .await?
            .has_message(&dialogue.turn, Role::Trigger)
            .await?
    {
        actor
            .append_message(
                &dialogue.companion,
                Message {
                    id: id(),
                    turn_id: dialogue.turn.clone(),
                    role: Role::Trigger,
                    text: dialogue.input.clone(),
                    time: now(),
                },
                None,
            )
            .await?;
    }
    actor
        .append_message(
            &dialogue.companion,
            Message {
                id: id(),
                turn_id: dialogue.turn.clone(),
                role: Role::Assistant,
                text: text.to_owned(),
                time: now(),
            },
            None,
        )
        .await
}

/// The hooks see the exchange that just ended, with the text
/// clipped to what its state and its actions may use. A plugin that cannot
/// answer must not fail the turn.
async fn notify_character(actor: &mut Actor, companion: &str, text: &str) {
    if let Err(error) = crate::character::reactions::queue_character_event(
        actor,
        companion,
        crate::model::truncate(text, 512).to_owned(),
    )
    .await
    {
        tracing::debug!(%error, "character dialogue event was not delivered");
    }
}

/// The engine this turn speaks through, resolved while the actor is still in
/// hand so the spawned turn warms it without a round trip of its own, and how
/// its speech model wants the reply written, which `system` is told. A
/// scheduled turn is never heard, so it resolves nothing.
async fn speech(
    actor: &mut Actor,
    companion: &str,
    trigger: Trigger,
    system: &mut String,
) -> (Option<crate::voice::SpeechSetup>, SpeechGuide) {
    if trigger == Trigger::Schedule {
        return (None, SpeechGuide::default());
    }
    let setup = match crate::voice::speech_setup(actor, companion).await {
        Ok(Some(setup)) => setup,
        Ok(None) => return (None, SpeechGuide::default()),
        Err(error) => {
            tracing::debug!(%error, "the turn started without a speech setup");
            return (None, SpeechGuide::default());
        }
    };
    let guide = setup.guide();
    if !guide.instructions.is_empty() {
        system.push('\n');
        system.push_str(&guide.instructions);
    }
    (Some(setup), guide)
}

impl Conversation {
    pub(super) fn prompt<'a>(&'a self, dynamic: &'a str, input: &'a str) -> Prompt<'a> {
        Prompt {
            system: &self.system,
            summary: &self.summary,
            history: &self.history,
            dynamic,
            input,
        }
    }
}

pub(super) fn dynamic(
    mind: &w::Mind,
    memories: &[w::Memory],
    observation: Option<&(String, String)>,
    notices: &[String],
) -> Result<String> {
    let mut context = json!({
        "time": jiff::ZonedDateTime::now().to_string(),
        "mind": mind,
        "perception": observation.map(|(fact, interpretation)| json!({"observation": fact, "interpretation": interpretation})),
        "memories": memories.iter().map(|memory| json!({"id": memory.id, "text": truncate(&memory.text, 550)})).collect::<Vec<_>>(),
    });
    if !notices.is_empty() {
        context["notices"] = json!(notices);
    }
    Ok(serde_json::to_string(&context)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_finished_turn_takes_its_run_grant_and_its_cards_with_it() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let cancel = actor.host.shutdown.child_token();
                actor.conversations.turns.insert(
                    "ene".into(),
                    Turn {
                        id: "turn".into(),
                        cancel: cancel.clone(),
                        partial_text: String::new(),
                    },
                );
                let intent = ene_core::policy::PermissionIntent::new(
                    "workspace/local",
                    "work.write",
                    Default::default(),
                )?;
                actor.approvals.for_run.push(ene_core::policy::RunGrant::of(
                    "ene",
                    "turn",
                    actor.approvals.revision,
                    &intent,
                ));
                let (response, answered) = tokio::sync::oneshot::channel();
                actor.approvals.pending.insert(
                    "card".into(),
                    crate::approval::Pending {
                        card: w::Approval {
                            id: "card".into(),
                            companion_id: "ene".into(),
                            run_id: "turn".into(),
                            ..Default::default()
                        },
                        intent,
                        response,
                    },
                );
                let dialogue = Dialogue {
                    companion: "ene".into(),
                    turn: "turn".into(),
                    input: "hello".into(),
                    cancel,
                    trigger: Trigger::User,
                    deferred: Default::default(),
                    guide: Default::default(),
                };
                // What a failed turn answers has nothing to withdraw, but its
                // grants go all the same.
                finish_dialogue(actor, &dialogue, Vec::new(), Err(anyhow::anyhow!("boom"))).await?;
                assert!(
                    !actor.conversations.turns.contains_key("ene"),
                    "the turn is over"
                );
                assert!(
                    actor.approvals.for_run.is_empty(),
                    "what it was allowed for goes with it"
                );
                assert!(
                    actor.approvals.pending.is_empty(),
                    "a card for a finished turn is answered no"
                );
                // A withdrawn card falls shut: the wait reads that as a no.
                assert!(
                    !answered.await.unwrap_or(false),
                    "the waiting card is refused"
                );
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[test]
    fn a_queued_notice_reaches_the_dynamic_context_only_once() -> Result<()> {
        let notices = ["work has stalled".to_owned()];
        let context = dynamic(&w::Mind::default(), &[], None, &notices)?;
        assert!(context.contains("\"notices\":[\"work has stalled\"]"));
        let quiet = dynamic(&w::Mind::default(), &[], None, &[])?;
        assert!(!quiet.contains("notices"));
        Ok(())
    }
}
