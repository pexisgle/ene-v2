//! The single actor: it owns the state of the host, and nothing else changes it.
//!
//! Everything that touches the state is a job sent through [`Host::call`], and the
//! actor runs one at a time on a thread of its own. What waits on a model, a plugin
//! or the network runs beside it, and comes back as another job that checks its
//! subject is still there.

use crate::{
    approval::Approvals,
    chat::Conversations,
    companion::bundled::{self, Bundled},
    connection::Key,
    credentials::Credentials,
    device::{Devices, grants, operations::Operations},
    error::{ApiError, Reason, missing, reject},
    keyring::Keychain,
    local::Local,
    mcp,
    model::{Assignment, Models},
    plugins::Plugins,
    running::Slots,
    store,
    voice::{AudioPacket, Floor, PhraseCache},
    workspace::Workspace,
};
use anyhow::{Context, Result};
use connectrpc::ErrorCode;
use ene_core::id::CompanionId;
use ene_rpc::{self as w, event::Payload, model_selection::Role};
use futures_util::future::LocalBoxFuture;
use sqlx::SqlitePool;
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

pub(crate) type Job = Box<dyn for<'a> FnOnce(&'a mut Actor) -> LocalBoxFuture<'a, ()> + Send>;

/// The host as everything off the actor reaches it: the way to the actor, which
/// owns its state, and the services that work beside it.
#[derive(Clone)]
pub(crate) struct Host {
    send: mpsc::Sender<Job>,
    pub shutdown: CancellationToken,
    pub workspace: Option<Workspace>,
    pub avatars: crate::companion::avatars::Avatars,
    /// The keys of the connections, and the store they are kept in.
    pub credentials: Credentials,
    /// The plugins on disk, what a person decided about each, and what they run.
    pub plugins: Plugins,
    /// The models the host runs itself.
    pub local: Local,
    /// Every model it reaches, its own among them.
    pub models: Models,
    /// The MCP sessions it keeps open, one per server it reached.
    pub mcp: Slots<mcp::Open>,
    /// How many input streams are open on each device: a voice that has not
    /// started there waits until the speaker is done.
    pub listening: watch::Sender<HashMap<String, usize>>,
    /// The packets every audio subscriber reads.
    pub audio: broadcast::Sender<AudioPacket>,
    /// The short phrases already spoken, which outlive any one utterance.
    pub phrases: Arc<PhraseCache>,
}

impl Host {
    pub(crate) async fn call<T: Send + 'static>(
        &self,
        job: impl AsyncFnOnce(&mut Actor) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (reply, receive) = oneshot::channel();
        self.send
            .send(Box::new(|actor| {
                Box::pin(async move {
                    let _closed = reply.send(job(actor).await);
                })
            }))
            .await
            .map_err(|_| ApiError(ErrorCode::Unavailable, "host is stopped".into()))?;
        receive
            .await
            .context("actor stopped while handling the request")?
    }
}

pub(crate) struct Actor {
    pub host: Host,
    pub db: SqlitePool,
    pub state: PathBuf,
    pub jobs: JoinSet<()>,
    /// What every companion is in the middle of.
    pub conversations: Conversations,
    pub work: HashMap<String, crate::work::InFlight>,
    /// The approval cards a client may answer and the revision they belong to.
    pub approvals: Approvals,
    pub events: broadcast::Sender<w::Event>,
    pub activations: BTreeMap<CompanionId, w::Activation>,
    /// Who is speaking, when anybody is.
    pub floor: Option<Floor>,
    pub devices: Devices,
    /// What the devices were asked to do and have not answered.
    pub operations: Operations,
    /// The newest screen report of each device.
    pub observations: HashMap<String, crate::device::perception::Observation>,
    pub grants: grants::Defaults,
}

/// What a host starts from. Everything a start decides is in here, so nothing
/// past this looks at how the host was started.
pub(crate) struct Setup {
    /// The private folder of everything it keeps.
    pub state: PathBuf,
    /// The characters it comes with.
    pub characters: Vec<Bundled>,
    /// The one place its secrets live.
    pub keychain: Keychain,
    /// The runtime of its own models.
    pub local: Local,
    /// The folder its own file tools work in.
    pub workspace: Option<Workspace>,
    pub grants: grants::Defaults,
}

