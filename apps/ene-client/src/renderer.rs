use crate::renderer_behavior::Behaviors;
use anyhow::{Context, Result};
use ene_client_core::avatar::{
    AvatarEvent, CharacterConfig, Command, FrameOutput, Request, TouchRegion,
};
use ene_client_core::{avatar::AvatarStatus, behavior::Activity};
use ene_rpc as w;
use ene_vrm_wgpu::Overlay;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

mod supervisor;

/// The motion a character returns to when nothing else says otherwise.
const IDLE_MOTION: &str = "vrma/idle-breath.vrma";

#[derive(Clone)]
pub(crate) struct Renderer {
    requests: mpsc::Sender<PendingCommand>,
    next: Arc<AtomicU64>,
    status: watch::Receiver<Status>,
    activity: watch::Sender<(String, Activity)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Status {
    generation: Option<u64>,
    pub(crate) expressions: BTreeMap<String, Vec<String>>,
}

impl Status {
    pub(crate) fn available(&self) -> bool {
        self.generation.is_some()
    }
}

#[derive(Default)]
pub(crate) struct InstalledModels {
    generation: Option<u64>,
    entries: HashMap<String, String>,
}

impl InstalledModels {
    pub(crate) fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.keys()
    }

    fn for_generation(&mut self, generation: u64) -> &mut HashMap<String, String> {
        if self.generation != Some(generation) {
            self.entries.clear();
            self.generation = Some(generation);
        }
        &mut self.entries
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

/// Where a companion's avatar model comes from and how large it is drawn.
pub(crate) struct ModelSources<'a> {
    /// The asset directory a VRM and its motions are resolved against.
    pub(crate) assets: &'a Path,
    /// Whether models outside the asset directory may be loaded.
    pub(crate) local: bool,
    /// The size the avatar is drawn at.
    pub(crate) scale: f32,
    /// Renders this VRM instead of the character's own avatar.
    pub(crate) override_model: Option<&'a Path>,
    pub(crate) downloaded: &'a HashMap<String, PathBuf>,
}

impl Renderer {
    pub(crate) fn status(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    pub(crate) fn available(&self) -> bool {
        self.status.borrow().available()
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

    pub(crate) async fn sync(
        &self,
        snapshot: &w::Snapshot,
        installed: &mut InstalledModels,
        sources: ModelSources<'_>,
    ) -> Result<()> {
        let generation = self.generation()?;
        let installed = installed.for_generation(generation);
        let mut live = HashSet::new();
        for companion in &snapshot.companions {
            let Some(character) = snapshot
                .characters
                .iter()
                .find(|item| item.id == companion.character_id)
            else {
                continue;
            };
            if character.avatar.is_empty() {
                continue;
            }
            let raw = character.avatar.trim();
            let candidate = PathBuf::from(raw);
            let model = if let Some(override_model) = sources.override_model {
                override_model.to_owned()
            } else if raw.eq_ignore_ascii_case("assets/ENE.vrm")
                || raw.eq_ignore_ascii_case("ENE.vrm")
            {
                sources.assets.join("ENE.vrm")
            } else if let Some(path) = sources.downloaded.get(&character.id) {
                path.clone()
            } else if sources.local && candidate.is_absolute() {
                candidate
            } else if sources.local
                && let Some(file) = candidate.file_name()
            {
                let user = directories::ProjectDirs::from("", "", "ene")
                    .map(|dirs| dirs.data_local_dir().join("models").join(file));
                let installed = sources.assets.join(file);
                user.filter(|path| path.is_file())
                    .or_else(|| installed.is_file().then_some(installed))
                    .unwrap_or(candidate)
            } else {
                continue;
            };
            let Some(model) = normalize_path(&model) else {
                continue;
            };
            live.insert(companion.id.clone());
            if installed.get(&companion.id) == Some(&model) {
                continue;
            }
            let motion = normalize_path(&sources.assets.join(IDLE_MOTION));
            let config = CharacterConfig {
                model: model.clone(),
                motion,
                size_percent: sources.scale,
                ..Default::default()
            };
            let id = companion.id.clone();
            let command = if installed.contains_key(&id) {
                Command::Update {
                    character: id.clone(),
                    config,
                }
            } else {
                Command::Add {
                    character: id.clone(),
                    config,
                }
            };
            if self.command_for(generation, command).await? {
                installed.insert(id, model);
            }
        }
        let removed: Vec<_> = installed
            .keys()
            .filter(|key| !live.contains(*key))
            .cloned()
            .collect();
        for id in removed {
            if self
                .command_for(
                    generation,
                    Command::Remove {
                        character: id.clone(),
                    },
                )
                .await?
            {
                installed.remove(&id);
            }
        }
        Ok(())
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
