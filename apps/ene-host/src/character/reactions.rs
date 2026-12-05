use crate::{
    actor::{Actor, id},
    plugins,
};
use anyhow::Result;
use ene_rpc as w;
use tokio_util::sync::CancellationToken;

pub(crate) struct Pending {
    id: String,
    cancel: CancellationToken,
}

struct Ticket {
    id: String,
    companion: String,
    companion_revision: i64,
    activation: Option<(String, u64)>,
}

fn activation(actor: &Actor, companion: &str) -> Option<(String, u64)> {
    actor
        .activations
        .get(companion)
        .map(|active| (active.device_id.clone(), active.generation))
}

// Keep the activation hook ordered before request serving begins.
pub(crate) async fn activate_character_plugins(actor: &mut Actor, companion: &str) -> Result<()> {
    let lines = plugins::character(&actor.db, &actor.state, companion, None).await;
    apply_character_reactions(actor, companion, lines).await
}

/// Lets the hooks react when a conversation ends; `text` is the closing exchange.
pub(crate) async fn queue_character_event(
    actor: &mut Actor,
    companion: &str,
    text: String,
) -> Result<()> {
    let config = actor.companion(companion).await?;
    let (ticket, cancel) = admit_character_event(actor, &config);
    let (db, state) = (actor.db.clone(), actor.state.clone());
    let host = actor.host.clone();
    let id = companion.to_owned();
    actor.jobs.spawn(async move {
        let actions = tokio::select! {
            () = cancel.cancelled() => return,
            actions = plugins::character(&db, &state, &id, Some(&text)) => actions,
        };
        let _closed = host
            .call(move |actor| {
                Box::pin(async move {
                    if accept_character_completion(actor, &ticket).await? {
                        apply_character_reactions(actor, &ticket.companion, actions).await?;
                    }
                    Ok(())
                })
            })
            .await;
    });
    Ok(())
}

fn admit_character_event(
    actor: &mut Actor,
    companion: &w::Companion,
) -> (Ticket, CancellationToken) {
    cancel_character_event(actor, &companion.id);
    let ticket = Ticket {
        id: id(),
        companion: companion.id.clone(),
        companion_revision: companion.revision,
        activation: activation(actor, &companion.id),
    };
    let cancel = actor.host.shutdown.child_token();
    actor.character_reactions.insert(
        companion.id.clone(),
        Pending {
            id: ticket.id.clone(),
            cancel: cancel.clone(),
        },
    );
    (ticket, cancel)
}

pub(crate) fn cancel_character_event(actor: &mut Actor, companion: &str) {
    if let Some(pending) = actor.character_reactions.remove(companion) {
        pending.cancel.cancel();
    }
}

async fn accept_character_completion(actor: &mut Actor, ticket: &Ticket) -> Result<bool> {
    if actor
        .character_reactions
        .get(&ticket.companion)
        .is_none_or(|pending| pending.id != ticket.id)
    {
        return Ok(false);
    }
    actor.character_reactions.remove(&ticket.companion);
    if ticket.activation != activation(actor, &ticket.companion) {
        return Ok(false);
    }
    Ok(actor.companion(&ticket.companion).await?.revision == ticket.companion_revision)
}

async fn apply_character_reactions(
    actor: &mut Actor,
    companion: &str,
    lines: Vec<(String, String)>,
) -> Result<()> {
    for (_, text) in lines {
        crate::voice::speak_if_configured(actor, companion, text).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn character_reactions_cannot_outlive_a_stop_or_device_switch() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let companion = actor.companion("ene").await?;
                let (stopped, cancel) = admit_character_event(actor, &companion);
                actor.cancel_turn("ene").await;
                assert!(cancel.is_cancelled());
                let (before_switch, _) = admit_character_event(actor, &companion);
                assert!(!accept_character_completion(actor, &stopped).await?);
                actor.activations.insert(
                    ene_core::id::CompanionId::try_from("ene".to_owned())?,
                    w::Activation {
                        device_id: "next-device".into(),
                        generation: 1,
                        ..Default::default()
                    },
                );
                assert!(!accept_character_completion(actor, &before_switch).await?);
                let (current, _) = admit_character_event(actor, &companion);
                assert!(accept_character_completion(actor, &current).await?);
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
