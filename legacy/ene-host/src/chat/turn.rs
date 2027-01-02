//! One turn from its start to what the history keeps of it.
//!
//! Nothing here touches the actor directly. A turn owns clones of what it needs
//! and reaches the single actor through `Host::call`, which is what keeps a long
//! generation off the actor thread.

use super::{
    Cause, Dialogue, Turn,
    delivery::Delivery,
    draft::{Draft, QuickReply},
    new_message,
    plan::{Plan, head_input},
    tools::{dialogue_tools, execute_tool},
};
use crate::{
    actor::{Actor, Host},
    agent::{Agent, Ask, Step, TurnUsage},
    error::{Reason, rejection},
    inbox, journal,
    memory::{self, Meaning},
    model::Model,
    tools::Toolset,
    voice::latency::Milestone,
};
use anyhow::{Context as _, Result};
use ene_core::{conversation::Role, text::truncate};
use ene_rpc as w;
use rig_core::message::ToolCall;
use std::{sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::task::AbortOnDropHandle;

/// The tool rounds a dialogue turn may take before it must answer: a turn that
/// acts on the screen needs a few, and one that only talks needs none.
const TOOL_ROUNDS: usize = 8;
/// How long the quick reply may take. One that misses this is no longer quick,
/// so the head answers without it.
const QUICK_REPLY_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long the head waits to learn what its input means before it recalls by
/// the words alone.
const MEANING_TIMEOUT: Duration = Duration::from_millis(250);

/// Replaces the companion's turn with `dialogue`. It cannot fail: whatever goes
/// wrong afterwards ends the turn it started.
pub(super) async fn start(actor: &mut Actor, dialogue: Dialogue, draft: Option<Draft>) {
    actor.cancel_turn(&dialogue.companion).await;
    let dialogue = Arc::new(dialogue);
    actor
        .conversations
        .turns
        .insert(dialogue.companion.clone(), Turn::new(Arc::clone(&dialogue)));
    actor.turn_state(&dialogue, w::Outcome::Running, None);
    let host = actor.host.clone();
    actor.jobs.spawn(async move {
        let answer = Box::pin(answer(&host, &dialogue, draft)).await;
        let _stopping = host
            .call(async move |actor| {
                finish(actor, &dialogue, answer).await;
                Ok(())
            })
            .await;
    });
}

/// What a turn answered: what it said, the memories its prompt carried, and
/// what it cost.
struct Answer {
    said: Option<String>,
    memories: Vec<w::Memory>,
    usage: TurnUsage,
}

/// Everything the head answers with.
struct Ready<'a> {
    plan: Arc<Plan>,
    delivery: Delivery<'a>,
    opening: Opening,
    model: Model,
    tools: Toolset,
    memories: Vec<w::Memory>,
}

/// What the quick reply leaves to the head: the words it said, and the calls it
/// asked for with the tools they belong to.
#[derive(Default)]
struct Opening {
    said: Option<String>,
    calls: Vec<ToolCall>,
    tools: Toolset,
}

/// Answers one turn. The head always answers, after the quick reply when the
/// turn opens with one.
async fn answer(host: &Host, dialogue: &Arc<Dialogue>, draft: Option<Draft>) -> Result<Answer> {
    // Until the head's own request, a cancelled turn drops what it was doing.
    let ready = dialogue
        .cancel
        .run_until_cancelled(prepare(host, dialogue, draft))
        .await;
    let Ready {
        plan,
        delivery,
        opening,
        model,
        tools,
        memories,
    } = ready.context("the turn was cancelled")??;
    let dynamic = plan.context.dynamic(&memories);
    let input = head_input(&dialogue.input, opening.said.as_deref());
    let ask = Ask {
        prompt: plan.context.prompt(&dynamic, &input),
        tools: tools.definitions(),
        rounds: TOOL_ROUNDS,
        max_tokens: None,
    };
    let agent = Agent::new(&model, ask)?;
    let (answered, ()) = tokio::join!(
        converse(host, dialogue, &tools, delivery, agent),
        gesture(host, dialogue, &opening),
    );
    let (said, usage) = answered?;
    Ok(Answer {
        said,
        memories,
        usage,
    })
}

