//! What the hooks of a plugin have a companion say by itself: as it arrives on a
//! device, and as a conversation ends.

use crate::{
    actor::{Actor, Host},
    voice,
};
use anyhow::Result;
use tokio_util::sync::CancellationToken;

/// Asks the hooks what `companion` says now: about `finished`, the words that
/// ended a conversation, or without them as it arrives on a device. The next such
/// moment, a stop and a move each drop an answer still on its way, which waits
/// until nobody is speaking: a remark cuts no reply short.
pub(crate) fn react(actor: &mut Actor, companion: &str, finished: Option<String>) {
    let current = actor.host.shutdown.child_token();
    let guard = current.clone().drop_guard();
    actor
        .conversations
        .reacting
        .insert(companion.to_owned(), guard);
    let (host, companion) = (actor.host.clone(), companion.to_owned());
    actor.jobs.spawn(async move {
        let reacting = async {
            let asked = host.plugins.remark(&companion, finished.as_deref());
            let Some(remark) = asked.await else {
                return;
            };
            while let Ok(Some(speaking)) = said(&host, &companion, &remark, &current).await {
                speaking.cancelled().await;
            }
        };
        current.run_until_cancelled(reacting).await;
    });
}

/// Says `remark` while it is `current`, or answers the utterance it has to wait
/// for, whose token ends with it.
async fn said(
    host: &Host,
    companion: &str,
    remark: &str,
    current: &CancellationToken,
) -> Result<Option<CancellationToken>> {
    let (companion, remark) = (companion.to_owned(), remark.to_owned());
    let current = current.clone();
    host.call(async move |actor| {
        if current.is_cancelled() {
            return Ok(None);
        }
        if let Some(floor) = &actor.floor {
            return Ok(Some(floor.cancel.clone()));
        }
        voice::say(actor, &companion, remark).await?;
        Ok(None)
    })
    .await
}

#[cfg(test)]
mod tests {
    use crate::{
        actor::Actor,
        testing::{TestActor, activate, connect},
    };
    use anyhow::Result;
    use tokio_util::sync::CancellationToken;

    /// A remark a hook is still choosing for `ene`.
    fn choosing(actor: &mut Actor) -> CancellationToken {
        let current = CancellationToken::new();
        let guard = current.clone().drop_guard();
        actor.conversations.reacting.insert("ene".into(), guard);
        current
    }

    #[tokio::test]
    async fn a_stop_and_a_move_drop_a_remark_on_its_way() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        connect(actor, "desk", vec![]).await?;
        connect(actor, "phone", vec![]).await?;
        let stopped = choosing(actor);
        actor.cancel_turn("ene").await;
        assert!(stopped.is_cancelled());
        let left_behind = choosing(actor);
        activate(actor, "ene", "phone").await?;
        assert!(left_behind.is_cancelled());
        Ok(())
    }
}
