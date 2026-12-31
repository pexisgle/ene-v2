//! The host microkernel handle: what the kernel is made of, and the operations
//! that build it, subscribe to it and stop it. The companion, presence,
//! administration, stimulus and history operations live in the submodules
//! beside this file.

mod admin;
mod companions;
mod history;
mod presence;
mod stimulus;

use crate::{
    error::KernelResult,
    models::{BlobKeeper, ModelRouter},
    plugins::{EraseGeneration, KernelEnvironment, PluginRegistry, StimulusHandle},
    resident::{self, Order, clock::now_iso8601, idle},
    state::{CoreState, Frame},
};
use ene_domain::id::CompanionId;
use ene_plugin_abi::host::BlobReader;
use ene_protocol::control::{ActiveTurnState, PresenceState, ServerControlMessage};
use ene_store::{CoreStore, SettingsStore, credentials::SecretStore};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::{broadcast, mpsc};

pub(crate) use companions::refresh_blobs;
pub(crate) use stimulus::{
    attachment_text, gesture_only, stimulus_kind_from_name, stimulus_kind_name, stimulus_text, word,
};

/// The device a stimulus is shown as coming from when its sender is a plugin and
/// no presence is holding the companion: the host's own notice.
const HOST_CLIENT: &str = "host";

/// The stimulus metadata a hook sets to ask for a gesture with no words.
pub(crate) const GESTURE_ONLY: &str = "gesture_only";

/// The stimulus metadata a scheduler sets on the news it raises on its own.
const PROACTIVE: &str = "proactive";

/// The one directory inside a plugin's own folder that belongs to the person's
/// settings rather than to conversation data.
const SETTINGS_DIR: &str = "settings";

/// What the kernel is made of, shared by every job it runs.
pub(crate) struct KernelInner {
    pub(crate) store: CoreStore,
    pub(crate) settings: SettingsStore,
    secrets: SecretStore,
    pub(crate) state: Mutex<CoreState>,
    pub(crate) plugins: Arc<PluginRegistry>,
    pub(crate) router: Arc<ModelRouter>,
    /// The mailbox of each companion's resident loop.
    pub(crate) loops: Mutex<BTreeMap<CompanionId, mpsc::UnboundedSender<Order>>>,
    /// The host's blob store, when it has one: the turn that names a blob keeps
    /// it alive until no history still replays it.
    blobs: Option<Arc<dyn BlobKeeper>>,
    /// The companions whose summary is being written.
    compacting: Mutex<BTreeSet<CompanionId>>,
    /// The companions whose plugins are folding their backlog, which may take
    /// minutes and holds up no later summary.
    folding: Mutex<BTreeSet<CompanionId>>,
    /// Counts every erase of conversation data, so a summary computed before one
    /// is thrown away instead of describing a history that no longer exists, and
    /// a plugin's background hook can discard a write that is about to be stale.
    erase_generation: EraseGeneration,
    /// Held while one stimulus is accepted, so a message sent twice at once is
    /// saved once, and while an erasure runs, so nothing is saved in the middle
    /// of it and two erasures never pause loops in opposite orders.
    accepting: tokio::sync::Mutex<()>,
    /// Held while the kept blobs are recomputed, so the last write is always the
    /// one that read the newest rows.
    keeping: tokio::sync::Mutex<()>,
    /// How long one companion may hear nothing before it is offered an idle
    /// moment, in milliseconds ([`idle`]).
    idle_period_ms: AtomicU64,
}

impl KernelInner {
    /// Reads or changes the core state.
    pub(crate) fn with_state<T>(&self, run: impl FnOnce(&mut CoreState) -> T) -> T {
        let mut state = self.state.lock();
        run(&mut state)
    }

    pub(crate) fn claim_compaction(&self, companion_id: &CompanionId) -> bool {
        self.compacting.lock().insert(companion_id.clone())
    }

    pub(crate) fn release_compaction(&self, companion_id: &CompanionId) {
        self.compacting.lock().remove(companion_id);
    }

    pub(crate) fn claim_folding(&self, companion_id: &CompanionId) -> bool {
        self.folding.lock().insert(companion_id.clone())
    }

    pub(crate) fn release_folding(&self, companion_id: &CompanionId) {
        self.folding.lock().remove(companion_id);
    }

    /// The generation of the conversation data: every erase moves it on.
    pub(crate) fn erase_generation(&self) -> u64 {
        self.erase_generation.get()
    }

    /// How long one companion may hear nothing before it is offered an idle
    /// moment.
    pub(crate) fn idle_period(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.idle_period_ms.load(Ordering::Relaxed).max(1))
    }

    /// Whether the companion is being kept quiet right now.
    pub(crate) async fn is_quiet(&self, companion_id: &CompanionId) -> bool {
        crate::resident::quiet::is_quiet(&self.store, companion_id).await
    }

    /// Records that conversation data was erased, so work computed over the old
    /// history discards itself.
    fn bump_erase_generation(&self) {
        self.erase_generation.bump();
    }
}

/// The host microkernel handle.
#[derive(Clone)]
pub struct Kernel {
    inner: Arc<KernelInner>,
}

impl std::fmt::Debug for Kernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kernel")
            .field(
                "presences",
                &self.inner.with_state(|state| state.presences().count()),
            )
            .field(
                "active_turns",
                &self.inner.with_state(|state| state.active_turns().len()),
            )
            .finish()
    }
}

/// What a connection starts from: the state it needs, plus the frames sent
/// after it. Taken under one state lock, so nothing is missing and nothing
/// arrives twice.
#[derive(Debug)]
pub struct Subscription {
    pub presences: Vec<PresenceState>,
    pub active_turns: Vec<ActiveTurnState>,
    pub history_epoch: u64,
    pub frames: broadcast::Receiver<Frame>,
}

