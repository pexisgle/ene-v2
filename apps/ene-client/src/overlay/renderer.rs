use crate::overlay::{
    Overlay,
    behavior::Behaviors,
    core::{
        avatar::{AvatarEvent, AvatarStatus, Command, Event, Request, TouchRegion},
        behavior::Activity,
    },
};
use anyhow::{Context, Result};
use ene_platform_os::tray;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

/// Desktop actions that may wait for a busy UI before the newest is shed.
const MAX_PENDING_ACTIONS: usize = 32;

/// Something the pointer did to a character on this desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AvatarTouch {
    pub(crate) character: String,
    pub(crate) gesture: Gesture,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gesture {
    /// A click, on the part of the character it landed on.
    Click(Option<TouchRegion>),
    /// The character was picked up (`true`) or put down.
    Drag(bool),
}

#[derive(Clone)]
pub(crate) struct Renderer {
    pub(super) runtime: tokio::runtime::Handle,
    pub(super) requests: mpsc::Sender<PendingCommand>,
    pub(super) next: Arc<AtomicU64>,
    pub(super) status: watch::Receiver<Status>,
    pub(super) activity: watch::Sender<(String, Activity)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) generation: Option<u64>,
    pub(crate) expressions: BTreeMap<String, Vec<String>>,
}

impl Status {
    pub(crate) fn available(&self) -> bool {
        self.generation.is_some()
    }
}

/// Canonicalizes a path into the string the renderer compares.
///
/// `dunce` keeps Windows paths readable instead of returning the `\\?\` form
/// the OS hands back, so a path resolved here equals the one the host stored.
pub(crate) fn normalize_path(path: &Path) -> Option<String> {
    let canonical = dunce::canonicalize(path).ok()?;
    Some(canonical.to_string_lossy().into_owned())
}

/// Resolves a bundled motion file, the one way every caller looks one up.
pub(crate) fn motion_path(assets: &Path, file: &str) -> Option<String> {
    normalize_path(&assets.join("vrma").join(file))
}

impl Renderer {
    pub(crate) fn status(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    pub(crate) fn available(&self) -> bool {
        self.status.borrow().available()
    }

    pub(crate) fn center(&self, character: String) {
        let renderer = self.clone();
        self.runtime.spawn(async move {
            let _result = renderer
                .command(Command::Center {
                    character,
                    monitor: None,
                })
                .await;
        });
    }

    pub(crate) async fn command(&self, command: Command) -> Result<bool> {
        let generation = self.generation()?;
        self.command_for(generation, command).await
    }

    fn generation(&self) -> Result<u64> {
        self.status
            .borrow()
            .generation
            .context("avatar renderer unavailable")
    }

    pub(super) async fn command_for(&self, generation: u64, command: Command) -> Result<bool> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, wait) = oneshot::channel();
        self.requests
            .send(PendingCommand {
                generation,
                request: Request {
                    id: Some(id),
                    command,
                },
                reply,
            })
            .await
            .context("renderer closed")?;
        Ok(tokio::time::timeout(Duration::from_secs(8), wait).await??)
    }

    pub(crate) fn activity(&self, companion: &str, state: Activity) {
        self.activity.send_if_modified(|(id, activity)| {
            if id == companion && *activity == state {
                return false;
            }
            id.clear();
            id.push_str(companion);
            *activity = state;
            true
        });
    }
}

pub(super) struct PendingCommand {
    pub(super) generation: u64,
    pub(super) request: Request,
    pub(super) reply: oneshot::Sender<bool>,
}
type PendingReplies = HashMap<u64, oneshot::Sender<bool>>;

/// The newest head position a character reported, if any character is drawn.
pub(super) type Heads = Option<(String, [i32; 2])>;

pub(super) struct Bridge {
    pub(super) deferred: HashMap<String, PendingCommand>,
    /// Desktop actions the UI has not accepted yet, oldest first.
    pub(super) tray: VecDeque<tray::Action>,
    pub(super) next: Arc<AtomicU64>,
    pub(super) work: mpsc::Receiver<PendingCommand>,
    pub(super) desktop_events: mpsc::Sender<tray::Action>,
    pub(super) perception: tokio::sync::broadcast::Sender<AvatarTouch>,
    pub(super) stop: CancellationToken,
    pub(super) behavior: Behaviors,
    pub(super) activity: watch::Receiver<(String, Activity)>,
    /// The newest head position, kept as a single value instead of a queue.
    pub(super) heads: watch::Sender<Heads>,
}

