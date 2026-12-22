//! The typed message of a turn that failed before anything answered it.
//!
//! The host journals the person's words before it starts the turn, so a
//! provider that refused, or a companion with no dialogue model, used to leave
//! them behind: the person sent them again and the model read them twice. These
//! tests read what the host takes back, what it keeps, and what the resend
//! costs.

use super::*;

use serde_json::Value;
use std::{sync::atomic::Ordering, time::Duration};

const REQUEST: &str = "画面を見て";
const ANSWER: &str = "見ました。";
const NEXT: &str = "やっぱりやめて";

/// What the dialogue asked last, as the model read it.
fn asked_with(script: &Script<Reply>, input: &str) -> Option<String> {
    script
        .requests
        .lock()
        .iter()
        .rev()
        .find(|request| {
            request["prompt_cache_key"] == DIALOGUE_KEY && request.to_string().contains(input)
        })
        .map(Value::to_string)
}

/// Sends the person's words under the id a client chose for them.
async fn send(host: &Host, message_id: &str, text: &str) -> Result<String> {
    let request = w::SendRequest {
        companion_id: "ene".into(),
        text: text.into(),
        message_id: message_id.into(),
        ..Default::default()
    };
    let receipt = host
        .call(move |actor| Box::pin(actor.send(request)))
        .await?;
    Ok(receipt.id)
}

/// Waits until the model was asked at least `count` times.
async fn asked(script: &Script<Reply>, count: usize) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while script.asked.load(Ordering::SeqCst) < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the model was never asked")?;
    Ok(())
}

#[tokio::test]
async fn a_provider_failure_gives_the_message_back_and_the_resend_is_read_once() -> Result<()> {
    let script = Script::new(&[Reply::Fail, Reply::Say(ANSWER)]);
    let mut fixture = Fixture::start(scripted_chat(script.clone()), &[Role::Dialogue]).await?;
    let first = send(&fixture.host, "client-1", REQUEST).await?;
    let failed = verdict(&mut fixture.host.events).await?;
    assert_eq!(failed.turn_id, first);
    assert_eq!(failed.outcome, w::Outcome::Failed);
    assert_eq!(failed.retracted_text.as_deref(), Some(REQUEST));
    assert!(
        journalled(&fixture.host).await?.is_empty(),
        "the words are not left behind"
    );

    // The acceptance went with the message, so the same id is a new turn.
    let again = send(&fixture.host, "client-1", REQUEST).await?;
    assert_ne!(again, first, "the retracted message was accepted again");
    let completed = verdict(&mut fixture.host.events).await?;
    assert_eq!(completed.turn_id, again);
    assert_eq!(completed.outcome, w::Outcome::Completed);
    assert_eq!(completed.retracted_text, None);
    let kept = journalled(&fixture.host).await?;
    assert_eq!(
        kept,
        [
            ("user".to_owned(), REQUEST.to_owned()),
            ("assistant".to_owned(), ANSWER.to_owned())
        ]
    );
    let request = asked_with(&script, REQUEST).context("the resend reached no model")?;
    assert_eq!(
        request.matches(REQUEST).count(),
        1,
        "the model read the words once: {request}"
    );
    fixture.finish().await?;
    Ok(())
}

#[tokio::test]
async fn a_failure_after_a_journalled_call_keeps_the_message() -> Result<()> {
    let script = Script::new(&[
        Reply::Call("work", r#"{"action":"start","instruction":"画面を見る"}"#),
        Reply::Fail,
    ]);
    let mut fixture = Fixture::start(scripted_chat(script.clone()), &[Role::Dialogue]).await?;
    let first = send(&fixture.host, "client-1", REQUEST).await?;
    let failed = verdict(&mut fixture.host.events).await?;
    assert_eq!(failed.turn_id, first);
    assert_eq!(failed.outcome, w::Outcome::Failed);
    assert_eq!(
        failed.retracted_text, None,
        "a turn that called a tool keeps what it answered"
    );
    let kept: Vec<String> = journalled(&fixture.host)
        .await?
        .into_iter()
        .map(|(role, _)| role)
        .collect();
    assert_eq!(kept, ["user", "action"]);
    fixture.finish().await?;
    Ok(())
}

#[tokio::test]
async fn a_superseded_turn_keeps_its_message() -> Result<()> {
    let script = Script::new(&[Reply::Hold, Reply::Say(ANSWER)]);
    let mut fixture = Fixture::start(scripted_chat(script.clone()), &[Role::Dialogue]).await?;
    let first = send(&fixture.host, "client-1", REQUEST).await?;
    asked(&script, 1).await?;
    let second = send(&fixture.host, "client-2", NEXT).await?;

    let stopped = verdict(&mut fixture.host.events).await?;
    assert_eq!(stopped.turn_id, first);
    assert_eq!(stopped.outcome, w::Outcome::Stopped);
    assert_eq!(stopped.retracted_text, None);
    let completed = verdict(&mut fixture.host.events).await?;
    assert_eq!(completed.turn_id, second);
    assert_eq!(completed.outcome, w::Outcome::Completed);

    let kept: Vec<(String, String)> = journalled(&fixture.host).await?;
    assert_eq!(
        kept,
        [
            ("user".to_owned(), REQUEST.to_owned()),
            ("user".to_owned(), NEXT.to_owned()),
            ("assistant".to_owned(), ANSWER.to_owned())
        ],
        "both messages stay in the order they were said"
    );
    fixture.finish().await?;
    Ok(())
}

#[tokio::test]
async fn a_message_answered_by_no_dialogue_model_comes_back() -> Result<()> {
    let mut host = TestHost::new().await?;
    let first = send(&host, "client-1", REQUEST).await?;
    let failed = verdict(&mut host.events).await?;
    assert_eq!(failed.turn_id, first);
    assert_eq!(failed.outcome, w::Outcome::Failed);
    assert_eq!(failed.retracted_text.as_deref(), Some(REQUEST));
    assert!(
        journalled(&host).await?.is_empty(),
        "the words are not left behind"
    );
    host.stop().await?;
    Ok(())
}