/// New plugin settings, the on/off switch and the pinned tools the person
/// approved.
#[derive(Clone, Debug, Default)]
pub struct PluginConfig {
    pub settings: Map<String, Value>,
    pub enabled: bool,
    pub approved_tools: Vec<String>,
}

impl Kernel {
    /// The handle of an already-built kernel, for code that holds its `Arc`.
    pub(crate) fn from_inner(inner: Arc<KernelInner>) -> Self {
        Self { inner }
    }

    /// Opens the kernel over one store, one secret store and one plugin
    /// registry, loading the stored companions. With a `BlobKeeper` the router
    /// reads an image by id, and a turn keeps the blobs its history names.
    pub async fn new(
        store: CoreStore,
        settings: SettingsStore,
        secrets: SecretStore,
        plugins: Arc<PluginRegistry>,
        blobs: Option<Arc<dyn BlobKeeper>>,
    ) -> KernelResult<Self> {
        // The model router reads a blob; only the kernel keeps one alive.
        let reader: Option<Arc<dyn BlobReader>> = blobs
            .as_ref()
            .map(|blobs| Arc::clone(blobs) as Arc<dyn BlobReader>);
        let router = Arc::new(ModelRouter::new(
            store.clone(),
            settings.clone(),
            secrets.clone(),
            plugins.clone(),
            reader.clone(),
        ));
        // Shared with every plugin context: a plugin may raise a stimulus, and a
        // background hook can tell that the history it read has been erased.
        let stimuli = StimulusHandle::default();
        let erasures = EraseGeneration::default();
        plugins.attach_host(KernelEnvironment {
            store: store.clone(),
            settings: settings.clone(),
            router: router.clone(),
            stimuli: stimuli.clone(),
            erasures: erasures.clone(),
        });
        let (frames, _) = broadcast::channel(crate::state::FRAME_CAPACITY);
        let mut state = CoreState::new(frames);
        let companions = store.list_companions().await?;
        for companion in &companions {
            // Nobody is connected yet, so a companion left on a device that
            // never comes back is placed on the next presence instead of
            // staying stuck where it was.
            state.set_residency(
                companion.id.clone(),
                None,
                companion.presence_epoch,
                companion.dismissed,
            );
        }
        // After a restart no turn can still be in flight, so the ones the last
        // run left open are closed as failed instead of hanging for ever, and
        // what they never answered goes back to the person.
        match store.recover_running_turns(&now_iso8601()).await {
            Ok(0) => {}
            Ok(marked) => tracing::info!(marked, "turns of the previous run were closed"),
            Err(error) => tracing::warn!(%error, "the turns of the previous run stay open"),
        }
        let inner = Arc::new(KernelInner {
            store,
            settings,
            secrets,
            state: Mutex::new(state),
            plugins,
            router,
            loops: Mutex::new(BTreeMap::new()),
            blobs,
            compacting: Mutex::new(BTreeSet::new()),
            folding: Mutex::new(BTreeSet::new()),
            erase_generation: erasures,
            accepting: tokio::sync::Mutex::new(()),
            keeping: tokio::sync::Mutex::new(()),
            idle_period_ms: AtomicU64::new(idle::PERIOD.as_secs().saturating_mul(1_000)),
        });
        // Nothing else sets it, so the handle takes the kernel exactly once.
        stimuli.attach(&inner);
        for companion in companions {
            resident::spawn(&inner, companion.id);
        }
        Ok(Self { inner })
    }

    /// The four-modality router, for the host app to reach directly.
    pub fn router(&self) -> Arc<ModelRouter> {
        self.inner.router.clone()
    }

    /// Changes how long a companion may hear nothing before it is offered an
    /// idle moment, in place of the default of twenty minutes. A test uses it to
    /// watch the wait without sleeping for twenty minutes.
    pub fn set_idle_period(&self, period: std::time::Duration) {
        let millis = u64::try_from(period.as_millis()).unwrap_or(u64::MAX).max(1);
        self.inner.idle_period_ms.store(millis, Ordering::Relaxed);
    }

    /// What a connection starts from, and the frames after it.
    pub fn subscribe(&self) -> Subscription {
        self.inner.with_state(|state| Subscription {
            presences: state.presence_states(),
            active_turns: state.active_turns(),
            history_epoch: state.history_epoch(),
            frames: state.frames(),
        })
    }

    /// Sends one frame only the host can build.
    pub fn notify(&self, message: ServerControlMessage) {
        self.inner.with_state(|state| state.announce(message));
    }

    /// Stops every loop and every loaded plugin, once, when the host stops
    /// serving. A turn still running is recorded as stopped, not failed.
    pub async fn shutdown(&self) {
        let accepting = self.inner.accepting.lock().await;
        // Each loop closes its turn and its record before it answers, so
        // nothing is half-written when the process goes away.
        let paused = self.pause_loops(None).await;
        // No mailbox is left, so every loop ends once it is let go.
        self.inner.loops.lock().clear();
        drop(paused);
        self.inner.plugins.shutdown_all().await;
        drop(accepting);
    }

    /// Every companion that has a loop, in id order.
    fn companions(&self) -> Vec<CompanionId> {
        self.inner.loops.lock().keys().cloned().collect()
    }

    /// Sends one order to a companion's loop, if it is still there.
    fn send_order(&self, companion_id: &CompanionId, order: Order) -> bool {
        self.inner
            .loops
            .lock()
            .get(companion_id)
            .is_some_and(|loops| loops.send(order).is_ok())
    }
}