/// Drives the head until it answers: what it says before a call is kept before
/// the call runs, and its calls run in order.
///
/// It takes the delivery, so the utterance ends with the answer and waits for no
/// gesture of the opening.
async fn converse(
    host: &Host,
    dialogue: &Arc<Dialogue>,
    tools: &Toolset,
    mut delivery: Delivery<'_>,
    mut agent: Agent<'_>,
) -> Result<(Option<String>, TurnUsage)> {
    loop {
        let (written, deltas) = mpsc::unbounded_channel();
        // Only the writing ends with a cancelled turn: a call that has started
        // runs to its end.
        let (step, said) = tokio::join!(
            dialogue
                .cancel
                .run_until_cancelled(agent.step(Some(written))),
            delivery.deliver(deltas, Milestone::HeadText),
        );
        match step.context("the turn was cancelled")?? {
            Step::Answer(_) => return Ok((said, agent.usage())),
            Step::Again => delivery.retract().await,
            Step::Act(calls) => {
                delivery.keep(said).await;
                for call in calls {
                    let output = execute_tool(host, dialogue, tools, &call).await;
                    agent.result(&call, output);
                }
            }
        }
    }
}

/// Reads the plan and takes the draft, then makes everything the head needs
/// while the quick reply opens the turn.
async fn prepare<'a>(
    host: &'a Host,
    dialogue: &'a Arc<Dialogue>,
    draft: Option<Draft>,
) -> Result<Ready<'a>> {
    let plan = Arc::new(read_plan(host, dialogue).await?);
    let drafted = draft.filter(|draft| draft.answers(dialogue));
    dialogue
        .clock
        .reached(Milestone::Drafted(drafted.is_some()));
    let draft = drafted.unwrap_or_else(|| Draft::start(host, &plan));
    let mut delivery = Delivery::new(host, dialogue, &plan);
    let (opening, model, tools, memories) = tokio::join!(
        open(&mut delivery, draft.quick_reply),
        plan.head.open(),
        tools(host, dialogue),
        remember(&plan, dialogue, draft.meaning),
    );
    Ok(Ready {
        opening,
        model: model?,
        tools: tools?,
        memories: memories?,
        delivery,
        plan,
    })
}

async fn read_plan(host: &Host, dialogue: &Arc<Dialogue>) -> Result<Plan> {
    let dialogue = Arc::clone(dialogue);
    host.call(async move |actor| {
        let Dialogue {
            companion,
            turn,
            input,
            cause,
            ..
        } = &*dialogue;
        Plan::read(actor, companion, turn, input, *cause).await
    })
    .await
}

/// Opens the turn with the quick reply. One that is late, fails or writes a tool
/// call as words is taken back and leaves nothing.
async fn open(delivery: &mut Delivery<'_>, quick_reply: Option<QuickReply>) -> Opening {
    let Some(QuickReply { deltas, written }) = quick_reply else {
        return Opening::default();
    };
    let answered = timeout(QUICK_REPLY_TIMEOUT, async {
        let (said, written) =
            tokio::join!(delivery.deliver(deltas, Milestone::QuickReplyText), written);
        let (calls, tools) = written??;
        Ok(Opening { said, calls, tools })
    });
    match answered.await.map_err(anyhow::Error::from).flatten() {
        Ok(opening) => {
            delivery.keep(opening.said.clone()).await;
            opening
        }
        Err(error) => {
            tracing::debug!(%error, "the quick reply was taken back");
            delivery.retract().await;
            Opening::default()
        }
    }
}

/// The dialogue's own tools, then the device capabilities it may call.
async fn tools(host: &Host, dialogue: &Dialogue) -> Result<Toolset> {
    let mut tools = Toolset::default();
    tools.extend(dialogue_tools(dialogue.cause)?);
    tools.extend(crate::tools::devices(host, &dialogue.companion, true).await?);
    Ok(tools)
}

/// What the head remembers: by what its input means when that is known in time,
/// and by its words in any case.
async fn remember(
    plan: &Plan,
    dialogue: &Dialogue,
    meaning: AbortOnDropHandle<Option<Meaning>>,
) -> Result<Vec<w::Memory>> {
    let meaning = match timeout(MEANING_TIMEOUT, meaning).await {
        Ok(Ok(meaning)) => meaning,
        _ => None,
    };
    let memories = memory::recall(
        &plan.db,
        &dialogue.companion,
        &dialogue.input,
        meaning.as_ref(),
    )
    .await?;
    dialogue.clock.reached(Milestone::Recalled);
    Ok(memories)
}

