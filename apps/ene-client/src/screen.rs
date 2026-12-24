//! Whether the person can see the desktop, looked up by one watcher for every
//! part of the client that needs it: characters hide, and the eyes close, while
//! the screen is locked.

use crate::state;
use ene_platform_os::{Observer, ScreenLock};
use std::time::Duration;
use tokio::{sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;

/// How often it is looked up.
const POLL: Duration = Duration::from_millis(500);
/// How long one look at the lock may take before it counts as unknown.
const PROBE: Duration = Duration::from_millis(400);
/// How long opening the lock may take.
const OPEN: Duration = Duration::from_secs(2);
/// How long to wait before opening the lock again.
const REOPEN: Duration = Duration::from_secs(5);

/// What stands between the person and the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Screen {
    /// Whether it is locked, where the system tells.
    pub locked: Option<bool>,
    /// Whether an application covers a whole monitor, or the system asks for
    /// quiet.
    pub covered: bool,
}

pub(crate) type ScreenState = watch::Receiver<Screen>;

/// Starts the watcher and returns the state it publishes.
pub(crate) fn watched(stop: &CancellationToken) -> ScreenState {
    let (now, screen) = watch::channel(Screen::default());
    tokio::spawn(stop.clone().run_until_cancelled_owned(poll(now)));
    screen
}

async fn poll(now: watch::Sender<Screen>) {
    let mut lock = Lock::default();
    let mut observer = Observer::open();
    let mut polls = tokio::time::interval(POLL);
    polls.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        polls.tick().await;
        let screen = Screen {
            locked: lock.read().await,
            covered: observer.as_mut().is_some_and(Observer::covered),
        };
        state::set(&now, screen);
    }
}

/// The lock, opened again a while after it stopped answering.
#[derive(Default)]
struct Lock {
    open: Option<ScreenLock>,
    tried: Option<Instant>,
}

impl Lock {
    async fn read(&mut self) -> Option<bool> {
        let rested = self.tried.is_none_or(|tried| tried.elapsed() >= REOPEN);
        if self.open.is_none() && rested {
            self.tried = Some(Instant::now());
            self.open = tokio::time::timeout(OPEN, ScreenLock::open()).await.ok()?;
        }
        // A slow answer keeps the lock open; the next look asks again.
        let answer = tokio::time::timeout(PROBE, self.open.as_ref()?.active())
            .await
            .ok()?;
        if answer.is_none() {
            self.open = None;
        }
        answer
    }
}
