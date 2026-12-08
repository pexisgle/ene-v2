use crate::{
    error::{ApiError, denied, missing},
    model::Models,
    state::{Approvals, Conversations, Speech},
    store,
};
use anyhow::{Context, Result};
use connectrpc::ErrorCode;
use ene_core::id::{ClientId, CompanionId};
use ene_rpc::{self as w, event::Payload, model_selection::Role};
use futures_util::future::BoxFuture;
use sqlx::SqlitePool;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

pub(crate) use crate::state::Turn;

pub(crate) type Job = Box<dyn for<'a> FnOnce(&'a mut Actor) -> BoxFuture<'a, ()> + Send>;

/// Who may speak and over what, as the last actor transition left it.
///
/// A snapshot lets the two hot paths of playback - the packets one utterance
/// sends and the packets one device subscribes to - read the floor and the
/// active devices without a round-trip through the actor. Every transition
/// still happens on the single actor, which publishes the next snapshot as it
/// finishes the job that changed it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AudioRoute {
    pub floor: Option<(String, String)>,
    /// `(companion_id, device_id, generation)` for each currently active companion.
    pub activations: Vec<(String, String, u64)>,
}

impl AudioRoute {
    /// Whether `companion`'s `utterance_id` still holds the floor on the very
    /// device and generation it started on.
    pub(crate) fn holds_floor(
        &self,
        companion: &str,
        utterance_id: &str,
        device_id: &str,
        generation: u64,
    ) -> bool {
        let holds = self
            .floor
            .as_ref()
            .is_some_and(|(floor, id)| floor == companion && id == utterance_id);
        holds
            && self
                .activations
                .iter()
                .any(|(active, device, active_generation)| {
                    active == companion && device == device_id && *active_generation == generation
                })
    }

    /// Whether `device_id` is still active at `generation`.
    pub(crate) fn device_active(&self, device_id: &str, generation: u64) -> bool {
        self.activations
            .iter()
            .any(|(_, device, active_generation)| {
                device == device_id && *active_generation == generation
            })
    }
}

#[derive(Clone)]
pub(crate) struct Host {
    send: mpsc::Sender<Job>,
    pub shutdown: CancellationToken,
    pub workspace: Option<Arc<crate::workspace::Workspace>>,
    /// The floor and the active devices as the actor last published them.
    pub audio_route: tokio::sync::watch::Receiver<Arc<AudioRoute>>,
    /// The packets every audio subscriber reads.
    pub audio: broadcast::Sender<crate::voice::AudioPacket>,
}

impl Host {
    pub(crate) async fn call<T: Send + 'static>(
        &self,
        job: impl for<'a> FnOnce(&'a mut Actor) -> BoxFuture<'a, Result<T>> + Send + 'static,
    ) -> Result<T> {
        let (reply, receive) = oneshot::channel();
        self.send
            .send(Box::new(|actor| {
                Box::pin(async move {
                    let _closed = reply.send(job(actor).await);
                })
            }))
            .await
            .map_err(|_| ApiError(ErrorCode::Unavailable, "host is stopped"))?;
        receive
            .await
            .context("actor stopped while handling the request")?
    }

    pub(crate) async fn search_memories(
        &self,
        request: w::MemoryQuery,
        cancel: &CancellationToken,
    ) -> Result<w::Memories> {
        let search = async {
            let companion = request.companion_id.clone();
            let (db, models) = self
                .call(move |actor| {
                    Box::pin(async move {
                        actor.companion(&companion).await?;
                        Ok((actor.db.clone(), actor.models.clone()))
                    })
                })
                .await?;
            let items = crate::memory::search_memories(&db, &models, &request, cancel).await?;
            self.call(move |actor| {
                Box::pin(async move {
                    let companion = &request.companion_id;
                    actor.companion(companion).await?;
                    Ok(w::Memories {
                        items: crate::memory::visible_memories(actor, companion, items, true)
                            .await?,
                        ..Default::default()
                    })
                })
            })
            .await
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(denied("memory search cancelled")),
            result = search => result,
        }
    }
}

