use crate::device::DeviceCommands as _;
use crate::memory::MemoryCommands as _;
use crate::schedule::ScheduleCommands as _;
use crate::voice::VoiceCommands as _;
use crate::work::WorkCommands as _;

use crate::{
    error::{ApiError, missing},
    journal::Journal,
    model::Models,
    store,
};
use anyhow::{Context, Result};
use connectrpc::ErrorCode;
use ene_domain::{ClientId, CompanionId};
use ene_rpc::{self as w, event::Payload, model_selection::Role};
use futures_util::future::BoxFuture;
use sqlx::SqlitePool;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

pub(crate) type Job = Box<dyn for<'a> FnOnce(&'a mut Actor) -> BoxFuture<'a, ()> + Send>;

/// Upper bound on queued non-forced notices per companion.
const PENDING_NOTICES: usize = 4;

#[derive(Clone)]
pub(crate) struct Host {
    send: mpsc::Sender<Job>,
    pub shutdown: CancellationToken,
    pub workspace: Option<std::sync::Arc<crate::workspace::Workspace>>,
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
}

pub(crate) struct Turn {
    pub id: String,
    pub cancel: CancellationToken,
}

pub(crate) struct Actor {
    pub host: Host,
    pub db: SqlitePool,
    pub state: PathBuf,
    pub journals: HashMap<String, Journal>,
    pub models: Models,
    pub jobs: JoinSet<()>,
    pub turns: HashMap<String, Turn>,
    pub groups: HashMap<String, Option<String>>,
    pub work: HashMap<String, crate::work::Work>,
    pub approvals: BTreeMap<String, crate::approval::Pending>,
    pub reflecting: HashMap<String, u64>,
    pub reports: VecDeque<(String, String)>,
    /// Notices a client must see but that must not force a dialogue turn. They
    /// wait here until the next turn drains them into its dynamic context.
    pub notices: HashMap<String, Vec<String>>,
    pub cursor: w::Cursor,
    pub events: broadcast::Sender<w::Event>,
    pub replay: VecDeque<w::Event>,
    pub activations: BTreeMap<CompanionId, w::Activation>,
    pub audio: broadcast::Sender<crate::voice::AudioPacket>,
    pub speech: HashMap<String, CancellationToken>,
    /// The `(companion_id, utterance_id)` currently allowed to play, so two
    /// companions never speak over each other.
    pub speech_floor: Option<(String, String)>,
    pub devices: HashMap<ClientId, w::Device>,
    pub device_ops: HashMap<String, crate::device::Dispatch>,
    pub operations: broadcast::Sender<w::DeviceOperation>,
    pub observations: HashMap<String, crate::device::perception::Observation>,
    pub eye_generation: u64,
    pub device_grants: Vec<String>,
    pub managed_device: Option<ClientId>,
    pub device_frames: HashMap<u64, crate::device::CaptureReceipt>,
}

