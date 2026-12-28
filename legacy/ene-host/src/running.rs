//! What the host starts for whoever asks first and keeps for the next: each one in a
//! slot, so it starts once and a change of who declared it ends it.

use crate::error::conflict;
use anyhow::Result;
use ene_core::policy::receiver_covered;
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::MutexGuard;
use tokio_util::sync::CancellationToken;

/// Something that runs, a program or a session with one.
pub(crate) trait Running: Send + 'static {
    /// Ends it, whoever still uses it, and waits until it is gone.
    fn stop(self) -> impl Future<Output = ()> + Send;
}

/// Where one of them runs.
pub(crate) struct Slot<T> {
    /// Held while it starts, so that two callers start one.
    running: tokio::sync::Mutex<Option<T>>,
    /// Cancelled for good when it is stopped.
    stopped: CancellationToken,
}

impl<T> Slot<T> {
    /// What runs here, for the holder to use or to start. Nothing starts in a slot that
    /// was stopped: whoever takes the slot first and then reads what to start in it
    /// never starts what has been changed.
    pub(crate) async fn hold(&self) -> Result<MutexGuard<'_, Option<T>>> {
        let running = self.running.lock().await;
        if self.stopped() {
            return Err(conflict("it was changed before it started"));
        }
        Ok(running)
    }

    /// Whether a start that still goes on is no longer wanted.
    pub(crate) fn stopped(&self) -> bool {
        self.stopped.is_cancelled()
    }
}

/// The slots of one kind, each under the receiver that what runs in it is approved as.
pub(crate) struct Slots<T>(Arc<Mutex<HashMap<String, Arc<Slot<T>>>>>);

impl<T> Clone for Slots<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<T: Running> Slots<T> {
    pub(crate) fn slot(&self, receiver: &str) -> Arc<Slot<T>> {
        let empty = || {
            Arc::new(Slot {
                running: tokio::sync::Mutex::new(None),
                stopped: CancellationToken::new(),
            })
        };
        let mut slots = self.0.lock();
        slots.entry(receiver.into()).or_insert_with(empty).clone()
    }

    /// Lets go of what runs for `receiver`. It ends with the last one who uses it, and
    /// the next caller starts another.
    pub(crate) fn evict(&self, receiver: &str) {
        self.0.lock().remove(receiver);
    }

    /// Lets go of everything.
    pub(crate) fn clear(&self) {
        self.0.lock().clear();
    }

    /// Stops every slot under `prefix`, so the next caller starts afresh. What comes
    /// back ends what runs in them, and what is still starting.
    pub(crate) fn stop(&self, prefix: &str) -> impl Future<Output = ()> + Send + use<T> {
        let mut slots = self.0.lock();
        let taken = slots.extract_if(|receiver, _| receiver_covered(prefix, receiver));
        let taken: Vec<_> = taken.map(|(_, slot)| slot).collect();
        for slot in &taken {
            slot.stopped.cancel();
        }
        async move {
            for slot in taken {
                let running = slot.running.lock().await.take();
                if let Some(running) = running {
                    running.stop().await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// It says when it was stopped.
    struct Lamp(Arc<AtomicBool>);

    impl Running for Lamp {
        async fn stop(self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn a_stop_ends_what_is_starting_and_what_waits_to_start() -> Result<()> {
        let slots = Slots::<Lamp>::default();
        let out = Arc::new(AtomicBool::new(false));
        let starting = slots.slot("plugin/acme.lamp");
        let waiting = slots.slot("plugin/acme.lamp");
        let other = slots.slot("plugin/acme-2.lamp");

        let mut lamp = starting.hold().await?;
        let stopping = slots.stop("plugin/acme");
        assert!(starting.stopped());
        *lamp = Some(Lamp(out.clone()));
        drop(lamp);
        stopping.await;
        assert!(out.load(Ordering::Relaxed));
        assert!(waiting.hold().await.is_err());

        assert!(other.hold().await.is_ok());
        let next = slots.slot("plugin/acme.lamp");
        assert!(next.hold().await?.is_none());
        Ok(())
    }
}