pub(crate) struct Actor {
    pub host: Host,
    pub db: SqlitePool,
    pub state: PathBuf,
    pub models: Models,
    pub jobs: JoinSet<()>,
    /// Journals, turns, group claims and the reports and notices waiting for a
    /// turn.
    pub conversations: Conversations,
    pub(crate) character_reactions: HashMap<String, crate::character::reactions::Pending>,
    pub work: HashMap<String, crate::work::Work>,
    /// The approval cards a client may answer and the revision they belong to.
    pub approvals: Approvals,
    pub cursor: w::Cursor,
    pub events: broadcast::Sender<w::Event>,
    pub replay: VecDeque<w::Event>,
    pub activations: BTreeMap<CompanionId, w::Activation>,
    pub audio: broadcast::Sender<crate::voice::AudioPacket>,
    /// The floor and the active devices, published for the audio hot paths.
    pub audio_route: tokio::sync::watch::Sender<Arc<AudioRoute>>,
    /// Who may speak and over what.
    pub speech: Speech,
    pub devices: HashMap<ClientId, w::Device>,
    pub device_ops: HashMap<String, crate::device::Dispatch>,
    pub operations: HashMap<(String, u64), broadcast::Sender<w::DeviceOperation>>,
    pub observations: HashMap<String, crate::device::perception::Observation>,
    pub eye_generation: u64,
    pub device_grants: Vec<String>,
    pub managed_device: Option<ClientId>,
    pub device_frames: HashMap<u64, crate::device::CaptureReceipt>,
}

impl Actor {
    /// Starts a host seeded, when its state is empty, with this repository's
    /// bundled characters.
    #[cfg(test)]
    pub(crate) async fn start(state: PathBuf) -> Result<(Host, tokio::task::JoinHandle<()>)> {
        Self::start_with(state, crate::character::bundled::repository()).await
    }

