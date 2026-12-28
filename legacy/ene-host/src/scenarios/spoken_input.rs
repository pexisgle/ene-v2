//! What a spoken turn does with what the speaker says next.
//!
//! A remark that arrives before the companion answered folds into the input
//! nobody answered yet; one that arrives after the turn acted is an input of its
//! own. These tests read what the head was asked for and what the journal kept,
//! which is where the two differ.

use crate::{
    chat::Draft,
    testing::{Kept, Reply, Scripted, TestHost, answers, roles},
};
use anyhow::Result;
use ene_rpc::model_selection::Role;
use std::time::Duration;

const HEAD_REPLY: &str = "調べたところ、明日は晴れのようです。";
const FIRST: &str = "今日は雨だったんだよね";
const NEXT: &str = "そして明日は晴れるって";

/// The person's messages in the journal.
fn users(kept: &[Kept]) -> Vec<&str> {
    let users = kept.iter().filter(|message| message.role == "user");
    users.map(|message| message.text.as_str()).collect()
}

#[tokio::test]
async fn a_remark_made_before_the_answer_folds_into_the_input_nobody_answered_yet() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(
        Role::Dialogue,
        [Reply::say(HEAD_REPLY).after(Duration::from_millis(600))],
    );
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    host.utter(FIRST, None).await?;
    models.until_asked(Role::Dialogue, 1).await?;
    host.utter(NEXT, None).await?;
    host.watch_completed().await?;
    let kept = host.journal().await?;
    assert_eq!(users(&kept), [format!("{FIRST}\n{NEXT}")]);
    assert_eq!(roles(&kept), ["user", "assistant"], "it was answered twice");
    let asked = models.last(Role::Dialogue)?;
    let input = asked.input();
    assert!(input.contains(FIRST) && input.contains(NEXT), "{input}");
    // An answered input stays as it was: what follows is a new one.
    host.utter("ありがとう", None).await?;
    host.watch_completed().await?;
    assert_eq!(users(&host.journal().await?).len(), 2);
    Ok(())
}

/// A turn that called a tool has acted on its input, even if it only read, so
/// what the speaker says next is an input of its own.
#[tokio::test]
async fn a_remark_after_the_turn_called_a_tool_is_a_new_input() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(
        Role::Dialogue,
        [
            Reply::call("memory_search", serde_json::json!({"query": "雨"})),
            Reply::say(HEAD_REPLY).after(Duration::from_millis(600)),
        ],
    );
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    host.utter(FIRST, None).await?;
    // The second request carries the lookup's result: the turn read its
    // memories, which answers nothing on the speaker's behalf.
    models.until_asked(Role::Dialogue, 2).await?;
    host.utter(NEXT, None).await?;
    host.watch_completed().await?;
    let kept = host.journal().await?;
    assert_eq!(users(&kept), [FIRST, NEXT]);
    assert!(roles(&kept).contains(&"action"), "{kept:?}");
    let asked = models.last(Role::Dialogue)?;
    let input = asked.input();
    assert!(input.contains(NEXT) && !input.contains(FIRST), "{input}");
    Ok(())
}

/// How a voice wants its lines written is told to both stages, in place of the
/// guide for a voice that asks for nothing.
#[tokio::test]
async fn a_prompt_carries_the_voices_own_instructions() -> Result<()> {
    const GUIDE: &str = "タグ [laughs] で笑ってください。";
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [Reply::say(HEAD_REPLY)]);
    models.answer(Role::QuickReply, [Reply::say("わかった。")]);
    let mut host = TestHost::with(
        &models,
        &[Role::Dialogue, Role::QuickReply, Role::Synthesis],
    )
    .await?;
    host.speak_as("ene").await?;
    host.call(async |actor| {
        let mut companion = actor.companion("ene").await?;
        companion.voices[0].settings = answers(&[("speech_guide", GUIDE)]);
        actor.put_companion(companion).await
    })
    .await?;
    let written = Draft::of(&host.host, "ene", FIRST.to_owned()).await?;
    models.until_asked(Role::QuickReply, 1).await?;
    host.utter(FIRST, Some(written)).await?;
    host.watch_completed().await?;
    for stage in [Role::QuickReply, Role::Dialogue] {
        let prompt = models.last(stage)?.body.to_string();
        assert!(prompt.contains(GUIDE), "{stage:?}: {prompt}");
        assert!(!prompt.contains(ene_core::speech_guide::PLAIN_TEXT));
    }
    Ok(())
}
