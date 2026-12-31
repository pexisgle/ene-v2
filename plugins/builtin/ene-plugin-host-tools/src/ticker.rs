//! The ticker that turns a due schedule into a `schedule.due` stimulus: it fires
//! what is due, then sleeps until the next one, a save or delete wakes it, or the
//! safety re-check lands.

use std::sync::Arc;
use std::time::Duration;

use ene_plugin_abi::host::{HostContext, HostSlot};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::plugin::{Clock, SAFETY_RECHECK};
use crate::schedule;

/// The shortest the ticker sleeps, so a schedule one instant away does not spin.
const MIN_TICK: Duration = Duration::from_millis(250);

/// The ticker task running while the plugin is initialized.
#[derive(Debug)]
pub(crate) struct TickerTask {
    pub(crate) cancel: CancellationToken,
    pub(crate) join: JoinHandle<()>,
}

/// Cancels the ticker held, waits for it and lets go of the context it ran with.
pub(crate) async fn stop_locked(ticker: &mut Option<TickerTask>, context: &HostSlot) {
    if let Some(task) = ticker.take() {
        task.cancel.cancel();
        if let Err(error) = task.join.await
            && !error.is_cancelled()
        {
            tracing::warn!(%error, "the schedule ticker did not exit cleanly");
        }
    }
    context.clear();
}

/// Spawns the cancellable ticker: fire what is due, then sleep until the next
/// one or until a save or delete wakes it.
pub(crate) fn spawn_ticker(
    context: Arc<dyn HostContext>,
    wake: Arc<Notify>,
    clock: Clock,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match schedule::check_due_at(&context, clock.now()).await {
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "the schedule tick failed"),
            }
            let waiting = match schedule::next_wake_in(&context, clock.now()).await {
                Ok(waiting) => waiting,
                Err(error) => {
                    tracing::warn!(%error, "the schedule tick could not read its next waking");
                    None
                }
            };
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(waiting.unwrap_or(SAFETY_RECHECK).clamp(MIN_TICK, SAFETY_RECHECK)) => {}
                () = wake.notified() => {}
            }
        }
    })
}
