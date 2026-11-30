use crate::{
    actor::{Actor, id},
    plugins::{self, CharacterReaction},
    store,
    voice::VoiceCommands as _,
};
use anyhow::Result;
use ene_plugin::{CharacterAction, CharacterEvent, CharacterTarget};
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

fn target(companion: w::Companion, activation: Option<&(String, u64)>) -> CharacterTarget {
    CharacterTarget {
        device_id: activation.map_or_else(|| "host".into(), |(device, _)| device.clone()),
        character_id: companion.character_id,
    }
}

// Keep the activation hook ordered before request serving begins.
pub(crate) async fn activate_character_plugins(actor: &mut Actor, companion: &str) -> Result<()> {
    let target = target(
        actor.companion(companion).await?,
        activation(actor, companion).as_ref(),
    );
    let cancel = actor.host.shutdown.child_token();
    let actions = plugins::character(&actor.db, target, CharacterEvent::Activated, &cancel).await;
    apply_character_reactions(actor, companion, actions).await
}

pub(crate) async fn queue_character_event(
    actor: &mut Actor,
    companion: &str,
    event: CharacterEvent,
) -> Result<()> {
    let config = actor.companion(companion).await?;
    let (ticket, cancel) = admit_character_event(actor, &config);
    let target = target(config, ticket.activation.as_ref());
    let db = actor.db.clone();
    let host = actor.host.clone();
    actor.jobs.spawn(async move {
        let actions = tokio::select! {
            () = cancel.cancelled() => return,
            actions = plugins::character(&db, target, event, &cancel) => actions,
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
    actions: Vec<CharacterReaction>,
) -> Result<()> {
    for reaction in actions {
        let current = {
            let mut db = actor.db.acquire().await?;
            store::get::<w::Plugin>(&mut db, "plugin", &reaction.plugin_id).await?
        };
        if !current.is_some_and(|plugin| {
            plugin.enabled
                && plugin.revision == reaction.plugin_revision
                && plugin.package_digest == reaction.package_digest
        }) {
            continue;
        }
        if let CharacterAction::Speak { text } = reaction.action {
            actor.speak_if_configured(companion, text).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn character_reactions_cannot_outlive_a_stop_or_device_switch() -> Result<()> {
        let state = tempfile::tempdir()?;
        std::fs::create_dir(state.path().join("conversations"))?;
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
                    ene_domain::CompanionId::try_from("ene".to_owned())?,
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
