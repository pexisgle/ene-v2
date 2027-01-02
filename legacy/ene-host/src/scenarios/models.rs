//! Which model serves which role, and what an assignment may say.
//!
//! A companion follows the host's choices unless it names one of its own, and an
//! assignment carries only what its model declares. These tests read what the
//! host answers when nobody named a model, what a companion's own choice covers,
//! and what saves and what is refused.

use crate::{
    actor::Actor,
    error::{Reason, Rejected, rejection},
    store,
    testing::{TestActor, answers, assign, choose, selection},
};
use anyhow::Result;
use ene_rpc::model_selection::Role;

/// The endpoint of a provider nothing serves, which a test about assignments
/// never reaches.
const UNREACHABLE: &str = "http://127.0.0.1:9/v1";

/// Answers one setting of the dialogue model.
async fn answer(actor: &mut Actor, key: &str, value: &str) -> Result<()> {
    let settings = answers(&[(key, value)]);
    choose(actor, Role::Dialogue, |model| model.settings = settings).await
}

/// The model that serves `role` for `ene`.
async fn serving(actor: &Actor, role: Role) -> Result<String> {
    let companion = actor.companion("ene").await?;
    let assigned = actor.assigned(Some(&companion), role).await?;
    assert_eq!(assigned.selection.role, role, "it serves another role");
    Ok(assigned.selection.model)
}

/// A companion that names no model of its own answers with the host's, in every
/// role it is asked for.
#[tokio::test]
async fn a_companion_without_models_answers_with_the_hosts() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let named = [Role::Dialogue, Role::Work, Role::Policy];
    assign(actor, UNREACHABLE, &named).await?;
    // Reflection and perception follow the dialogue nobody else was named for.
    for role in named
        .into_iter()
        .chain([Role::Reflection, Role::Perception])
    {
        assert_eq!(serving(actor, role).await?, "fixture", "{role:?}");
    }
    Ok(())
}

/// A companion that says how it talks keeps its own model for work nobody else
/// does, and the host's work model serves the work as soon as it names one.
#[tokio::test]
async fn a_companion_keeps_its_dialogue_for_work_until_the_host_names_one() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    assign(actor, UNREACHABLE, &[Role::Dialogue]).await?;
    let mut companion = actor.companion("ene").await?;
    companion.models = vec![selection(Role::Dialogue, "fixture", "own-dialogue")];
    actor.put_companion(companion).await?;
    assert_eq!(serving(actor, Role::Dialogue).await?, "own-dialogue");
    assert_eq!(serving(actor, Role::Work).await?, "own-dialogue");

    let mut assignments = store::assignments(&mut *actor.db.acquire().await?).await?;
    let work = selection(Role::Work, "fixture", "host-work");
    assignments.models.push(work);
    actor.put_assignments(assignments).await?;
    assert_eq!(serving(actor, Role::Work).await?, "host-work");
    assert_eq!(serving(actor, Role::Dialogue).await?, "own-dialogue");
    Ok(())
}

/// What a model does not declare, its assignment may not say.
#[tokio::test]
async fn an_answer_the_model_does_not_take_is_refused() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    assign(actor, UNREACHABLE, &[Role::Dialogue]).await?;
    answer(actor, "reasoning_effort", "high").await?;
    for (key, value) in [
        // An OpenAI-compatible provider offers the portable middle only.
        ("reasoning_effort", "max"),
        // A dimension is an embedding's, and no language model declares one.
        ("dimensions", "1024"),
    ] {
        let refused = answer(actor, key, value).await.expect_err(key);
        assert_eq!(rejection(&refused), Some(Rejected(Reason::InvalidValue)));
    }
    Ok(())
}

/// What the host learns of a model later never keeps the rest of a record from
/// being saved: only an assignment that changed is judged.
#[tokio::test]
async fn an_assignment_its_model_has_outgrown_is_saved_beside_the_rest() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    assign(actor, UNREACHABLE, &[Role::Dialogue]).await?;
    let mut assignments = store::assignments(&mut *actor.db.acquire().await?).await?;
    // As if the host had learned since that the model takes no such answer.
    assignments.models[0].settings = answers(&[("dimensions", "1024")]);
    store::save_setting(&actor.db, &mut assignments).await?;
    let voice = selection(Role::Synthesis, "fixture", "fixture");
    assignments.models.push(voice);
    assert_eq!(actor.put_assignments(assignments).await?.models.len(), 2);
    Ok(())
}
