use crate::renderer_behavior::Behaviors;
use anyhow::{Context, Result};
use ene_client_core::avatar::{AvatarEvent, Command, FrameOutput, Request, TouchRegion};
use ene_client_core::{avatar::AvatarStatus, behavior::Activity};
use ene_vrm_wgpu::Overlay;
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

mod models;
mod supervisor;
pub(crate) use models::{AvatarSource, InstalledModels, ModelSources, avatar_sources, bundled};

#[derive(Clone)]
pub(crate) struct Renderer {
    runtime: tokio::runtime::Handle,
    requests: mpsc::Sender<PendingCommand>,
    next: Arc<AtomicU64>,
    status: watch::Receiver<Status>,
    activity: watch::Sender<(String, Activity)>,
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

pub(crate) fn normalize_path(path: &Path) -> Option<String> {
    let canonical = path.canonicalize().ok()?;
    let raw = canonical.to_string_lossy();
    if let Some(network) = raw.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{network}"));
    }
    Some(raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned())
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

    async fn command_for(&self, generation: u64, command: Command) -> Result<bool> {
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

struct PendingCommand {
    generation: u64,
    request: Request,
    reply: oneshot::Sender<bool>,
}
type PendingReplies = HashMap<u64, oneshot::Sender<bool>>;

struct Bridge {
    deferred: HashMap<String, PendingCommand>,
    next: Arc<AtomicU64>,
    work: mpsc::Receiver<PendingCommand>,
    desktop_events: mpsc::Sender<crate::tray::Action>,
    perception: mpsc::UnboundedSender<String>,
    stop: CancellationToken,
    behavior: Behaviors,
    activity: watch::Receiver<(String, Activity)>,
}

impl Bridge {
    async fn run(&mut self, overlay: &Overlay, health: &watch::Sender<Status>, generation: u64) {
        let mut replies = PendingReplies::new();
        let (character, activity) = self.activity.borrow_and_update().clone();
        self.behavior.activity(character, activity);
        loop {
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
                    if matches!(event, FrameOutput::Ready) {
                        health.send_modify(|status| status.generation = Some(generation));
                        continue;
                    }
                    if let FrameOutput::Event(AvatarEvent::State { character, status, expressions, .. }) = &event {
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

    fn handle_event(
        &mut self,
        event: FrameOutput,
        replies: &mut PendingReplies,
    ) -> Option<Request> {
        match event {
            FrameOutput::Ready => {}
            FrameOutput::Reply { id, result } => {
                if let Some(reply) = replies.remove(&id) {
                    let _closed = reply.send(result.is_ok());
                }
                if result.is_err() {
                    return self.behavior.rejected(id);
                }
            }
            FrameOutput::Event(AvatarEvent::Click { character, touch }) => {
                return self.click(character, touch);
            }
            FrameOutput::Event(AvatarEvent::Finished {
                character,
                request_id: Some(id),
            }) => {
                return self.behavior.finish(&character, id);
            }
            FrameOutput::Event(AvatarEvent::Drag { character, active }) => {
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
            FrameOutput::Event(AvatarEvent::Menu {
                character,
                monitor,
                position,
            }) => {
                let _busy = self
                    .desktop_events
                    .try_send(crate::tray::Action::AvatarMenu {
                        character,
                        monitor,
                        position,
                    });
            }
            FrameOutput::Event(AvatarEvent::PerchLost { character }) => {
                return self.behavior.perch_lost(&character);
            }
            FrameOutput::Event(AvatarEvent::Files { character, paths }) => {
                let id = self.next.fetch_add(1, Ordering::Relaxed);
                let reaction = self.behavior.touch(&character, false, id);
                let _busy = self
                    .desktop_events
                    .try_send(crate::tray::Action::AvatarFiles { character, paths });
                return reaction;
            }
            FrameOutput::Event(AvatarEvent::Head {
                character,
                position,
            }) => {
                let _busy = self
                    .desktop_events
                    .try_send(crate::tray::Action::AvatarHead {
                        character,
                        position,
                    });
            }
            FrameOutput::Event(AvatarEvent::State {
                character,
                status: AvatarStatus::Ready,
                ..
            }) => {
                return self.behavior.ready(&character);
            }
            FrameOutput::Event(AvatarEvent::State {
                character,
                status: AvatarStatus::Error,
                ..
            }) => {
                let _busy = self
                    .desktop_events
                    .try_send(crate::tray::Action::AvatarUnavailable(character));
            }
            FrameOutput::Event(_) => {}
        }
        None
    }
    fn click(&mut self, character: String, touch: Option<TouchRegion>) -> Option<Request> {
        let mut report = serde_json::json!({"interaction":"click", "character":character});
        match touch {
            Some(TouchRegion::Head) => report["target"] = "head".into(),
            Some(TouchRegion::Body) => report["target"] = "body".into(),
            None => {}
        }
        let _closed = self.perception.send(report.to_string());
        let motion = touch.and_then(|region| {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            self.behavior
                .touch(&character, region == TouchRegion::Head, id)
        });
        let _busy = self
            .desktop_events
            .try_send(crate::tray::Action::Select(character));
        motion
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

#[cfg(target_os = "linux")]
pub(crate) async fn watch_lock(
    frame: Arc<ene_client_core::frame::AvatarFrameState>,
    stop: CancellationToken,
) {
    let lock = tokio::select! {
        () = stop.cancelled() => return,
        lock = tokio::time::timeout(Duration::from_secs(2), ene_platform_os::screen_lock::ScreenLock::open()) => match lock {
            Ok(Some(lock)) => lock,
            _ => return,
        }
    };
    let mut polls = tokio::time::interval(Duration::from_millis(500));
    polls.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            _ = polls.tick() => {
                if let Ok(Some(locked)) = tokio::time::timeout(Duration::from_millis(400), lock.active()).await {
                    frame.set_locked(locked);
                }
            }
        }
    }
}