impl Bridge {
    pub(super) async fn run(
        &mut self,
        overlay: &Overlay,
        health: &watch::Sender<Status>,
        generation: u64,
    ) {
        let mut replies = PendingReplies::new();
        let (character, activity) = self.activity.borrow_and_update().clone();
        self.behavior.activity(character, activity);
        loop {
            self.flush();
            let requests = tokio::select! {
                () = self.stop.cancelled() => break,
                command = self.work.recv() => match command {
                    Some(command) => self.accept(command, &mut replies, health).into_iter().collect(),
                    None => break,
                },
                changed = self.activity.changed() => {
                    if changed.is_err() { break; }
                    let (character, activity) = self.activity.borrow_and_update().clone();
                    self.behavior.activity(character, activity)
                },
                event = overlay.events.recv_async() => {
                    let Ok(event) = event else { break; };
                    if matches!(&event, Event::Ready) {
                        health.send_modify(|status| status.generation = Some(generation));
                        continue;
                    }
                    if let Event::Avatar(AvatarEvent::State { character, status, expressions, .. }) = &event {
                        update_models(health, character, *status, expressions);
                    }
                    self.handle_event(event, &mut replies).into_iter().collect()
                },
            };
            for request in requests {
                let sent = tokio::select! {
                    () = self.stop.cancelled() => return,
                    sent = tokio::time::timeout(Duration::from_secs(4), overlay.commands.send(request)) => sent,
                };
                if !matches!(sent, Ok(Ok(()))) {
                    return;
                }
            }
        }
    }

    /// Delivers an action now, keeping it queued when the UI is behind.
    fn notify(&mut self, action: tray::Action) {
        self.queue(action);
        self.flush();
    }

    fn queue(&mut self, action: tray::Action) {
        if self.tray.len() >= MAX_PENDING_ACTIONS {
            let _shed = self.tray.pop_front();
        }
        self.tray.push_back(action);
    }

    /// Retries the queued actions once, in order, and stops at the first full send.
    fn flush(&mut self) {
        while let Some(action) = self.tray.pop_front() {
            match self.desktop_events.try_send(action) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(action)) => {
                    self.tray.push_front(action);
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.tray.clear();
                    return;
                }
            }
        }
    }

    fn accept(
        &mut self,
        command: PendingCommand,
        replies: &mut PendingReplies,
        health: &watch::Sender<Status>,
    ) -> Option<Request> {
        if health.borrow().generation != Some(command.generation) || command.reply.is_closed() {
            let _closed = command.reply.send(false);
            return None;
        }
        if let Some(character) = self.behavior.drag_target(&command.request.command) {
            if let Some(replaced) = self.deferred.insert(character.to_owned(), command) {
                let _closed = replaced.reply.send(false);
            }
            return None;
        }
        let PendingCommand { request, reply, .. } = command;
        if let Command::Remove { character } = &request.command {
            self.deferred.remove(character);
            update_models(health, character, AvatarStatus::Error, &[]);
        }
        Some(self.track(request, reply, replies))
    }

    fn track(
        &mut self,
        request: Request,
        reply: oneshot::Sender<bool>,
        replies: &mut PendingReplies,
    ) -> Request {
        self.behavior.record(&request);
        replies.retain(|_, reply| !reply.is_closed());
        if let Some(id) = request.id {
            replies.insert(id, reply);
        }
        request
    }

    fn handle_event(&mut self, event: Event, replies: &mut PendingReplies) -> Option<Request> {
        match event {
            Event::Ready => {}
            Event::Reply { id, accepted } => {
                if let Some(reply) = replies.remove(&id) {
                    let _closed = reply.send(accepted);
                }
                if !accepted {
                    return self.behavior.rejected(id);
                }
            }
            Event::Avatar(AvatarEvent::Finished {
                character,
                request_id: Some(id),
            }) => {
                return self.behavior.finish(&character, id);
            }
            Event::Avatar(AvatarEvent::Head {
                character,
                position,
            }) => {
                let _replaced = self.heads.send_replace(Some((character, position)));
            }
            Event::Avatar(AvatarEvent::State {
                character,
                status: AvatarStatus::Ready,
                ..
            }) => {
                return self.behavior.ready(&character);
            }
            Event::Avatar(AvatarEvent::State {
                character,
                status: AvatarStatus::Error,
                ..
            }) => self.notify(tray::Action::AvatarUnavailable(character)),
            Event::Avatar(_) => {}
            Event::Click { character, touch } => return self.click(character, touch),
            Event::Menu {
                character,
                monitor,
                position,
            } => self.notify(tray::Action::AvatarMenu {
                character,
                monitor,
                position,
            }),
            Event::Drag { character, active } => {
                let _unobserved = self.perception.send(AvatarTouch {
                    character: character.clone(),
                    gesture: Gesture::Drag(active),
                });
                let reselected = self.behavior.drag(&character, active);
                if !active
                    && let Some(PendingCommand { request, reply, .. }) =
                        self.deferred.remove(&character)
                    && !reply.is_closed()
                {
                    return Some(self.track(request, reply, replies));
                }
                return reselected;
            }
            Event::Files { character, paths } => {
                let id = self.next.fetch_add(1, Ordering::Relaxed);
                let reaction = self.behavior.touch(&character, false, id);
                self.notify(tray::Action::AvatarFiles { character, paths });
                return reaction;
            }
            Event::PerchLost { character } => return self.behavior.perch_lost(&character),
        }
        None
    }

    pub(super) fn click(
        &mut self,
        character: String,
        touch: Option<TouchRegion>,
    ) -> Option<Request> {
        let _unobserved = self.perception.send(AvatarTouch {
            character: character.clone(),
            gesture: Gesture::Click(touch),
        });
        let motion = touch.and_then(|region| {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            self.behavior
                .touch(&character, region == TouchRegion::Head, id)
        });
        self.notify(tray::Action::Select(character));
        motion
    }
}