fn event(payload: Payload) -> w::Event {
    w::Event {
        payload: Some(payload),
        ..Default::default()
    }
}

impl Actor {
    /// Reads the state of a host nothing runs yet.
    pub(crate) async fn open(setup: Setup) -> Result<(Self, mpsc::Receiver<Job>)> {
        let Setup {
            state,
            characters,
            keychain,
            local,
            workspace,
            grants,
        } = setup;
        let db = store::open(&state).await?;
        let (send, receive) = mpsc::channel::<Job>(128);
        let credentials = Credentials::new(db.clone(), keychain);
        let plugins = Plugins::new(db.clone(), state.clone());
        let host = Host {
            send,
            shutdown: CancellationToken::new(),
            workspace,
            avatars: crate::companion::avatars::Avatars::open(&state)?,
            models: Models::new(credentials.clone(), plugins.clone(), local.clone())?,
            mcp: Slots::default(),
            credentials,
            plugins,
            local,
            listening: watch::channel(HashMap::new()).0,
            audio: broadcast::channel(64).0,
            phrases: Arc::default(),
        };
        let mut actor = Self {
            host,
            db,
            state,
            jobs: JoinSet::new(),
            conversations: Conversations::default(),
            work: HashMap::new(),
            approvals: Approvals::default(),
            events: broadcast::channel(256).0,
            activations: BTreeMap::new(),
            floor: None,
            devices: HashMap::new(),
            operations: Operations::default(),
            observations: HashMap::new(),
            grants,
        };
        actor.restore(characters).await?;
        let unused = actor.host.plugins.forget_vanished().await?;
        let credentials = actor.host.credentials.clone();
        actor
            .jobs
            .spawn(async move { credentials.discard(unused).await });
        Ok((actor, receive))
    }