impl Actor {
    pub(crate) async fn start(state: PathBuf) -> Result<(Host, tokio::task::JoinHandle<()>)> {
        let db = store::open(&state).await?;
        let (send, mut receive) = mpsc::channel::<Job>(128);
        let host = Host {
            send,
            shutdown: CancellationToken::new(),
            workspace: crate::workspace::Workspace::from_env()?.map(std::sync::Arc::new),
        };
        let shutdown = host.shutdown.clone();
        let models = Models::new(db.clone(), state.clone())?;
        // Embeddings the current model has not seen are filled in beside the
        // actor, so recall never waits for a backfill and state transitions
        // stay on the single actor.
        let backfill = tokio::spawn(crate::memory::backfill(
            models.clone(),
            db.clone(),
            shutdown.clone(),
        ));
        let mut actor = Self {
            host: host.clone(),
            db: db.clone(),
            state: state.clone(),
            journals: HashMap::new(),
            models,
            jobs: JoinSet::new(),
            turns: HashMap::new(),
            groups: HashMap::new(),
            work: HashMap::new(),
            approvals: BTreeMap::new(),
            reflecting: HashMap::new(),
            reports: VecDeque::new(),
            notices: HashMap::new(),
            cursor: w::Cursor {
                epoch: id(),
                ..Default::default()
            },
            events: broadcast::channel(256).0,
            replay: VecDeque::with_capacity(256),
            activations: BTreeMap::new(),
            audio: broadcast::channel(64).0,
            speech: HashMap::new(),
            speech_floor: None,
            devices: HashMap::new(),
            device_ops: HashMap::new(),
            device_frames: HashMap::new(),
            operations: broadcast::channel(64).0,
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
        actor.restore().await?;
        if !cfg!(test) {
            let models = actor.models.clone();
            let stop = shutdown.clone();
            actor.jobs.spawn(async move {
                models.catalog.refresh(models.http, stop).await;
            });
        }
        // A character plugin learns which companions the host restored before
        // the first turn, so its own state is ready when the dialogue starts.
        for companion in actor.journals.keys().cloned().collect::<Vec<_>>() {
            if let Err(error) = actor
                .character(&companion, ene_plugin::CharacterEvent::Activated)
                .await
            {
                tracing::debug!(%error, %companion, "character activation was not delivered");
            }
        }
        let running = tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(1));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    job = receive.recv() => match job {
                        Some(job) => job(&mut actor).await,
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
            receive.close();
            drop(receive);
            actor.approvals.clear();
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
            backfill.abort();
        });
        Ok((host, running))
    }

    async fn restore(&mut self) -> Result<()> {
        crate::legacy_companions::restore(&self.db, &self.state).await?;
        let mut db = self.db.acquire().await?;
        let companions = store::list::<w::Companion>(&mut db, "companion").await?;
        if companions.is_empty()
            && store::list::<w::Character>(&mut db, "character")
                .await?
                .is_empty()
        {
            let character = w::Character {
                id: "ene".into(),
                revision: 1,
                profile: Some(crate::character::default_profile()).into(),
                avatar: "assets/ENE.vrm".into(),
                ..Default::default()
            };
            let companion = w::Companion {
                id: "ene".into(),
                revision: 1,
                character_id: character.id.clone(),
                name: "エネ".into(),
                ..Default::default()
            };
            let mut tx = self.db.begin().await?;
            store::put(&mut tx, "character", &character.id, 0, &character).await?;
            store::put(&mut tx, "companion", &companion.id, 0, &companion).await?;
            tx.commit().await?;
        }
        let activations: Vec<w::Activation> = store::list(&mut db, "activation").await?;
        drop(db);
        for active in activations {
            self.activations
                .insert(CompanionId::try_from(active.companion_id.clone())?, active);
        }
        for companion in companions {
            self.journal(&companion.id).await?;
            self.restore_summary(&companion.id).await?;
        }
        self.restore_work().await
    }

    pub(crate) async fn journal(&mut self, companion: &str) -> Result<&mut Journal> {
        if !self.journals.contains_key(companion) {
            let journal = Journal::open(
                self.state
                    .join("conversations")
                    .join(format!("{companion}.jsonl")),
            )
            .await?;
            self.journals.insert(companion.to_owned(), journal);
        }
        self.journals
            .get_mut(companion)
            .context("conversation journal not loaded")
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
            work: store::list(&mut db, "work").await?,
            host_version: env!("CARGO_PKG_VERSION").into(),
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

    /// Tells the enabled host character plugins what happened to
    /// `companion_id` and applies the actions they ask for.
    ///
    /// Each plugin keeps its own state through [`crate::plugins::PluginServices`],
    /// so a `behavior` entrypoint sees the same values on the next event even
    /// though every call loads a fresh instance. Nothing here is on the reply
    /// path: a plugin that fails, changed on disk or runs past the dispatch
    /// deadline is skipped and the dialogue continues.
    pub(crate) async fn character(
        &mut self,
        companion_id: &str,
        event: ene_plugin::CharacterEvent,
    ) -> Result<()> {
        let companion = self.companion(companion_id).await?;
        let target = ene_plugin::CharacterTarget {
            device_id: self
                .activations
                .get(companion_id)
                .map_or_else(|| "host".to_owned(), |active| active.device_id.clone()),
            character_id: companion.character_id,
        };
        let cancel = self.host.shutdown.child_token();
        let actions = crate::plugins::character(&self.db, target, event, &cancel).await;
        for action in actions {
            match action {
                ene_plugin::CharacterAction::Speak { text } => {
                    self.speak_if_configured(companion_id, text).await?;
                }
                // An expression or a motion is rendered by the device that
                // owns the avatar, which a host plugin holds no binding to.
                other => tracing::debug!(?other, "character action has no host renderer"),
            }
        }
        Ok(())
    }

    pub(crate) fn report(&mut self, companion: String, message: String) {
        if self.reports.len() == 128 {
            self.reports.pop_front();
        }
        self.reports.push_back((companion, message));
    }

    /// Tells the client something without asking the companion to answer it.
    pub(crate) fn notice(&mut self, companion_id: String, text: String) {
        let pending = self.notices.entry(companion_id.clone()).or_default();
        if pending.len() == PENDING_NOTICES {
            pending.remove(0);
        }
        pending.push(text.clone());
        self.emit(Payload::Notice(Box::new(w::Notice {
            companion_id,
            text,
            ..Default::default()
        })));
    }

    async fn tick(&mut self) -> Result<()> {
        if let Some(index) = self
            .reports
            .iter()
            .position(|(companion, _)| !self.turns.contains_key(companion))
            && let Some((companion, text)) = self.reports.remove(index)
        {
            self.trigger(&companion, text).await?;
        }
        self.tick_schedule().await?;
        self.tick_work();
        self.expire_dispatches();
        crate::device::perception::expire(&mut self.observations);
        Ok(())
    }
}

pub(crate) fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}