/// Runs the calls the quick reply asked for, through the path every call of the
/// turn takes.
async fn gesture(host: &Host, dialogue: &Arc<Dialogue>, opening: &Opening) {
    for call in &opening.calls {
        let run = execute_tool(host, dialogue, &opening.tools, call).await;
        if let Err(error) = run {
            tracing::debug!(%error, "the quick reply's tool call was refused");
        }
    }
}

/// Ends one turn: what it answered is journalled whole, or the person is told
/// why it could not answer. The turn is over either way, so nothing here keeps
/// the rest from happening. A turn something else replaced has ended already.
async fn finish(actor: &mut Actor, dialogue: &Arc<Dialogue>, answer: Result<Answer>) {
    if !actor.is_current_turn(dialogue) {
        return;
    }
    let kept = match answer {
        Ok(answer) => {
            let usage = answer.usage;
            persist(actor, dialogue, answer).await.map(|()| usage)
        }
        Err(error) => Err(error),
    };
    actor.conversations.turns.remove(&dialogue.companion);
    actor.end_approvals(dialogue).await;
    match kept {
        Ok(usage) => {
            actor.turn_state(dialogue, w::Outcome::Completed, None);
            let reflected = memory::reflection::after_turn(actor, &dialogue.companion, usage).await;
            if let Err(error) = reflected {
                tracing::warn!(%error, "the reflection after a turn was not started");
            }
        }
        Err(error) => {
            let failure = failure(actor, dialogue, &error).await;
            actor.turn_state(dialogue, w::Outcome::Failed, Some(failure));
        }
    }
}

/// Journals a finished turn whole: the memories its prompt carried, what it
/// said, and the inbox entry it answered, in one transaction that nothing is
/// published before. A silent answer answers its entry too.
async fn persist(actor: &mut Actor, dialogue: &Dialogue, answer: Answer) -> Result<()> {
    let companion = &dialogue.companion;
    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
    journal::inject(&mut tx, companion, &dialogue.turn, &answer.memories).await?;
    let entries = match &answer.said {
        Some(said) => {
            let reply = new_message(&dialogue.turn, Role::Assistant, said.clone());
            journal::append_turn(&mut tx, companion, dialogue.trigger(), reply).await?
        }
        None => Vec::new(),
    };
    inbox::take(&mut tx, &dialogue.turn).await?;
    tx.commit().await?;
    actor.publish(companion, &entries);
    if let Some(said) = &answer.said {
        let line = truncate(said, 512).to_owned();
        crate::companion::reactions::react(actor, companion, Some(line));
    }
    Ok(())
}