    /// Starts the host. `seeds` become the characters of an empty state.
    pub(crate) async fn start_with(
        state: PathBuf,
        seeds: Vec<crate::character::bundled::Seed>,
    ) -> Result<(Host, tokio::task::JoinHandle<()>)> {
        let db = store::open(&state).await?;
        let (send, mut receive) = mpsc::channel::<Job>(128);
        let (route, audio_route) = tokio::sync::watch::channel(Arc::new(AudioRoute::default()));
        let audio = broadcast::channel(64).0;
        let host = Host {
            send,
            shutdown: CancellationToken::new(),
            workspace: crate::workspace::Workspace::from_env()?.map(Arc::new),
            audio_route,
            audio: audio.clone(),
        };
        let shutdown = host.shutdown.clone();
        let models = Models::new(db.clone(), state.clone())?;
        let mut actor = Self {
            host: host.clone(),
            db,
            state,
            models,
            jobs: JoinSet::new(),
            conversations: Conversations::default(),
            character_reactions: HashMap::new(),
            work: HashMap::new(),
            approvals: Approvals::default(),
            cursor: w::Cursor {
                epoch: id(),
                ..Default::default()
            },
            events: broadcast::channel(256).0,
            replay: VecDeque::with_capacity(256),
            activations: BTreeMap::new(),
            audio,
            audio_route: route,
            speech: Speech::default(),
            devices: HashMap::new(),
            device_ops: HashMap::new(),
            device_frames: HashMap::new(),
            operations: HashMap::new(),
            observations: HashMap::new(),
            eye_generation: 0,
            managed_device: std::env::var("ENE_HOST_LOCAL_DEVICE_ID")
                .ok()
                .and_then(|text| ClientId::try_from(text).ok()),
            device_grants: std::env::var("ENE_HOST_DEVICE_CAPABILITIES")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect(),
        };
        actor.restore(seeds).await?;
        let (initialized, mut ready) = oneshot::channel();
        let running = tokio::spawn(async move {
            // Register packages and migrate receivers before a schedule or embedding job can run.
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    result = &mut ready => if result.is_ok() { break; } else { return; },
                    job = receive.recv() => match job {
                        Some(job) => {
                            job(&mut actor).await;
                            actor.sync_audio_route();
                        }
                        None => return,
                    },
                }
            }
            actor.start_background().await;
            let mut timer = tokio::time::interval(Duration::from_secs(1));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    job = receive.recv() => match job {
                        Some(job) => {
                            job(&mut actor).await;
                            actor.sync_audio_route();
                        }
                        None => break,
                    },
                    outcome = actor.jobs.join_next(), if !actor.jobs.is_empty() => {
                        if outcome.is_some_and(|result| result.is_err()) {
                            tracing::error!("background worker failed");
                        }
                    }
                    _ = timer.tick() => {
                        if actor.tick().await.is_err() {
                            tracing::warn!("schedule processing failed");
                        }
                    }
                }
            }
            drop(receive);
            actor.approvals.pending.clear();
            actor.device_ops.clear();
            actor.models.mcp.clear().await;
            if tokio::time::timeout(Duration::from_secs(5), async {
                while actor.jobs.join_next().await.is_some() {}
            })
            .await
            .is_err()
            {
                actor.jobs.shutdown().await;
            }
        });
        let synced = host
            .call(|actor| Box::pin(crate::plugins::sync(&actor.db, &actor.state)))
            .await;
        if let Err(error) = synced {
            host.shutdown.cancel();
            running.await?;
            return Err(error);
        }
        initialized
            .send(())
            .map_err(|()| anyhow::anyhow!("actor stopped during initialization"))?;
        Ok((host, running))
    }

    async fn start_background(&mut self) {
        self.jobs.spawn(crate::memory::backfill(
            self.models.clone(),
            self.db.clone(),
            self.host.shutdown.clone(),
        ));
        let local = self.models.local.clone();
        let stop = self.host.shutdown.clone();
        self.jobs.spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    _ = timer.tick() => local.reap().await,
                }
            }
            local.stop_all().await;
        });
        if !cfg!(test) {
            let models = self.models.clone();
            let stop = self.host.shutdown.clone();
            self.jobs.spawn(async move {
                models.catalog.refresh(models.http, stop).await;
            });
        }
        // A character plugin learns which companions the host restored before
        // the first turn, so its own state is ready when the dialogue starts.
        for companion in self.conversations.companions() {
            if let Err(error) =
                crate::character::reactions::activate_character_plugins(self, &companion).await
            {
                tracing::debug!(%error, %companion, "character activation was not delivered");
            }
        }
    }

    /// Stores the bundled characters and companions of an empty state.
    async fn seed(&self, seeds: Vec<crate::character::bundled::Seed>) -> Result<()> {
        if seeds.is_empty() {
            tracing::warn!("no bundled character found; starting without a companion");
        }
        let mut tx = self.db.begin().await?;
        for seed in seeds {
            let mut character = seed.character;
            store::put_setting(&mut tx, &mut character).await?;
            if let Some(mut companion) = seed.companion {
                store::put_setting(&mut tx, &mut companion).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn restore(&mut self, seeds: Vec<crate::character::bundled::Seed>) -> Result<()> {
        crate::configuration::providers::split_openai_compatible(&self.db).await?;
        let mut db = self.db.acquire().await?;
        let companions = store::list::<w::Companion>(&mut db, "companion").await?;
        if companions.is_empty()
            && store::list::<w::Character>(&mut db, "character")
                .await?
                .is_empty()
        {
            self.seed(seeds).await?;
        }
        let activations: Vec<w::Activation> = store::list(&mut db, "activation").await?;
        drop(db);
        for active in activations {
            self.activations
                .insert(CompanionId::try_from(active.companion_id.clone())?, active);
        }
        // The restored activations are the first route an audio subscriber reads.
        self.sync_audio_route();
        for companion in companions {
            self.journal(&companion.id).await?;
        }
        self.restore_work().await
    }

    pub(crate) async fn journal(
        &mut self,
        companion: &str,
    ) -> Result<&mut crate::journal::Journal> {
        self.conversations
            .journal(companion, &self.db, self.host.shutdown.clone())
            .await
    }

    pub(crate) async fn companion(&self, id: &str) -> Result<w::Companion> {
        let mut db = self.db.acquire().await?;
        store::get(&mut db, "companion", id)
            .await?
            .ok_or_else(|| missing("companion not found"))
    }

    pub(crate) async fn connection(&self, id: &str) -> Result<w::Connection> {
        let mut db = self.db.acquire().await?;
        store::get(&mut db, "connection", id)
            .await?
            .ok_or_else(|| missing("connection not found"))
    }

    pub(crate) async fn selection(
        &self,
        companion: &w::Companion,
        role: Role,
    ) -> Result<(w::ModelSelection, w::Connection)> {
        let candidates: &[Role] = match role {
            Role::Reflection | Role::Perception => &[role, Role::Dialogue],
            Role::Policy => &[Role::Policy, Role::Work, Role::Dialogue],
            Role::Work => &[Role::Work, Role::Dialogue],
            // The reflex has no fallback: a companion without one answers with
            // the head alone, so a turn never waits on the head's model twice.
            Role::Reflex => &[Role::Reflex],
            _ => &[role],
        };
        let mut selection = candidates
            .iter()
            .find_map(|candidate| {
                companion
                    .models
                    .iter()
                    .find(|model| model.role == *candidate)
            })
            .cloned()
            .ok_or(ApiError(
                ErrorCode::FailedPrecondition,
                "model role has no provider",
            ))?;
        selection.role = role.into();
        let connection = self.connection(&selection.connection_id).await?;
        if !connection.enabled {
            return Err(ApiError(ErrorCode::FailedPrecondition, "provider disabled").into());
        }
        Ok((selection, connection))
    }

    /// Publishes the floor and the active devices for the audio hot paths.
    ///
    /// Every job that changes either is followed by this call, so a snapshot
    /// only ever lags the actor by the transition that is running right now.
    pub(crate) fn sync_audio_route(&self) {
        let next = Arc::new(AudioRoute {
            floor: self.speech.floor.clone(),
            activations: self
                .activations
                .iter()
                .map(|(companion, active)| {
                    (
                        companion.as_str().to_owned(),
                        active.device_id.clone(),
                        active.generation,
                    )
                })
                .collect(),
        });
        {
            let current = self.audio_route.borrow();
            if **current == *next {
                return;
            }
        }
        let _no_receivers = self.audio_route.send(next);
    }

    pub(crate) fn emit(&mut self, payload: Payload) {
        self.cursor.sequence += 1;
        let event = w::Event {
            cursor: Some(self.cursor.clone()).into(),
            payload: Some(payload),
            ..Default::default()
        };
        if self.replay.len() >= 256 {
            self.replay.pop_front();
        }
        self.replay.push_back(event.clone());
        let _no_receivers = self.events.send(event);
    }

    pub(crate) async fn subscribe_since(
        &self,
        after: Option<w::Cursor>,
    ) -> Result<(Vec<w::Event>, broadcast::Receiver<w::Event>)> {
        let receiver = self.events.subscribe();
        if let Some(after) = after
            && !after.epoch.is_empty()
            && after.epoch == self.cursor.epoch
            && after.sequence <= self.cursor.sequence
        {
            if after.sequence == self.cursor.sequence {
                return Ok((Vec::new(), receiver));
            }
            if let Some(oldest) = self.replay.front()
                && oldest.cursor.sequence <= after.sequence.saturating_add(1)
            {
                let events = self
                    .replay
                    .iter()
                    .filter(|event| event.cursor.sequence > after.sequence)
                    .cloned()
                    .collect();
                return Ok((events, receiver));
            }
        }
        let snapshot = self.snapshot().await?;
        let event = w::Event {
            cursor: snapshot.cursor.clone(),
            payload: Some(Payload::Snapshot(Box::new(snapshot))),
            ..Default::default()
        };
        Ok((vec![event], receiver))
    }

    pub(crate) async fn snapshot(&self) -> Result<w::Snapshot> {
        let mut db = self.db.acquire().await?;
        Ok(w::Snapshot {
            cursor: Some(self.cursor.clone()).into(),
            characters: store::list(&mut db, "character").await?,
            companions: store::list(&mut db, "companion").await?,
            approvals: self
                .approvals
                .pending
                .values()
                .filter(|pending| {
                    pending.card.device_id.is_empty()
                        || self
                            .activations
                            .get(pending.card.companion_id.as_str())
                            .is_some_and(|active| active.device_id == pending.card.device_id)
                })
                .map(|pending| pending.card.clone())
                .collect(),
            devices: self.devices.values().cloned().collect(),
            activations: self.activations.values().cloned().collect(),
            work: crate::work::active_work(self.work.values()),
            host_version: env!("CARGO_PKG_VERSION").into(),
            active_turns: self.active_turns(),
            ..Default::default()
        })
    }

    pub(crate) async fn announce_snapshot(&mut self) -> Result<()> {
        let mut snapshot = self.snapshot().await?;
        if let Some(cursor) = snapshot.cursor.as_option_mut() {
            cursor.sequence += 1;
        }
        self.emit(Payload::Snapshot(Box::new(snapshot)));
        Ok(())
    }

    /// Tells the client something without asking the companion to answer it.
    pub(crate) fn notice(&mut self, companion_id: String, text: String) {
        self.conversations.queue_notice(&companion_id, text.clone());
        self.emit(Payload::Notice(Box::new(w::Notice {
            companion_id,
            text,
            ..Default::default()
        })));
    }

    async fn tick(&mut self) -> Result<()> {
        self.tick_work().await;
        if let Some((companion, text)) = self.conversations.next_report() {
            self.trigger(&companion, text).await?;
        }
        crate::schedule::tick_schedule(self).await?;
        crate::device::expire_dispatches(self);
        let now = tokio::time::Instant::now();
        self.observations
            .retain(|_, observation| observation.expires > now);
        Ok(())
    }
}

pub(crate) fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}
