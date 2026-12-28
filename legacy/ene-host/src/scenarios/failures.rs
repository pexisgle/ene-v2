//! The typed message of a turn that failed before anything answered it.
//!
//! The message goes back to whoever sent it: it leaves the history, so sending it
//! again is answered once and read once. A turn that did something, or that a
//! later message replaced, keeps what it was asked.

use crate::testing::{Reply, Scripted, TestHost, lines, roles};
use anyhow::Result;
use ene_rpc::{self as w, ErrorReason, model_selection::Role};

const REQUEST: &str = "画面を見て";
const ANSWER: &str = "見ました。";
const NEXT: &str = "やっぱりやめて";

/// Why a turn failed, and the words it gave back.
fn gave_back(turn: &w::TurnState) -> (Option<ErrorReason>, Option<&str>) {
    let failure = turn.failure.as_option();
    let reason = failure.and_then(|failure| failure.reason?.as_known());
    let words = failure.and_then(|failure| failure.retracted_text.as_deref());
    (reason, words)
}

#[tokio::test]
async fn a_provider_failure_gives_the_message_back_and_the_resend_is_read_once() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [Reply::refuse(), Reply::say(ANSWER)]);
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let first = host.say_as("client-1", REQUEST).await?;
    let failed = host.watch().await?;
    assert_eq!(failed.turn.turn_id, first);
    assert_eq!(failed.turn.outcome, w::Outcome::Failed);
    assert_eq!(
        gave_back(&failed.turn),
        (
            Some(ErrorReason::ProviderRejectedCredentials),
            Some(REQUEST)
        )
    );
    assert!(
        host.journal().await?.is_empty(),
        "the words are not left behind"
    );

    // The acceptance went with the message, so the same id is a new turn.
    let again = host.say_as("client-1", REQUEST).await?;
    assert_ne!(again, first, "the retracted message was accepted again");
    let completed = host.watch().await?;
    assert_eq!(completed.turn.turn_id, again);
    assert_eq!(completed.turn.outcome, w::Outcome::Completed);
    assert!(completed.turn.failure.is_unset());
    assert_eq!(
        lines(&host.journal().await?),
        [("user", REQUEST), ("assistant", ANSWER)]
    );
    let prompt = models.last(Role::Dialogue)?.body.to_string();
    assert_eq!(prompt.matches(REQUEST).count(), 1, "{prompt}");
    Ok(())
}

#[tokio::test]
async fn a_failure_after_a_journalled_call_keeps_the_message() -> Result<()> {
    let models = Scripted::start().await?;
    let start = serde_json::json!({"action": "start", "instruction": "画面を見る"});
    models.answer(
        Role::Dialogue,
        [Reply::call("work", start), Reply::refuse()],
    );
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let first = host.say_as("client-1", REQUEST).await?;
    let failed = host.watch().await?;
    assert_eq!(failed.turn.turn_id, first);
    assert_eq!(failed.turn.outcome, w::Outcome::Failed);
    assert_eq!(
        gave_back(&failed.turn).1,
        None,
        "a turn that called a tool keeps what it answered"
    );
    let kept = host.journal().await?;
    assert_eq!(roles(&kept), ["user", "action"]);
    Ok(())
}

#[tokio::test]
async fn a_superseded_turn_keeps_its_message() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [Reply::hold(), Reply::say(ANSWER)]);
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let first = host.say_as("client-1", REQUEST).await?;
    models.until_asked(Role::Dialogue, 1).await?;
    let second = host.say_as("client-2", NEXT).await?;

    let stopped = host.watch().await?;
    assert_eq!(stopped.turn.turn_id, first);
    assert_eq!(stopped.turn.outcome, w::Outcome::Stopped);
    let completed = host.watch().await?;
    assert_eq!(completed.turn.turn_id, second);
    assert_eq!(completed.turn.outcome, w::Outcome::Completed);

    assert_eq!(
        lines(&host.journal().await?),
        [("user", REQUEST), ("user", NEXT), ("assistant", ANSWER)],
        "both messages stay in the order they were said"
    );
    Ok(())
}

#[tokio::test]
async fn a_message_answered_by_no_dialogue_model_comes_back() -> Result<()> {
    let mut host = TestHost::new().await?;
    let asked = host.say_as("client-1", REQUEST).await?;
    let failed = host.watch().await?;
    assert_eq!(
        failed.turn.turn_id, asked,
        "the receipt names the turn that answers the message"
    );
    assert_eq!(failed.turn.outcome, w::Outcome::Failed);
    assert_eq!(
        gave_back(&failed.turn),
        (Some(ErrorReason::ModelUnassigned), Some(REQUEST))
    );
    assert!(
        host.journal().await?.is_empty(),
        "the words are not left behind"
    );
    Ok(())
}
