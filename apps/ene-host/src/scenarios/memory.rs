//! What a companion remembers, and what it reads back.
//!
//! Recall is what reaches the prompt, search is what a person may look through,
//! and the embeddings behind both are asked of a provider that may fail. These
//! tests read what memory answers when a provider does, and what it answers when
//! one does not.

use crate::{
    memory::{change, erase, recall, search},
    testing::{
        Reply, Scripted, TestActor, TestHost, correct, erasure, forget, found, looking_for,
        remember,
    },
    work::runs,
};
use anyhow::Result;
use ene_rpc::{self as w, model_selection::Role};
use std::time::Duration;

/// A fact important enough to reach every prompt.
const PINNED: &str = "the person is allergic to nuts";

/// A provider that fails, late enough for something to happen while it is asked.
fn a_late_refusal() -> Reply {
    Reply::refuse().after(Duration::from_secs(2))
}

#[tokio::test]
async fn a_forgotten_memory_is_found_until_it_is_erased() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let memory = change(actor, remember("Hiking in alpine forests", 10)).await?;
    change(actor, forget(&memory)).await?;
    assert_eq!(recall(&actor.db, "ene", "alpine", None).await?, []);
    assert_eq!(found(actor, "alpine").await?.len(), 1);
    erase(actor, erasure(&memory)).await?;
    assert_eq!(found(actor, "alpine").await?, []);
    Ok(())
}

#[tokio::test]
async fn a_corrected_memory_is_found_and_no_longer_recalled() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let old = change(actor, remember("旧好物はメロンソーダ", 5)).await?;
    let new = change(actor, correct(&old, "新しい好物は苺ミルク")).await?;
    let recalled = recall(&actor.db, "ene", "メロンソーダ", None).await?;
    assert!(recalled.iter().all(|memory| memory.id != old.id));
    let kept = found(actor, "メロンソーダ").await?;
    let kept: Vec<_> = kept
        .iter()
        .map(|memory| (&memory.id, &memory.superseded_by))
        .collect();
    assert_eq!(kept, [(&old.id, &new.id)]);
    assert_eq!(found(actor, "苺ミルクは好き？").await?, [new]);
    Ok(())
}

/// The memory is erased while the embedding that would have carried it is still in
/// flight, so only a second look can keep it out of the prompt.
#[tokio::test]
async fn a_memory_erased_while_a_turn_recalls_never_reaches_the_prompt() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Embedding, [a_late_refusal()]);
    models.answer(Role::Dialogue, [Reply::say("こんにちは。")]);
    let mut host = TestHost::with(&models, &[Role::Dialogue, Role::Embedding]).await?;
    let memory = host.call(async |actor| change(actor, remember(PINNED, 10)).await);
    let memory = memory.await?;
    host.say("Hello").await?;
    models.until_asked(Role::Embedding, 1).await?;
    host.call(async move |actor| erase(actor, erasure(&memory)).await)
        .await?;
    host.watch().await?;
    let prompt = models.last(Role::Dialogue)?.body.to_string();
    assert!(
        prompt.contains("Hello") && !prompt.contains(PINNED),
        "{prompt}"
    );
    Ok(())
}

/// A search waits for its provider on its own, so the host goes on: a run is
/// stopped at once. Once the provider fails, the words find what they can.
#[tokio::test]
async fn a_run_is_stopped_while_a_search_waits_for_its_provider() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Embedding, [a_late_refusal()]);
    let host = TestHost::with(&models, &[Role::Dialogue, Role::Embedding]).await?;
    host.call(async |actor| change(actor, remember(PINNED, 10)).await)
        .await?;
    let submitted = host.work("summarize the notes").await?;
    let searching = tokio::spawn({
        let host = host.host.clone();
        async move { search(&host, looking_for(PINNED)).await }
    });
    models.until_asked(Role::Embedding, 1).await?;
    host.call(async move |actor| {
        assert!(actor.is_running("ene", &submitted.run));
        actor.stop_session(&submitted.session, None).await?;
        assert!(!actor.is_running("ene", &submitted.run), "it may still act");
        let kept = runs::all(&mut *actor.db.acquire().await?).await?;
        assert_eq!(
            kept[0].state,
            w::WorkState::Running,
            "its end is not kept yet"
        );
        Ok(())
    })
    .await?;
    assert!(!searching.is_finished(), "the search waited for nobody");
    assert_eq!(searching.await??.items.len(), 1);
    Ok(())
}
