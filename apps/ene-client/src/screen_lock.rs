//! The desktop lock state, read by one watcher for every part of the client
//! that needs it: the overlay hides the avatar and the observer stops reading
//! the foreground window while a lock surface is up.

use crate::overlay::core::frame::AvatarFrameState;
use ene_platform_os::screen_lock::ScreenLock;
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;

/// How often the lock state is read.
const POLL: Duration = Duration::from_millis(500);
/// How long one read may take before the state counts as unknown.
const PROBE: Duration = Duration::from_millis(400);
/// How long opening the lock services may take.
const OPEN: Duration = Duration::from_secs(2);
/// How long to wait before opening the lock services again.
const REOPEN: Duration = Duration::from_secs(5);

/// The latest lock state: `Some(true)` while locked and `None` while no lock
/// service answers.
pub(crate) type LockState = watch::Receiver<Option<bool>>;

/// Starts the one lock watcher, has the overlay follow it and returns the
/// state it publishes for the observer.
pub(crate) fn spawn(
    runtime: &tokio::runtime::Runtime,
    frame: &Arc<AvatarFrameState>,
    stop: &CancellationToken,
) -> LockState {
    let (state, lock) = watch::channel(None);
    runtime.spawn(poll(state, stop.clone()));
    runtime.spawn(crate::overlay::renderer::follow_lock(
        frame.clone(),
        lock.clone(),
        stop.clone(),
    ));
    lock
}

async fn poll(state: watch::Sender<Option<bool>>, stop: CancellationToken) {
    let mut services = None;
    let mut reopen = Instant::now();
    let mut polls = tokio::time::interval(POLL);
    polls.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let locked = tokio::select! {
            () = stop.cancelled() => return,
            locked = async {
                polls.tick().await;
                read(&mut services, &mut reopen).await
            } => locked,
        };
        state.send_if_modified(|current| std::mem::replace(current, locked) != locked);
    }
}

/// Reads the lock state once, reopening the services when they stopped
/// answering and the last attempt is old enough.
async fn read(services: &mut Option<ScreenLock>, reopen: &mut Instant) -> Option<bool> {
    if services.is_none() && *reopen <= Instant::now() {
        *reopen = Instant::now() + REOPEN;
        *services = tokio::time::timeout(OPEN, ScreenLock::open())
            .await
            .ok()
            .flatten();
    }
    let probe = tokio::time::timeout(PROBE, services.as_ref()?.active()).await;
    match probe {
        Ok(Some(locked)) => Some(locked),
        Ok(None) => {
            *services = None;
            None
        }
        // A slow answer keeps the services; the next poll asks again.
        Err(_) => None,
    }
}