/// What a failed turn tells the person: why it failed, and the typed message it
/// did not answer, which it takes back so they can send it again.
///
/// Another attempt at an inbox entry says nothing, since the first one did. The
/// journal keeps a message that a reply, a tool call or a newer message follows.
async fn failure(actor: &Actor, dialogue: &Dialogue, error: &anyhow::Error) -> w::TurnFailure {
    tracing::warn!(%error, "a turn failed");
    let reason = rejection(error).map_or(Reason::Unspecified, |rejected| rejected.0);
    let read = async {
        let mut db = actor.db.acquire().await?;
        let told = inbox::retried(&mut db, &dialogue.turn).await?;
        let retracted = match dialogue.cause {
            Cause::Typed => journal::retract(&mut db, &dialogue.companion, &dialogue.turn).await?,
            Cause::Spoken { .. } | Cause::Event | Cause::Schedule => None,
        };
        anyhow::Ok((told, retracted))
    };
    let (told, retracted_text) = read.await.unwrap_or_else(|error| {
        tracing::warn!(%error, "the message of a failed turn was not taken back");
        (false, None)
    });
    w::TurnFailure {
        reason: (!told).then(|| reason.into()),
        retracted_text,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestActor, accept_writes, column, heard, refuse_writes, turn, waiting};
    use ene_core::policy::{Grant, PermissionIntent};

    /// A finished turn takes its grant and its cards with it, whatever it
    /// answered.
    #[tokio::test]
    async fn a_finished_turn_takes_its_grant_and_its_cards_with_it() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let operation = turn(actor, "ene", "turn");
        let intent = PermissionIntent::new("workspace/local", "work.write", Default::default())?;
        let grant = Grant::of("ene", &operation.scope, &intent);
        actor.approvals.allow(grant.clone());
        let answered = crate::approval::ask(actor, &operation, intent).await?;
        let dialogue = actor.conversations.turns["ene"].dialogue.clone();
        // What a failed turn answers has nothing to withdraw, but its grants go
        // all the same.
        finish(actor, &dialogue, Err(anyhow::anyhow!("boom"))).await;
        assert!(
            !actor.conversations.turns.contains_key("ene"),
            "the turn is over"
        );
        assert!(
            !actor.approvals.allows(&grant),
            "what it was allowed for goes with it"
        );
        assert!(
            actor.approvals.cards().next().is_none(),
            "a card for a finished turn is answered no"
        );
        // A withdrawn card falls shut: the wait reads that as a no.
        assert!(
            !answered.await.unwrap_or(false),
            "the waiting card is refused"
        );
        Ok(())
    }

    /// Whatever fails while a turn ends, the turn is over and the clients hear it.
    #[tokio::test]
    async fn a_turn_ends_even_when_nothing_of_it_can_be_written() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let dialogue = heard(actor, "ene", "turn", Cause::Typed, "hello");
        let mut events = actor.events.subscribe();
        actor.db.close().await;
        finish(actor, &dialogue, Ok(answer(Some("hi"), &[]))).await;
        assert!(actor.conversations.turns.is_empty(), "the turn is over");
        let ended = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(event.payload, Some(w::event::Payload::Turn(turn))
                if turn.turn_id == "turn" && turn.outcome == w::Outcome::Failed)
        });
        assert!(ended, "the clients were not told");
        Ok(())
    }

    /// The turn of a scheduled request, whose id is its inbox entry's.
    async fn scheduled(actor: &mut Actor) -> Result<Arc<Dialogue>> {
        const REQUEST: &str = "look at the notes";
        let event = ene_core::event::Event::ScheduleDue {
            instruction: REQUEST.into(),
        };
        let turn = waiting(actor, "evening", event).await?;
        Ok(heard(actor, "ene", &turn, Cause::Schedule, REQUEST))
    }

    fn answer(said: Option<&str>, memories: &[w::Memory]) -> Answer {
        Answer {
            said: said.map(Into::into),
            memories: memories.to_vec(),
            usage: TurnUsage {
                budget: 1,
                tokens: 1,
            },
        }
    }

    /// What the history, the injections and the inbox hold.
    async fn kept(actor: &Actor) -> Result<(i64, i64, i64)> {
        let db = &actor.db;
        Ok((
            column(db, "SELECT count(*) FROM conversation_messages").await?[0],
            column(db, "SELECT count(*) FROM conversation_injections").await?[0],
            column(db, "SELECT count(*) FROM inbox").await?[0],
        ))
    }

    /// A finished turn answers the inbox and is in the history with what the
    /// prompt injected, or it is in none of it: the reply, its trigger, the
    /// memories and the acknowledgement share one transaction.
    #[tokio::test]
    async fn a_finished_turn_is_journalled_whole_or_not_at_all() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let dialogue = scheduled(actor).await?;
        let memories = [w::Memory {
            id: "memory-a".into(),
            revision: 3,
            ..Default::default()
        }];
        let answered = || answer(Some("the reply"), &memories);
        // One statement of the turn fails, so the transaction takes back what
        // the earlier ones already wrote.
        refuse_writes(
            &actor.db,
            "INSERT ON conversation_messages WHEN new.role='assistant'",
        )
        .await?;
        assert!(persist(actor, &dialogue, answered()).await.is_err());
        assert_eq!(
            kept(actor).await?,
            (0, 0, 1),
            "no reply, no trigger and no memory, and the entry still waits"
        );

        accept_writes(&actor.db).await?;
        persist(actor, &dialogue, answered()).await?;
        assert_eq!(
            kept(actor).await?,
            (2, 1, 0),
            "the trigger, the reply and the memories arrive, and the entry goes"
        );
        let written: Vec<(String, String)> =
            sqlx::query_as("SELECT role,text FROM conversation_messages ORDER BY position")
                .fetch_all(&actor.db)
                .await?;
        assert_eq!(
            written,
            [
                ("trigger".to_owned(), "look at the notes".to_owned()),
                ("assistant".to_owned(), "the reply".to_owned())
            ]
        );
        Ok(())
    }

    /// A turn that said nothing keeps no reply, and answers the inbox entry it
    /// was started for all the same.
    #[tokio::test]
    async fn a_silent_reply_keeps_no_message_and_still_answers_the_inbox() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let dialogue = scheduled(actor).await?;
        persist(actor, &dialogue, answer(None, &[])).await?;
        assert_eq!(kept(actor).await?, (0, 0, 0), "a silent turn keeps nothing");
        Ok(())
    }
}