/// Forwards the newest head position whenever the desktop window has room.
///
/// The scene reports a head position every frame. A [`watch`] channel keeps
/// only the latest one, and a reserved slot in the desktop channel paces
/// delivery, so head tracking never fills the action queue with stale
/// positions and never competes with the shed-oldest queue of [`Bridge`].
pub(super) async fn forward_heads(
    mut heads: watch::Receiver<Heads>,
    events: mpsc::Sender<tray::Action>,
    stop: CancellationToken,
) {
    loop {
        let changed = tokio::select! {
            () = stop.cancelled() => return,
            changed = heads.changed() => changed,
        };
        if changed.is_err() {
            return;
        }
        let permit = tokio::select! {
            () = stop.cancelled() => return,
            permit = events.reserve() => permit,
        };
        let Ok(permit) = permit else { return };
        let Some((character, position)) = heads.borrow_and_update().clone() else {
            continue;
        };
        permit.send(tray::Action::AvatarHead {
            character,
            position,
        });
    }
}

fn update_models(
    health: &watch::Sender<Status>,
    character: &str,
    state: AvatarStatus,
    expressions: &[String],
) {
    health.send_if_modified(|health| match state {
        AvatarStatus::Ready | AvatarStatus::Suspended => {
            if health
                .expressions
                .get(character)
                .is_some_and(|current| current == expressions)
            {
                return false;
            }
            health
                .expressions
                .insert(character.to_owned(), expressions.to_vec());
            true
        }
        AvatarStatus::Loading => false,
        AvatarStatus::Error => health.expressions.remove(character).is_some(),
    });
}

/// Hides the avatar while the shared lock watcher reports a locked desktop.
#[cfg(target_os = "linux")]
pub(crate) async fn follow_lock(
    frame: Arc<crate::overlay::core::frame::AvatarFrameState>,
    mut lock: crate::screen_lock::LockState,
    stop: CancellationToken,
) {
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            changed = lock.changed() => {
                if changed.is_err() {
                    return;
                }
                // An unknown state keeps the last answer.
                if let Some(locked) = *lock.borrow_and_update() {
                    frame.set_locked(locked);
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_overlay_follows_the_shared_lock_state_and_keeps_it_when_unknown() -> Result<()> {
        let frame = Arc::new(crate::overlay::core::frame::AvatarFrameState::default());
        let (state, lock) = watch::channel(None);
        let stop = CancellationToken::new();
        let follower = tokio::spawn(follow_lock(frame.clone(), lock, stop.clone()));
        let settle = || tokio::time::sleep(Duration::from_millis(20));
        state.send_replace(Some(true));
        settle().await;
        assert!(frame.locked());
        state.send_replace(None);
        settle().await;
        assert!(frame.locked());
        state.send_replace(Some(false));
        settle().await;
        assert!(!frame.locked());
        stop.cancel();
        follower.await?;
        Ok(())
    }
}
