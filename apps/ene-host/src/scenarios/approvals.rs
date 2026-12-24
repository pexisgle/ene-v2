//! What the person allows, and how long an allowance lasts.
//!
//! A call that changes something is offered as a card, and the answer to that
//! card is bound to the exact receiver, arguments and device the call named. These
//! tests read what the host asks, what an answer saves, and what it refuses.

use crate::{
    actor::Actor,
    approval::{answer, ask},
    error::ApiError,
    testing::{
        DEVICE, TestActor, TestHost, activate, connect, gesture, refusal, run, turn, waiting,
    },
};
use anyhow::{Context as _, Result};
use connectrpc::ErrorCode;
use ene_core::{event::Event, policy::PermissionIntent};
use ene_rpc::{self as w, RuleEffect, approval_answer::Choice, event::Payload};
use serde_json::json;

/// The capability a dispatch is bound to.
const CAPABILITY: &str = "body.motion";

/// A call that writes a note.
fn write_note() -> Result<PermissionIntent> {
    let note = serde_json::from_value(json!({"text": "a note"}))?;
    PermissionIntent::new("fixture", "write_note", note)
}

#[tokio::test]
async fn always_allow_answers_the_card_and_saves_an_allow_rule() -> Result<()> {
    let mut host = TestHost::new().await?;
    let operation = run(&host).await?;
    let asking = tokio::spawn({
        let (host, operation) = (host.host.clone(), operation.clone());
        async move { host.authorize(&operation, write_note()?).await }
    });
    let card = host.next_card().await?;
    assert_eq!(card.operation, "write_note");
    host.answer(&card, Choice::AlwaysAllow).await?;
    asking.await??;
    let again = host.answer(&card, Choice::AlwaysAllow).await;
    let again = again.expect_err("a card is answered once");
    let refused = again.downcast_ref::<ApiError>().map(|error| error.0);
    assert_eq!(refused, Some(ErrorCode::NotFound));
    // The saved rule lets the next identical operation through without a card.
    host.authorize(&operation, write_note()?).await?;
    let settings = host.call(async |actor| actor.settings().await).await?;
    let effects = settings.rules.iter().map(|rule| rule.effect);
    assert!(effects.eq([RuleEffect::Allow]), "{:?}", settings.rules);
    Ok(())
}

#[tokio::test]
async fn a_recreated_rule_takes_a_new_revision_and_a_stale_write_is_refused() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let reading = |effect: RuleEffect| w::Rule {
        operation: "work.read".into(),
        effect: effect.into(),
        ..Default::default()
    };
    let old = actor.put_rule(reading(RuleEffect::Allow)).await?;
    let delete = w::Id {
        id: old.id.clone(),
        ..Default::default()
    };
    actor.delete_rule(delete.clone()).await?;
    actor.delete_rule(delete).await?;
    let replacement = actor.put_rule(reading(RuleEffect::Deny)).await?;
    assert_eq!(old.id, replacement.id);
    assert_ne!(old.revision, replacement.revision);
    let stale = actor.put_rule(reading(RuleEffect::Allow)).await;
    assert!(stale.is_err(), "it was based on an older revision");
    let kept = actor.settings().await?.rules;
    assert_eq!(kept, std::slice::from_ref(&replacement));
    let current = w::Rule {
        revision: replacement.revision,
        ..reading(RuleEffect::Allow)
    };
    let last = actor.put_rule(current).await?;
    assert_eq!(actor.settings().await?.rules, [last]);
    Ok(())
}

/// A person allows the call they saw. A device that describes the same capability
/// differently by then would run something else, so it is sent nothing.
#[tokio::test]
async fn a_device_dispatch_runs_only_the_approved_call() -> Result<()> {
    let mut host = TestHost::new().await?;
    host.device(vec![gesture()]).await?;
    let operation = host
        .call(async |actor| Ok(turn(actor, "ene", "turn")))
        .await?;
    host.rule(RuleEffect::Ask, CAPABILITY).await?;
    let running = tokio::spawn({
        let host = host.host.clone();
        async move {
            let window = serde_json::from_value(json!({"window": "current"}))?;
            host.run_device(&operation, CAPABILITY.into(), window).await
        }
    });
    let card = host.next_card().await?;
    assert_eq!(card.arguments_json, r#"{"window":"current"}"#);
    host.call(async |actor| {
        let changed = w::Capability {
            title: "move another body".into(),
            ..gesture()
        };
        connect(actor, DEVICE, vec![changed]).await
    })
    .await?;
    host.answer(&card, Choice::Allow).await?;
    assert_eq!(
        refusal(running.await?),
        "device capability changed after approval"
    );
    let sent = host.call(async |actor| Ok(actor.operations.ids())).await?;
    assert!(sent.is_empty(), "the device was sent {sent:?}");
    Ok(())
}

#[tokio::test]
async fn cancelling_dialogue_removes_its_pending_approval_and_publishes_the_snapshot() -> Result<()>
{
    let actor = &mut TestActor::new().await?;
    connect(actor, DEVICE, vec![gesture()]).await?;
    let generation = activate(actor, "ene", DEVICE).await?.generation;
    let turn = turn(actor, "ene", "dialogue");
    let action = PermissionIntent::new("device", CAPABILITY, Default::default())?
        .on_device(DEVICE, generation);
    let mut pending = ask(actor, &turn, action).await?;
    assert_eq!(actor.snapshot().await?.approvals.len(), 1);
    let mut events = actor.events.subscribe();
    actor.cancel_turn("ene").await;
    assert!(turn.cancel.is_cancelled());
    assert!(actor.approvals.cards().next().is_none());
    assert!(matches!(
        pending.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(event.payload, Some(Payload::Snapshot(snapshot)) if snapshot.approvals.is_empty())
    }));
    Ok(())
}

/// Only the card still waiting for its answer is told to the companion. One the
/// person answered, and one the last host forgot, since cards live in memory
/// only, start no turn.
#[tokio::test]
async fn an_approval_event_whose_card_is_gone_is_dropped_without_a_turn() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let answered = raise(actor).await?;
    let denial = w::ApprovalAnswer {
        id: answered,
        choice: Choice::Deny.into(),
        ..Default::default()
    };
    answer(actor, denial).await?;
    let forgotten = Event::ApprovalPending {
        operation: "write_note".into(),
    };
    waiting(actor, "before-restart", forgotten).await?;
    let open = raise(actor).await?;
    crate::inbox::deliver(actor).await?;
    let left: Vec<(String, i64)> = sqlx::query_as("SELECT source, attempts FROM inbox")
        .fetch_all(&actor.db)
        .await?;
    assert_eq!(left, [(open, 1)]);
    Ok(())
}

/// Raises the card of a run that writes a note, and answers its id.
async fn raise(actor: &mut Actor) -> Result<String> {
    let running = actor.test_run("ene");
    let _answer = ask(actor, &running, write_note()?).await?;
    let mut cards = actor.approvals.cards();
    Ok(cards.next().context("no card was raised")?.id.clone())
}