    /// Opens the state and runs the actor on a thread of its own, so its jobs
    /// may hold it while they wait and never move between threads. The receiver
    /// answers once the actor has stopped.
    pub(crate) async fn start(setup: Setup) -> Result<(Host, oneshot::Receiver<()>)> {
        let (actor, receive) = Self::open(setup).await?;
        let host = actor.host.clone();
        let (stopped, running) = oneshot::channel();
        let runtime = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name("ene-host-actor".into())
            .spawn(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "this thread runs nothing but the actor"
                )]
                runtime.block_on(actor.run(receive));
                let _waiting = stopped.send(());
            })?;
        Ok((host, running))
    }

    async fn run(mut self, mut receive: mpsc::Receiver<Job>) {
        let shutdown = self.host.shutdown.clone();
        self.start_background();
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            // A shutdown that has started wins over every queued job, so a
            // stopping host never writes.
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                job = receive.recv() => match job {
                    Some(job) => {
                        job(&mut self).await;
                    }
                    None => break,
                },
                outcome = self.jobs.join_next(), if !self.jobs.is_empty() => {
                    if outcome.is_some_and(|result| result.is_err()) {
                        tracing::error!("background worker failed");
                    }
                }
                _ = timer.tick() => {
                    self.tick().await;
                }
            }
        }
        drop(receive);
        self.close().await;
    }

    async fn close(&mut self) {
        self.approvals.clear();
        self.operations.close(&self.devices);
        self.host.mcp.clear();
        if tokio::time::timeout(Duration::from_secs(5), async {
            while self.jobs.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            self.jobs.shutdown().await;
        }
    }

    fn start_background(&mut self) {
        self.jobs.spawn(crate::memory::backfill(
            self.host.models.clone(),
            self.db.clone(),
            self.host.shutdown.clone(),
        ));
        let local = self.host.local.clone();
        let stop = self.host.shutdown.clone();
        let updating = local.clone().update_engines(stop.clone());
        self.jobs.spawn(updating);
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
    }

    /// Keeps the public catalog of models up to date from the network, which only a
    /// host someone uses needs.
    pub(crate) fn follow_catalog(&mut self) {
        let models = self.host.models.clone();
        let stop = self.host.shutdown.clone();
        self.jobs
            .spawn(async move { models.follow_catalog(stop).await });
    }

    async fn restore(&mut self, characters: Vec<Bundled>) -> Result<()> {
        bundled::offer(&self.db, &self.host.avatars, characters).await?;
        let mut db = self.db.acquire().await?;
        let activations: Vec<w::Activation> = store::list(&mut db).await?;
        let local = store::get::<w::Connection>(&mut db, crate::local::CONNECTION_ID).await?;
        let level = store::assignments(&mut db).await?.resource_level;
        drop(db);
        let level = level.as_known().unwrap_or_default();
        self.host.local.limit(level).await;
        // The host's own runtime is a provider from the start.
        if local.is_none() {
            self.save_connection(crate::local::connection(), Key::Keep)
                .await?;
        }
        for active in activations {
            self.activations
                .insert(CompanionId::try_from(active.companion_id.clone())?, active);
        }
        self.restore_work().await
    }

    pub(crate) async fn companion(&self, id: &str) -> Result<w::Companion> {
        let mut db = self.db.acquire().await?;
        store::get::<w::Companion>(&mut db, id)
            .await?
            .ok_or_else(|| missing("companion not found"))
    }

    pub(crate) async fn connection(&self, id: &str) -> Result<w::Connection> {
        let mut db = self.db.acquire().await?;
        store::get::<w::Connection>(&mut db, id)
            .await?
            .ok_or_else(|| reject(Reason::ProviderNotFound))
    }

    /// The companions activated on one device, which are the ones that hear it.
    pub(crate) fn on_device<'a>(&'a self, device: &'a str) -> impl Iterator<Item = &'a str> {
        self.activations
            .values()
            .filter(move |active| active.device_id == device)
            .map(|active| active.companion_id.as_str())
    }

    /// Who serves one role of a companion, or of the host on nobody's behalf, read
    /// here so a job can carry it.
    pub(crate) async fn assigned(
        &self,
        companion: Option<&w::Companion>,
        role: Role,
    ) -> Result<Assignment> {
        let mut db = self.db.acquire().await?;
        self.host.models.assigned(&mut db, companion, role).await
    }

    pub(crate) fn emit(&self, payload: Payload) {
        let _no_receivers = self.events.send(event(payload));
    }

    /// The whole state, and the events that follow it. Both are taken in the same
    /// step, so no change between the two is lost.
    pub(crate) async fn subscribe(&self) -> Result<([w::Event; 2], broadcast::Receiver<w::Event>)> {
        let receiver = self.events.subscribe();
        let snapshot = Payload::Snapshot(Box::new(self.snapshot().await?));
        let settings = Payload::Settings(Box::new(self.settings().await?));
        Ok(([event(snapshot), event(settings)], receiver))
    }

    pub(crate) async fn snapshot(&self) -> Result<w::Snapshot> {
        let mut db = self.db.acquire().await?;
        Ok(w::Snapshot {
            companions: store::list::<w::Companion>(&mut db).await?,
            approvals: self.approvals.cards().cloned().collect(),
            devices: self
                .devices
                .iter()
                .map(|(id, device)| device.wire(id.as_str()))
                .collect(),
            activations: self.activations.values().cloned().collect(),
            host_version: env!("CARGO_PKG_VERSION").into(),
            active_turns: self.active_turns(),
            ..Default::default()
        })
    }

    pub(crate) async fn announce_snapshot(&mut self) -> Result<()> {
        let snapshot = self.snapshot().await?;
        self.emit(Payload::Snapshot(Box::new(snapshot)));
        Ok(())
    }

    pub(crate) async fn announce_settings(&self) -> Result<()> {
        let settings = self.settings().await?;
        self.emit(Payload::Settings(Box::new(settings)));
        Ok(())
    }

    /// A step that fails is tried again on the next tick, and never keeps the
    /// ones after it from running.
    pub(crate) async fn tick(&mut self) {
        self.tick_work().await;
        let steps = [
            ("schedules", crate::schedule::queue_due(&self.db).await),
            ("inbox", crate::inbox::deliver(self).await),
            ("devices", crate::device::expire(self).await),
        ];
        for (step, result) in steps {
            if let Err(error) = result {
                tracing::warn!(step, %error, "a tick step failed");
            }
        }
        let now = tokio::time::Instant::now();
        self.observations
            .retain(|_, observation| observation.expires > now);
    }
}

pub(crate) fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}
