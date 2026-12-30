#![forbid(unsafe_code)]

//! Host microkernel: typed state machine, attention routing, the safety
//! pipeline, four-layer prompt assembly, model routing and dialogue execution.
//!
//! The kernel owns only what the target design gives the core: the continuous
//! timeline, the sliding summary, the immutable `Profile`, exclusive presence
//! residency, the unified tool safety pipeline, and the four-modality model
//! gateway. Memory, mind, approval policy, perception, work strategy and
//! providers are plugins, reachable only through `ene-plugin-abi`.
//!
//! [`CoreState`] is pure and synchronous: every rule about who is connected,
//! where a companion lives and which turn is running is decided in one place,
//! and each transition sends the frames it implies while the state lock is
//! held. [`Kernel`] is the thin async shell around it: it runs jobs and stores
//! rows. A connection starts from a snapshot and then receives those frames;
//! nothing is replayed from before it.

pub mod clock;
mod compact;
mod dialogue;
pub mod error;
mod history;
mod idle;
pub mod models;
pub mod plugins;
pub mod prompt;
mod quiet;
mod resident;
pub mod settings;
pub mod state;

use crate::{
    clock::now_iso8601,
    dialogue::TurnPlan,
    models::{
        ModelRouter, StoredConnection, StoredModelAssignment, delete_connection, list_connections,
        list_model_assignments, put_connection, put_model_assignments, query_usage,
    },
    plugins::{
        EraseGeneration, HostContextFactory, KernelHostContext, OnStimulusOutcome, PluginRegistry,
        StimulusHandle,
    },
    resident::{Order, StopTarget},
    state::CoreState,
};
use ene_domain::{
    character::BundledCharacter,
    id::{BlobId, ClientId, CompanionId, ConnectionId, MessageId, PluginId, TurnId, UtteranceId},
    safety::{
        Answerer, Attachment, ConversationTurn, FrozenCall, InteractionRequest, Stimulus,
        StimulusKind, ToolApprovalContext,
    },
    types::{SpeakerKind, Urgency},
};
use ene_plugin_abi::{
    host::{BlobReader, HostContext, HostPlugin, ProviderProbeResult},
    model::{Message, ProviderModelInfo, blob_reference_id},
};
use ene_protocol::{
    control::{ActiveTurnState, PresenceState, ServerControlMessage},
    http::{HostSettingsView, PutHostSettingsRequest},
};
use ene_store::{
    CoreStore,
    companions::{NewCompanion, StoredCompanion},
    credentials::SecretStore,
    timeline::{HistoryPage, NewMessage, StoredMessage},
    usage::UsageRow,
    work::NewInboxItem,
};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub use error::{KernelError, KernelResult};
pub use models::{
    BlobKeeper, ModelCatalog, ResolvedModel, SlotRequest, is_slot_configured, resolve_model_slot,
};
pub use plugins::{BeforeToolDecision, PluginHealth, PluginView};
pub use prompt::{DialoguePrompt, PresenceView, PromptContext, build_dialogue_messages};
pub use settings::{HOST_SETTINGS_ID, HostSettings, KIND_HOST_SETTINGS};
pub use state::{
    ClientHello, CompanionResidency, Frame, NodeDeclaration, PresenceDeclaration, chat_payload,
};

/// How much history the interaction-answer check reads when looking for the
/// person's own words.
const EVIDENCE_PAGE: u32 = 200;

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

    fn claim_compaction(&self, companion_id: &CompanionId) -> bool {
        self.compacting.lock().insert(companion_id.clone())
    }

    fn release_compaction(&self, companion_id: &CompanionId) {
        self.compacting.lock().remove(companion_id);
    }

    fn claim_folding(&self, companion_id: &CompanionId) -> bool {
        self.folding.lock().insert(companion_id.clone())
    }

    fn release_folding(&self, companion_id: &CompanionId) {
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
        quiet::is_quiet(&self.store, companion_id).await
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
    pub voice_floor_client_id: Option<ClientId>,
    pub active_turns: Vec<ActiveTurnState>,
    pub history_epoch: u64,
    pub frames: broadcast::Receiver<Frame>,
}

/// How a confirmation was answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InteractionAnswer {
    /// The person pressed a choice on the card.
    Card { choice_id: String },
    /// The head read the person's own words.
    Message { message_id: MessageId },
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
    /// registry, loading the companions that are already stored.
    ///
    /// A host with a blob store opens it with [`Kernel::with_blob_reader`]
    /// instead, so a plugin can read an image's bytes by id.
    pub async fn new(
        store: CoreStore,
        secrets: SecretStore,
        plugins: Arc<PluginRegistry>,
    ) -> KernelResult<Self> {
        Self::build(store, secrets, plugins, None).await
    }

    /// The same kernel, with the host's `BlobStore` behind it: a plugin reads an
    /// image's bytes by id, and a turn keeps the blobs its history names past
    /// their TTL.
    pub async fn with_blob_reader(
        store: CoreStore,
        secrets: SecretStore,
        plugins: Arc<PluginRegistry>,
        blobs: Arc<dyn BlobKeeper>,
    ) -> KernelResult<Self> {
        Self::build(store, secrets, plugins, Some(blobs)).await
    }

    /// Opens the kernel and hands out the callback surface of each plugin.
    async fn build(
        store: CoreStore,
        secrets: SecretStore,
        plugins: Arc<PluginRegistry>,
        blobs: Option<Arc<dyn BlobKeeper>>,
    ) -> KernelResult<Self> {
        // Plugins read a blob; only the kernel keeps one alive.
        let reader: Option<Arc<dyn BlobReader>> = blobs
            .as_ref()
            .map(|blobs| Arc::clone(blobs) as Arc<dyn BlobReader>);
        let router = Arc::new(ModelRouter::new(
            store.clone(),
            secrets.clone(),
            plugins.clone(),
            reader.clone(),
        ));
        // Filled in once the kernel exists, so a plugin can raise a stimulus
        // without the kernel and its contexts holding each other alive.
        let stimuli = StimulusHandle::default();
        // Shared with every plugin context, so a background hook can tell that
        // the history it was reading has been erased.
        let erasures = EraseGeneration::default();
        plugins.attach_host(Arc::new(KernelEnvironment {
            store: store.clone(),
            router: router.clone(),
            blobs: reader,
            stimuli: stimuli.clone(),
            erasures: erasures.clone(),
        }));
        let (frames, _) = broadcast::channel(state::FRAME_CAPACITY);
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

    /// Registers one plugin. A bundled plugin starts with its `head_pinned`
    /// tools approved; an external one waits for the person.
    pub async fn register_plugin(
        &self,
        plugin: Arc<dyn HostPlugin>,
        bundled: bool,
    ) -> KernelResult<PluginId> {
        self.inner.plugins.register(plugin, bundled).await
    }

    /// Gives every bundled character a companion, leaving the ones already
    /// here untouched so a person's history is never reset by an update.
    pub async fn bootstrap_bundled_characters(
        &self,
        characters: Vec<BundledCharacter>,
    ) -> KernelResult<Vec<CompanionId>> {
        let mut created = Vec::new();
        for character in characters {
            if self
                .inner
                .store
                .get_companion(&character.id)
                .await?
                .is_some()
            {
                continue;
            }
            let new = NewCompanion {
                id: character.id.clone(),
                avatar_sha256: None,
                profile: character.profile,
                voices_json: "[]".to_owned(),
            };
            self.inner
                .store
                .put_companion(0, &new, &now_iso8601())
                .await?;
            let companion_id = character.id;
            self.inner
                .with_state(|state| state.set_residency(companion_id.clone(), None, 0, false));
            resident::spawn(&self.inner, companion_id.clone());
            created.push(companion_id);
        }
        Ok(created)
    }

    /// Registers what a client declares and answers the companions it received.
    pub async fn connect_client(&self, hello: ClientHello) -> KernelResult<Vec<CompanionId>> {
        let client_id = hello.client_id.clone();
        self.inner.with_state(|state| state.connect_client(&hello));
        let placed: Vec<CompanionId> = self.inner.with_state(|state| {
            let known: Vec<CompanionId> = self.companions();
            known
                .into_iter()
                .filter(|id| state.place_companion_if_unheld(&client_id, id))
                .collect()
        });
        for companion_id in &placed {
            self.persist_presence(companion_id, Some(&client_id), false)
                .await;
            self.send_order(companion_id, Order::Inbox);
        }
        Ok(self
            .inner
            .with_state(|state| state.companions_on(&client_id)))
    }

    /// Replaces what a connected client declares, without moving a companion.
    pub async fn update_client(&self, hello: ClientHello) -> KernelResult<()> {
        if self
            .inner
            .with_state(|state| state.roles_of(&hello.client_id))
            .is_empty()
        {
            return Err(KernelError::not_found(format!(
                "{} is not connected",
                hello.client_id
            )));
        }
        self.inner.with_state(|state| state.update_client(&hello));
        Ok(())
    }

    /// Forgets a client and frees the companions that were on it.
    pub async fn disconnect_client(&self, client_id: &ClientId) -> KernelResult<()> {
        let vacated: Vec<CompanionId> = self.inner.with_state(|state| {
            let known = self.companions();
            let freed = known
                .into_iter()
                .filter(|id| state.vacate_companion(client_id, id))
                .collect();
            state.disconnect_client(client_id);
            freed
        });
        for companion_id in &vacated {
            self.persist_presence(companion_id, None, false).await;
        }
        Ok(())
    }

    /// Moves a companion to the presence the person just called it to, and
    /// answers the new presence generation. A reply already in flight keeps
    /// running and is redrawn on the new presence. A device that is not
    /// connected as a presence has no place to call it to.
    pub async fn call_companion(
        &self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        if !self.inner.loops.lock().contains_key(companion_id) {
            return Err(KernelError::not_found(format!("companion {companion_id}")));
        }
        let epoch = self
            .inner
            .with_state(|state| state.call_companion(client_id, companion_id))?;
        self.persist_presence(companion_id, Some(client_id), false)
            .await;
        self.send_order(companion_id, Order::Inbox);
        Ok(epoch)
    }

    /// Puts a companion to rest until it is called again.
    pub async fn dismiss_companion(
        &self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        if !self.inner.loops.lock().contains_key(companion_id) {
            return Err(KernelError::not_found(format!("companion {companion_id}")));
        }
        let epoch = self
            .inner
            .with_state(|state| state.dismiss_companion(client_id, companion_id))?;
        self.persist_presence(companion_id, None, true).await;
        Ok(epoch)
    }

    async fn persist_presence(
        &self,
        companion_id: &CompanionId,
        client_id: Option<&ClientId>,
        dismissed: bool,
    ) {
        if let Err(error) = self
            .inner
            .store
            .set_companion_presence(companion_id, client_id, dismissed, &now_iso8601())
            .await
        {
            tracing::warn!(%error, companion = %companion_id, "the companion presence was not saved");
        }
    }

    /// What a connection starts from, and the frames after it.
    pub fn subscribe(&self) -> Subscription {
        self.inner.with_state(|state| Subscription {
            presences: state.presence_states(),
            voice_floor_client_id: state.voice_floor_client_id().cloned(),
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

    /// Every companion, in id order.
    pub async fn list_companions(&self) -> KernelResult<Vec<StoredCompanion>> {
        Ok(self.inner.store.list_companions().await?)
    }

    /// Creates or re-profiles a companion and answers its new revision.
    ///
    /// On an update (`expected_revision > 0`), an empty `voices_json` keeps
    /// the companion's previously saved voices intact so the HTTP layer does
    /// not need to read the store directly.
    pub async fn put_companion(
        &self,
        mut companion: NewCompanion,
        expected_revision: u64,
    ) -> KernelResult<u64> {
        let companion_id = companion.id.clone();
        if expected_revision > 0 && companion.voices_json.trim().is_empty() {
            companion.voices_json = self
                .inner
                .store
                .get_companion(&companion_id)
                .await?
                .map_or_else(|| "[]".to_owned(), |saved| saved.voices_json);
        } else if companion.voices_json.trim().is_empty() {
            companion.voices_json = "[]".to_owned();
        }
        let revision = self
            .inner
            .store
            .put_companion(expected_revision, &companion, &now_iso8601())
            .await?;
        if expected_revision == 0 {
            self.inner
                .with_state(|state| state.set_residency(companion_id.clone(), None, 0, false));
            resident::spawn(&self.inner, companion_id);
        }
        Ok(revision)
    }

    /// Recomputes kept blobs across every companion (called on startup after
    /// reopening a persistent blob store).
    pub async fn refresh_all_blobs(&self) {
        for companion_id in self.companions() {
            refresh_blobs(&self.inner, &companion_id).await;
        }
    }

    /// Deletes a companion, its timeline and what only it remembered.
    ///
    /// A companion that is answering right now is refused: the reply it is
    /// writing belongs to the timeline this would remove, so the person stops
    /// it first.
    pub async fn delete_companion(
        &self,
        companion_id: &CompanionId,
        delete_shared_messages: bool,
    ) -> KernelResult<()> {
        let accepting = self.inner.accepting.lock().await;
        if self
            .inner
            .with_state(|state| state.has_active_turn(companion_id))
        {
            return Err(KernelError::conflict(format!(
                "{companion_id} is answering; stop the reply first"
            )));
        }
        let scope = if delete_shared_messages {
            None
        } else {
            Some(companion_id)
        };
        let paused = self.pause_loops(scope).await;
        let unfinished = self
            .delete_companion_rows(companion_id, delete_shared_messages)
            .await;
        resume_loops(paused);
        drop(accepting);
        let unfinished = unfinished?;
        if unfinished.is_empty() {
            Ok(())
        } else {
            Err(KernelError::partial_erase(format!(
                "{companion_id} is gone, but these plugins did not confirm: {}",
                plugin_list(&unfinished)
            )))
        }
    }

    /// Deletes the companion's rows and tells the plugins, answering what did
    /// not confirm.
    async fn delete_companion_rows(
        &self,
        companion_id: &CompanionId,
        delete_shared_messages: bool,
    ) -> KernelResult<Vec<PluginId>> {
        self.inner.bump_erase_generation();
        self.inner
            .store
            .delete_companion(companion_id, delete_shared_messages, &now_iso8601())
            .await?;
        // What a plugin was handed of this timeline, and the prefix it last gave
        // it, describe a companion that is gone.
        self.inner
            .plugins
            .forget_cursors(Some(companion_id), None)
            .await;
        self.inner
            .plugins
            .forget_companion_prefixes(Some(companion_id));
        refresh_blobs(&self.inner, companion_id).await;
        self.inner
            .with_state(|state| state.delete_companion(companion_id));
        // The sender goes too, and its loop ends with the channel.
        self.inner.loops.lock().remove(companion_id);
        Ok(self
            .inner
            .plugins
            .run_on_companion_deleted(companion_id, &CancellationToken::new())
            .await)
    }

    /// Every provider connection, in id order.
    pub async fn list_connections(&self) -> KernelResult<Vec<StoredConnection>> {
        list_connections(&self.inner.store).await
    }

    /// Writes one connection, keeping its secret out of the database.
    pub async fn put_connection(
        &self,
        connection: StoredConnection,
        secret: Option<&str>,
        expected_revision: u64,
    ) -> KernelResult<u64> {
        put_connection(
            &self.inner.store,
            &self.inner.secrets,
            &connection,
            secret,
            expected_revision,
        )
        .await
    }

    /// Removes a connection and its secret.
    pub async fn delete_connection(&self, connection_id: &ConnectionId) -> KernelResult<()> {
        delete_connection(&self.inner.store, &self.inner.secrets, connection_id).await
    }

    /// Asks one connection whether it answers.
    pub async fn probe_connection(
        &self,
        connection_id: &ConnectionId,
    ) -> KernelResult<ProviderProbeResult> {
        self.inner.router.probe(connection_id).await
    }

    /// The models one connection offers.
    pub async fn list_provider_models(
        &self,
        connection_id: &ConnectionId,
    ) -> KernelResult<Vec<ProviderModelInfo>> {
        self.inner.router.list_models(connection_id).await
    }

    /// Every model assignment, in record id order.
    pub async fn list_model_assignments(&self) -> KernelResult<Vec<StoredModelAssignment>> {
        list_model_assignments(&self.inner.store).await
    }

    /// Replaces the assignments with exactly these, each with the revision it
    /// was edited from; one stale revision refuses the whole save and changes
    /// nothing.
    pub async fn put_model_assignments(
        &self,
        assignments: Vec<(StoredModelAssignment, u64)>,
    ) -> KernelResult<()> {
        put_model_assignments(&self.inner.store, &assignments).await
    }

    /// The daily usage rows in one day range.
    pub async fn query_usage(
        &self,
        from_day: Option<&str>,
        to_day: Option<&str>,
    ) -> KernelResult<Vec<UsageRow>> {
        query_usage(&self.inner.store, from_day, to_day).await
    }

    /// The host-wide settings, with the revision a save must base on.
    pub async fn host_settings(&self) -> KernelResult<HostSettingsView> {
        settings::view(&self.inner.store).await
    }

    /// Saves the host-wide settings. An unknown IANA timezone is refused by
    /// name, and a save based on a revision that has moved since is refused
    /// rather than applied over the change it missed.
    pub async fn put_host_settings(
        &self,
        request: PutHostSettingsRequest,
    ) -> KernelResult<HostSettingsView> {
        settings::save(&self.inner.store, request).await
    }

    /// Writes one consistent copy of the whole database to `dest`, answering
    /// how many bytes it wrote. The host keeps serving while it runs.
    pub async fn backup_database(&self, dest: &Path) -> KernelResult<u64> {
        Ok(self.inner.store.backup_to(dest).await?)
    }

    /// Runs one typed standard resource route (`/v1/memories`, `/v1/mind`,
    /// `/v1/skills`, `/v1/schedules`, `/v1/audit`) against the plugin that
    /// declares its `action_sets`.
    ///
    /// No enabled plugin behind a page is `409 plugin_disabled`, never an empty
    /// list: the person turned that capability off, and the screen says so.
    pub async fn dispatch_action_set(
        &self,
        set: &str,
        action: &str,
        params: Value,
    ) -> KernelResult<Value> {
        self.inner
            .plugins
            .invoke_action_set(set, action, params)
            .await
    }

    /// The recent turns of one companion's conversation, for the
    /// one-roundtrip Auto screening a `before_tool` hook reads
    /// ([work](docs/design/work.md)).
    pub async fn recent_conversation_turns(
        &self,
        companion_id: &CompanionId,
        limit: u32,
    ) -> KernelResult<Vec<ConversationTurn>> {
        let page = self
            .inner
            .store
            .list_history(Some(companion_id), None, None, limit)
            .await?;
        Ok(page.messages.into_iter().map(conversation_turn).collect())
    }

    /// Moves one confirmation from the companion to the person, and answers
    /// whether it moved: the `companion -> user` escalation.
    pub fn escalate_interaction_to_user(&self, request: &mut InteractionRequest) -> bool {
        request.escalate_to_user()
    }

    /// Every plugin and the state the person gave it.
    pub fn list_plugins(&self) -> Vec<PluginView> {
        self.inner.plugins.views()
    }

    /// Applies new plugin settings and the on/off switch.
    ///
    /// When `expected_revision` is `Some(rev)`, the write enforces optimistic
    /// locking atomically inside SQLite and fails with `changed_elsewhere` if
    /// the stored revision moved.
    pub async fn configure_plugin(
        &self,
        plugin_id: &PluginId,
        config: PluginConfig,
        expected_revision: Option<u64>,
    ) -> KernelResult<u64> {
        self.inner
            .plugins
            .configure(
                plugin_id,
                config.settings,
                config.enabled,
                config.approved_tools,
                expected_revision,
            )
            .await
    }

    /// Runs one `POST /v1/plugins/{id}/action` action.
    pub async fn invoke_plugin_action(
        &self,
        plugin_id: &PluginId,
        action: &str,
        params: Value,
    ) -> KernelResult<Value> {
        self.inner
            .plugins
            .invoke_action(plugin_id, action, params)
            .await
    }

    /// Erases one plugin's own data and tells that plugin about it.
    ///
    /// With no companion, everything the plugin kept goes and it is told so with
    /// `EraseScope::All`. With one, only that companion's conversation data is
    /// announced: the plugin's KV and data directory have no companion column,
    /// so wiping them would erase the other companions' data too.
    pub async fn erase_plugin_data(
        &self,
        plugin_id: &PluginId,
        companion_id: Option<&CompanionId>,
    ) -> KernelResult<()> {
        if !self.inner.plugins.knows(plugin_id) {
            return Err(KernelError::not_found(format!("plugin {plugin_id}")));
        }
        let input = match companion_id {
            Some(companion_id) => ene_plugin_abi::hooks::OnHistoryErasedInput {
                scope: ene_plugin_abi::hooks::EraseScope::Conversation,
                companion_id: Some(companion_id.clone()),
            },
            None => {
                self.inner.plugins.erase_data(plugin_id).await?;
                ene_plugin_abi::hooks::OnHistoryErasedInput {
                    scope: ene_plugin_abi::hooks::EraseScope::All,
                    companion_id: None,
                }
            }
        };
        let unfinished = self
            .inner
            .plugins
            .run_on_history_erased_for(plugin_id, &input, &CancellationToken::new())
            .await;
        if unfinished.is_empty() {
            Ok(())
        } else {
            Err(KernelError::partial_erase(format!(
                "{plugin_id} data is gone, but these plugins did not confirm: {}",
                plugin_list(&unfinished)
            )))
        }
    }

    /// Accepts one stimulus, records the person's words and starts the turns
    /// that answer it. Answers whether a companion took it up: `false` when a
    /// hook dropped it or every companion was busy.
    ///
    /// The stimulus id of `user.text` is the utterance the client made, so a
    /// resend is answered here without running again, even after a restart.
    ///
    /// Only `user.text` is the person speaking: it is saved as typed, before any
    /// hook, and counts as received once it is saved. Nothing else enters the
    /// history as their words, which could answer a confirmation.
    ///
    /// The images of the stimulus travel as its `blob_ids`: the plan names them
    /// and the model router reads the bytes right before the call.
    pub async fn submit_stimulus(
        &self,
        client_id: &ClientId,
        mut stimulus: Stimulus,
    ) -> KernelResult<bool> {
        state::check_urgency(&stimulus)?;
        // Held while this one is accepted, so the same message sent twice at once
        // is still saved once.
        let accepting = self.inner.accepting.lock().await;
        if stimulus.kind == StimulusKind::UserText
            && self
                .inner
                .store
                .has_user_utterance(&UtteranceId::from(stimulus.id.clone()))
                .await?
        {
            return Ok(true);
        }
        let targets = self.targets(client_id, &stimulus).await?;
        // A companion no loop holds is refused before the words are saved.
        if let Some(missing) = targets
            .iter()
            .find(|companion_id| !self.inner.loops.lock().contains_key(companion_id))
        {
            return Err(KernelError::not_found(format!("companion {missing}")));
        }
        // The attention hooks read the companion a stimulus is for: its own
        // frequency, limits and unanswered count hang off that field, and what
        // the person says resets the count of the companion that answers it. The
        // choice is fixed here, before any hook sees the stimulus.
        stimulus.target_companion_id = targets.first().cloned();
        let person = stimulus.kind == StimulusKind::UserText;
        // What the person says is numbered after the reply it cut off, so every
        // loop settles its turn before the words are saved and then waits for
        // the plan that answers them. Nothing here holds a loop while it waits
        // for a lock, and no lock is held while it waits for a loop, so two
        // submits, a hook, an erasure and a deletion never wait on each other.
        // Dropping the senders below releases the loops on every other path.
        let mut yielded = Vec::new();
        if person {
            for companion_id in &targets {
                let (settled, settles) = oneshot::channel();
                let (words, waits_for_words) = oneshot::channel();
                if self.send_order(
                    companion_id,
                    Order::Yield {
                        settled,
                        words: waits_for_words,
                    },
                ) {
                    yielded.push((companion_id.clone(), words, settles));
                }
            }
            for (_, _, settles) in &mut yielded {
                settles.await.ok();
            }
        }
        let said = if person {
            Some(Arc::new(
                self.save_user_words(client_id, &stimulus, &targets).await?,
            ))
        } else {
            None
        };
        drop(accepting);
        // The person asked for silence: what the host raises on its own is
        // dropped before any hook hears it, or kept for a later turn.
        if !person {
            let Some(target) = targets.first() else {
                return Ok(false);
            };
            if !self.apply_quiet(target, &mut stimulus).await {
                return Ok(false);
            }
        }
        let takes_words = !yielded.is_empty();
        let cancel = CancellationToken::new();
        if self
            .inner
            .plugins
            .run_on_stimulus(&mut stimulus, &cancel)
            .await
            == OnStimulusOutcome::Drop
        {
            // The loops waiting for these words are let go by dropping their
            // plans, and go on as if nothing had been said.
            return Ok(false);
        }
        if person {
            let record = StimulusRecord {
                client_id,
                stimulus: &stimulus,
                said,
            };
            // Every plan is built before any is handed over: once the record
            // lets go, the plan one loop runs is the last owner of the words, so
            // a failed turn can still take them back.
            let plans: Vec<(oneshot::Sender<TurnPlan>, TurnPlan)> = yielded
                .into_iter()
                .map(|(companion_id, words, _)| (words, record.plan(companion_id)))
                .collect();
            drop(record);
            for (words, plan) in plans {
                words.send(plan).ok();
            }
            return Ok(takes_words);
        }
        self.offer_news(client_id, &stimulus, targets).await
    }

    /// The same, for a stimulus that is not the person's own words: offered to
    /// the loop when it must not wait, and written into the inbox when it may.
    async fn offer_news(
        &self,
        client_id: &ClientId,
        stimulus: &Stimulus,
        targets: Vec<CompanionId>,
    ) -> KernelResult<bool> {
        let record = StimulusRecord {
            client_id,
            stimulus,
            said: None,
        };
        let plans: Vec<TurnPlan> = targets
            .into_iter()
            .map(|companion_id| record.plan(companion_id))
            .collect();
        // Only the plans a loop accepted may still answer, so this one lets go
        // before any of them is handed over.
        drop(record);
        let mut taken = false;
        for plan in plans {
            let companion_id = plan.companion_id.clone();
            if stimulus.urgency == Urgency::Queue {
                self.enqueue_stimulus(&companion_id, stimulus).await?;
                if self.send_order(&companion_id, Order::Inbox) {
                    taken = true;
                }
                continue;
            }
            let (accepted, answer) = oneshot::channel();
            if !self.send_order(
                &companion_id,
                Order::Stimulus {
                    plan,
                    urgency: stimulus.urgency,
                    accepted,
                },
            ) {
                continue;
            }
            if let Ok(true) = answer.await {
                taken = true;
            }
        }
        Ok(taken)
    }

    /// Whether one plugin may raise stimuli: it is loaded, the person left it
    /// on, it answers, and it declared `stimulus_sources`.
    pub fn declares_stimulus_sources(&self, plugin_id: &PluginId) -> bool {
        self.inner.plugins.declares_stimulus_sources(plugin_id)
    }

    /// Holds back what the person asked not to hear, and answers whether the
    /// stimulus may still go on to the hooks.
    ///
    /// A quiet window only holds back the noise the host makes on its own: a
    /// proactive schedule becomes a background note for the next turn instead of
    /// waking one, and an observation, a device event or an idle moment is
    /// dropped before any hook hears it. The person's own words, their touches,
    /// their own schedules and the reports of work they asked for all still
    /// arrive ([core-concepts](docs/design/core-concepts.md) 3).
    async fn apply_quiet(&self, companion_id: &CompanionId, stimulus: &mut Stimulus) -> bool {
        if !self.inner.is_quiet(companion_id).await {
            return true;
        }
        match stimulus.kind {
            StimulusKind::PresenceObservation
            | StimulusKind::NodeEvent
            | StimulusKind::TimeIdle => {
                tracing::info!(
                    companion = %companion_id,
                    kind = ?stimulus.kind,
                    "a stimulus was dropped because the person asked for quiet"
                );
                false
            }
            // A schedule the companion set for itself is news, not a reason to
            // talk over the silence: the next turn carries it instead.
            StimulusKind::ScheduleDue if is_proactive(stimulus) => {
                stimulus.urgency = Urgency::Background;
                true
            }
            _ => true,
        }
    }

    /// Accepts one stimulus a plugin raised: the `on_stimulus` chain hears it
    /// first, then the one companion it is for takes it.
    ///
    /// A switch that fires while the person is away has no presence to arrive
    /// on, so it is delivered as the host's own notice and the inbox keeps it
    /// for the next turn instead of being lost.
    ///
    /// One stimulus is answered by one companion, never by every companion at
    /// once, for the same reason the person's own words pick one target: a house
    /// with three companions must not answer one alarm three times.
    pub(crate) async fn emit_plugin_stimulus(
        &self,
        plugin_id: &PluginId,
        mut stimulus: Stimulus,
    ) -> KernelResult<()> {
        state::check_urgency(&stimulus)?;
        let target = self.stimulus_target(&stimulus)?;
        // The hooks read the companion the stimulus is for, so the one chosen is
        // written on it before the chain runs.
        stimulus.target_companion_id = Some(target.clone());
        // The person asked for silence: noise the host raises on its own is
        // dropped before any hook hears it, and the companion's own proactive
        // schedule is kept as a background note for the next turn instead of
        // waking one now.
        if !self.apply_quiet(&target, &mut stimulus).await {
            tracing::info!(
                plugin = %plugin_id,
                kind = ?stimulus.kind,
                "a plugin's stimulus was dropped because the person asked for quiet"
            );
            return Ok(());
        }
        let cancel = CancellationToken::new();
        if self
            .inner
            .plugins
            .run_on_stimulus(&mut stimulus, &cancel)
            .await
            == OnStimulusOutcome::Drop
        {
            tracing::info!(
                plugin = %plugin_id,
                kind = ?stimulus.kind,
                "a hook dropped the stimulus a plugin raised"
            );
            return Ok(());
        }
        // The erasure slot is held while the stimulus is handed over, so nothing
        // lands in a conversation that is being erased or deleted. A plugin that
        // raises one from a hook such an erasure is running would wait for a loop
        // that erasure has paused, so it is refused instead: failing at once
        // beats timing out into a partial erase.
        let _guard = self.inner.accepting.try_lock().map_err(|_| {
            KernelError::unavailable(
                "cannot emit a stimulus while conversation data is being erased",
            )
        })?;
        self.deliver_stimulus(&target, &stimulus).await
    }

    /// Which single companion takes one stimulus a plugin raised: the one it
    /// named, or — when it named none — the one the person is with, or else the
    /// first companion that has a loop.
    fn stimulus_target(&self, stimulus: &Stimulus) -> KernelResult<CompanionId> {
        let known = self.companions();
        if let Some(target) = &stimulus.target_companion_id {
            if !known.contains(target) {
                return Err(KernelError::not_found(format!("companion {target}")));
            }
            return Ok(target.clone());
        }
        let present = self.inner.with_state(|state| {
            known
                .iter()
                .find(|companion_id| {
                    state
                        .residency_of(companion_id)
                        .and_then(|residency| residency.presence_client_id.as_ref())
                        .is_some()
                })
                .cloned()
        });
        present.or_else(|| known.first().cloned()).ok_or_else(|| {
            KernelError::not_present("no companion has a loop, so nothing can take the stimulus")
        })
    }

    /// Hands one stimulus to one companion's loop: queued into its inbox when it
    /// may wait, or offered to the running turn when it must not.
    async fn deliver_stimulus(
        &self,
        companion_id: &CompanionId,
        stimulus: &Stimulus,
    ) -> KernelResult<()> {
        if stimulus.urgency == Urgency::Queue {
            self.enqueue_stimulus(companion_id, stimulus).await?;
            self.send_order(companion_id, Order::Inbox);
            return Ok(());
        }
        let client_id = self
            .inner
            .with_state(|state| {
                state
                    .residency_of(companion_id)
                    .and_then(|residency| residency.presence_client_id.clone())
            })
            .unwrap_or_else(|| ClientId::from(HOST_CLIENT));
        let plan = StimulusRecord {
            client_id: &client_id,
            stimulus,
            said: None,
        }
        .plan(companion_id.clone());
        let (accepted, answer) = oneshot::channel();
        if self.send_order(
            companion_id,
            Order::Stimulus {
                plan,
                urgency: stimulus.urgency,
                accepted,
            },
        ) {
            answer.await.ok();
        }
        Ok(())
    }

    /// Writes one queued stimulus into the inbox its loop reads, before the
    /// loop is nudged, and keeps the blobs it names alive while it waits.
    ///
    /// A stimulus that names an expiry keeps it as the row's own deadline, so a
    /// queued one that waited past it is dropped instead of answered late.
    async fn enqueue_stimulus(
        &self,
        companion_id: &CompanionId,
        stimulus: &Stimulus,
    ) -> KernelResult<()> {
        let payload = serde_json::to_string(stimulus)
            .map_err(|error| KernelError::internal(error.to_string()))?;
        self.inner
            .store
            .enqueue_inbox_item(
                &NewInboxItem {
                    id: format!("{}:{companion_id}", stimulus.id),
                    companion_id: companion_id.clone(),
                    kind: "stimulus".to_owned(),
                    payload_json: payload,
                    ttl_at: stimulus.expires_at.clone(),
                },
                &now_iso8601(),
            )
            .await?;
        refresh_blobs(&self.inner, companion_id).await;
        Ok(())
    }

    /// Writes what the person said into the timeline of everyone present, and
    /// tells every connection about it.
    async fn save_user_words(
        &self,
        client_id: &ClientId,
        stimulus: &Stimulus,
        targets: &[CompanionId],
    ) -> KernelResult<StoredMessage> {
        let message = NewMessage {
            id: MessageId::new_uuid(),
            speaker_kind: SpeakerKind::User,
            companion_id: None,
            speaker_name: prompt::USER_NAME.to_owned(),
            turn_id: None,
            origin_utterance_id: Some(UtteranceId::from(stimulus.id.clone())),
            origin_client_id: Some(client_id.clone()),
            input: message_input(stimulus),
            text: stimulus.text.clone().unwrap_or_default(),
            attachments_json: serde_json::to_string(&stimulus.attachments)
                .unwrap_or_else(|_| "[]".to_owned()),
            interrupted: false,
            internal_tool_json: None,
            created_at: now_iso8601(),
        };
        let witnesses = self.witnesses(client_id, targets);
        let saved = self
            .inner
            .store
            .append_message(&message, &witnesses)
            .await?;
        self.inner.with_state(|state| state.message_saved(&saved));
        Ok(saved)
    }

    /// Stops one turn. A turn that is no longer running cannot be named here, so
    /// a later turn is never stopped by an old id.
    pub async fn stop_turn(&self, turn_id: &TurnId) -> KernelResult<()> {
        let companion_id = self
            .inner
            .with_state(|state| {
                state
                    .active_turns()
                    .into_iter()
                    .find(|turn| &turn.turn_id == turn_id)
                    .map(|turn| turn.companion_id)
            })
            .ok_or_else(|| KernelError::not_found(format!("turn {turn_id}")))?;
        if self.send_order(
            &companion_id,
            Order::Stop(StopTarget::Turn(turn_id.clone())),
        ) {
            Ok(())
        } else {
            Err(KernelError::not_found(format!("turn {turn_id}")))
        }
    }

    /// Stops the turns one utterance started.
    pub async fn stop_utterance(&self, utterance_id: &UtteranceId) -> KernelResult<()> {
        if !self.inner.store.has_user_utterance(utterance_id).await? {
            return Err(KernelError::not_found(format!("utterance {utterance_id}")));
        }
        for companion_id in self.companions() {
            self.send_order(
                &companion_id,
                Order::Stop(StopTarget::Utterance(utterance_id.clone())),
            );
        }
        Ok(())
    }

    /// One page of a companion's timeline, or of the person's whole log.
    pub async fn list_history(
        &self,
        companion_id: Option<&CompanionId>,
        before_seq: Option<i64>,
        limit: u32,
    ) -> KernelResult<HistoryPage> {
        Ok(self
            .inner
            .store
            .list_history(companion_id, before_seq, None, limit)
            .await?)
    }

    /// Erases conversation data everywhere, keeping settings and usage.
    pub async fn erase_history(&self, companion_id: Option<&CompanionId>) -> KernelResult<()> {
        // One erasure at a time, so two of them never pause loops in opposite
        // orders and wait on each other.
        let accepting = self.inner.accepting.lock().await;
        let paused = self.pause_loops(companion_id).await;
        let report = self.erase_rows(companion_id).await;
        resume_loops(paused);
        drop(accepting);
        let report = report?;
        if report.is_empty() {
            return Ok(());
        }
        Err(KernelError::partial_erase(format!(
            "the history is gone, but {}",
            report.summary()
        )))
    }

    /// Erases the rows, the plugins' own files and tells the plugins, answering
    /// what could not be finished.
    async fn erase_rows(&self, companion_id: Option<&CompanionId>) -> KernelResult<EraseReport> {
        // A compaction already running must not write back the history that is
        // about to go.
        self.inner.bump_erase_generation();
        self.inner
            .store
            .erase_conversation_history(companion_id)
            .await?;
        match companion_id {
            Some(companion_id) => refresh_blobs(&self.inner, companion_id).await,
            None => {
                for companion_id in self.companions() {
                    refresh_blobs(&self.inner, &companion_id).await;
                }
            }
        }
        // What each plugin had been handed of this history is gone with it, and
        // so is the prefix it built from it.
        self.inner.plugins.forget_cursors(companion_id, None).await;
        self.inner.plugins.forget_companion_prefixes(companion_id);
        let plugins = self
            .inner
            .plugins
            .run_on_history_erased(
                &ene_plugin_abi::hooks::OnHistoryErasedInput {
                    scope: ene_plugin_abi::hooks::EraseScope::Conversation,
                    companion_id: companion_id.cloned(),
                },
                &CancellationToken::new(),
            )
            .await;
        // A whole-history erase forgets the plugins' own files too. A single
        // companion's erase leaves them: they carry no companion column, so
        // removing them would erase the other companions' data as well.
        let files = if companion_id.is_none() {
            self.erase_plugin_conversation_files()
        } else {
            Vec::new()
        };
        self.inner
            .with_state(|state| state.history_erased(companion_id));
        Ok(EraseReport { plugins, files })
    }

    /// Removes the conversation-derived files of every plugin that keeps any,
    /// leaving each plugin's `settings/` where the person's own edits live
    /// ([plugins](docs/design/plugins.md) 4).
    ///
    /// The plugins are the ones the host knows, whether or not the person left
    /// them on: a plugin that is off this run still kept files last run, and an
    /// erase it cannot be asked about must still reach them.
    fn erase_plugin_conversation_files(&self) -> Vec<String> {
        let mut failures = Vec::new();
        for plugin_id in self.inner.plugins.conversation_data_stores() {
            let Some(directory) = self.inner.store.plugin_data_dir(&plugin_id) else {
                continue;
            };
            failures.extend(erase_conversation_files(&plugin_id, &directory));
        }
        for failure in &failures {
            tracing::warn!(
                failure,
                "a plugin's conversation file could not be erased, so the erase is partial"
            );
        }
        failures
    }

    /// Stops the loops an erasure concerns, and answers the senders that let
    /// them go again.
    async fn pause_loops(&self, companion_id: Option<&CompanionId>) -> Vec<oneshot::Sender<()>> {
        let paused = match companion_id {
            Some(companion_id) => vec![companion_id.clone()],
            None => self.companions(),
        };
        let mut stopped = Vec::new();
        let mut resume = Vec::new();
        for companion_id in paused {
            let (stop_tx, stop_rx) = oneshot::channel();
            let (resume_tx, resume_rx) = oneshot::channel();
            if self.send_order(
                &companion_id,
                Order::Pause {
                    stopped: stop_tx,
                    resume: resume_rx,
                },
            ) {
                stopped.push(stop_rx);
                resume.push(resume_tx);
            }
        }
        for stopped in stopped {
            stopped.await.ok();
        }
        resume
    }

    /// Runs the tool safety pipeline for one frozen call.
    pub async fn evaluate_before_tool(
        &self,
        call: &FrozenCall,
        approval: &ToolApprovalContext,
    ) -> KernelResult<BeforeToolDecision> {
        Ok(self
            .inner
            .plugins
            .run_before_tool(call, approval, &CancellationToken::new())
            .await)
    }

    /// Whether one answer to a confirmation may pass. A `user` confirmation
    /// needs the person's own card answer, or their own words sent after it was
    /// asked.
    pub async fn validate_user_interaction_answer(
        &self,
        request: &InteractionRequest,
        opened_at: &str,
        answer: &InteractionAnswer,
    ) -> KernelResult<()> {
        if request.answerer == Answerer::Companion {
            // The head may absorb what the conversation already authorizes.
            return Ok(());
        }
        match answer {
            InteractionAnswer::Card { choice_id } => {
                let offered = request.choices.is_empty()
                    || request.choices.iter().any(|choice| &choice.id == choice_id);
                if offered {
                    Ok(())
                } else {
                    Err(KernelError::invalid(
                        "choice_id",
                        "the confirmation does not offer that choice",
                    ))
                }
            }
            InteractionAnswer::Message { message_id } => {
                self.check_user_words(opened_at, message_id).await
            }
        }
    }

    /// Confirms the cited message is the person's own, and newer than the
    /// confirmation.
    async fn check_user_words(&self, opened_at: &str, message_id: &MessageId) -> KernelResult<()> {
        let asked = parse_instant(opened_at)?;
        let page = self
            .inner
            .store
            .list_history(None, None, None, EVIDENCE_PAGE)
            .await?;
        let evidence = page
            .messages
            .iter()
            .find(|message| &message.id == message_id)
            .ok_or_else(|| {
                KernelError::forbidden(format!(
                    "{message_id} is not in the recent history, so it cannot be the answer"
                ))
            })?;
        if evidence.speaker_kind != SpeakerKind::User {
            return Err(KernelError::forbidden(
                "only the person's own words may answer this confirmation",
            ));
        }
        let said = parse_instant(&evidence.created_at)?;
        if said <= asked {
            return Err(KernelError::forbidden(
                "that message was sent before the confirmation was asked",
            ));
        }
        Ok(())
    }

    /// Which companion answers one stimulus (Principle 5 pre-routing).
    ///
    /// When multiple companions share a presence and no target is named, at
    /// most ONE companion is selected — by explicit name/id mention on
    /// `user.text`, or round-robin otherwise — while `witnesses()` still
    /// records the message in every co-present companion's timeline.
    async fn targets(
        &self,
        client_id: &ClientId,
        stimulus: &Stimulus,
    ) -> KernelResult<Vec<CompanionId>> {
        let present = self
            .inner
            .with_state(|state| state.companions_on(client_id));
        let Some(target) = &stimulus.target_companion_id else {
            if present.is_empty() {
                return Err(KernelError::not_present(format!(
                    "no companion is on {client_id}"
                )));
            }
            if present.len() == 1 {
                return Ok(present);
            }
            if stimulus.kind == StimulusKind::UserText
                && let Some(text) = stimulus.text.as_deref()
                && let Some(mentioned) = self.find_mentioned_companion(&present, text).await
            {
                return Ok(vec![mentioned]);
            }
            let chosen = self
                .inner
                .with_state(|state| state.pick_round_robin(client_id, &present))
                .ok_or_else(|| {
                    KernelError::not_present(format!("no companion is on {client_id}"))
                })?;
            return Ok(vec![chosen]);
        };
        // The caller refuses a companion that does not exist.
        let known = self.inner.loops.lock().contains_key(target);
        if known && stimulus.kind != StimulusKind::NodeEvent && !present.contains(target) {
            return Err(KernelError::not_present(format!(
                "{target} is not on {client_id}"
            )));
        }
        Ok(vec![target.clone()])
    }

    /// Returns the single companion whose name or id is explicitly mentioned
    /// in `text`, or `None` when zero or multiple match.
    async fn find_mentioned_companion(
        &self,
        present: &[CompanionId],
        text: &str,
    ) -> Option<CompanionId> {
        let companions = self.inner.store.list_companions().await.ok()?;
        let lower = text.to_lowercase();
        let mut matched = Vec::new();
        for id in present {
            let name = companions
                .iter()
                .find(|c| &c.id == id)
                .map(|c| c.profile.name.to_lowercase());
            let hit = lower.contains(&id.as_str().to_lowercase())
                || name.is_some_and(|n| !n.is_empty() && lower.contains(&n));
            if hit {
                matched.push(id.clone());
            }
        }
        if matched.len() == 1 {
            matched.into_iter().next()
        } else {
            None
        }
    }

    fn witnesses(&self, client_id: &ClientId, targets: &[CompanionId]) -> Vec<CompanionId> {
        let mut witnesses = self
            .inner
            .with_state(|state| state.companions_on(client_id));
        for target in targets {
            if !witnesses.contains(target) {
                witnesses.push(target.clone());
            }
        }
        witnesses
    }
}

/// What one stimulus asks for: a gesture with no words, or an ordinary turn.
///
/// Only what something other than the person raises may be shown that way: the
/// person's own words are never answered with a gesture alone, whatever a hook
/// puts in the stimulus.
pub(crate) fn gesture_only(stimulus: &Stimulus) -> bool {
    stimulus.kind != StimulusKind::UserText
        && stimulus
            .metadata
            .get(GESTURE_ONLY)
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

/// Whether one stimulus says it is a proactive one, whose news may be kept for
/// a later turn instead of waking the companion now.
fn is_proactive(stimulus: &Stimulus) -> bool {
    stimulus
        .metadata
        .get(PROACTIVE)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// What one accepted stimulus is made of, so one plan per answering companion
/// can be fixed from it.
struct StimulusRecord<'a> {
    client_id: &'a ClientId,
    stimulus: &'a Stimulus,
    said: Option<Arc<StoredMessage>>,
}

impl StimulusRecord<'_> {
    fn plan(&self, companion_id: CompanionId) -> TurnPlan {
        TurnPlan {
            companion_id,
            client_id: self.client_id.clone(),
            utterance_id: UtteranceId::from(self.stimulus.id.clone()),
            said: self.said.clone(),
            text: stimulus_text(self.stimulus, None),
            blob_ids: self.stimulus.blob_ids.clone(),
            local_only: self.stimulus.local_only,
            gesture_only: gesture_only(self.stimulus),
            cause_kind: stimulus_kind_name(self.stimulus.kind).to_owned(),
            cause_label: stimulus_label(self.stimulus),
            notes: Vec::new(),
            redelivery: false,
        }
    }
}

/// What one stimulus says, with the files it came with. Anything but the
/// person's words is marked as news, with how long ago it arrived when `ago`
/// is given.
pub(crate) fn stimulus_text(stimulus: &Stimulus, ago: Option<i64>) -> String {
    let mut text = stimulus.text.clone().unwrap_or_default();
    for file in &stimulus.attachments {
        text.push_str(&attachment_text(file));
    }
    match (stimulus.kind, ago) {
        (StimulusKind::UserText, _) => text,
        (kind, Some(minutes)) => format!(
            "（{kind:?} の知らせ。ユーザーの発言ではありません・{minutes}分前）\n{text}\n\n"
        ),
        (kind, None) => format!("（{kind:?} の知らせ。ユーザーの発言ではありません）\n{text}"),
    }
}

/// One file as the model reads it, whether it came with a stimulus or with a
/// message the prompt projects.
pub(crate) fn attachment_text(file: &Attachment) -> String {
    format!("\n\n（添付ファイル: {}）\n{}", file.name, file.content)
}

/// Lets the loops go again after an erasure.
fn resume_loops(paused: Vec<oneshot::Sender<()>>) {
    for resume in paused {
        resume.send(()).ok();
    }
}

/// What one erasure could not finish: the plugins that never confirmed, and the
/// files that could not be removed.
#[derive(Debug, Default)]
struct EraseReport {
    plugins: Vec<PluginId>,
    files: Vec<String>,
}

impl EraseReport {
    /// Whether everything the erasure promised is done.
    fn is_empty(&self) -> bool {
        self.plugins.is_empty() && self.files.is_empty()
    }

    /// One sentence naming what is left, for the person or the log.
    fn summary(&self) -> String {
        let mut left = Vec::new();
        if !self.plugins.is_empty() {
            left.push(format!(
                "these plugins did not confirm: {}",
                plugin_list(&self.plugins)
            ));
        }
        if !self.files.is_empty() {
            left.push(format!(
                "these files could not be removed: {}",
                self.files.join(", ")
            ));
        }
        left.join("; ")
    }
}

/// Removes every child of one plugin's own folder except `settings/`, and
/// answers what could not be removed.
///
/// A folder that does not exist holds nothing conversation-derived, and a child
/// that cannot be deleted does not stop the rest: what is left is reported as a
/// partial erase instead of a complete one.
///
/// The person's `settings/` folder is recognised whatever its case, because a
/// file system that is not case-sensitive wrote it back as it felt; the report
/// names the plugin and the kind of failure, never the host's own paths, so a
/// client is told what was left without being told where this machine keeps it.
fn erase_conversation_files(plugin_id: &PluginId, directory: &Path) -> Vec<String> {
    let mut failures = Vec::new();
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return failures,
        Err(error) => {
            tracing::warn!(
                plugin = %plugin_id,
                path = %directory.display(),
                %error,
                "a plugin's data folder could not be read, so its conversation files stay"
            );
            failures.push(format!("{plugin_id}: {}", error.kind()));
            return failures;
        }
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(SETTINGS_DIR))
        {
            continue;
        }
        let path = entry.path();
        let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let removed = if is_directory {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(error) = removed {
            tracing::warn!(
                plugin = %plugin_id,
                path = %path.display(),
                %error,
                "a plugin's conversation file could not be erased"
            );
            failures.push(format!("{plugin_id}: {}", error.kind()));
        }
    }
    failures
}

/// Recomputes the blobs kept alive for one companion from what is stored: the
/// images its turns since the summary replay, and the ones the stimuli in its
/// inbox still carry. After an erasure that is nothing.
///
/// An error keeps the previous set: a store that cannot be read must never cost
/// the person an image they already sent.
pub(crate) async fn refresh_blobs(inner: &Arc<KernelInner>, companion_id: &CompanionId) {
    let Some(blobs) = inner.blobs.as_ref() else {
        return;
    };
    let _keeping = inner.keeping.lock().await;
    let kept = match blobs_to_keep(inner, companion_id).await {
        Ok(kept) => kept,
        Err(error) => {
            tracing::warn!(%error, companion = %companion_id, "the blobs to keep were not recomputed");
            return;
        }
    };
    if let Err(error) = blobs.keep_for(companion_id, kept).await {
        tracing::warn!(%error, companion = %companion_id, "the blobs to keep were not updated");
    }
}

/// Every blob one companion's stored dialogue still names.
async fn blobs_to_keep(
    inner: &Arc<KernelInner>,
    companion_id: &CompanionId,
) -> KernelResult<BTreeSet<BlobId>> {
    let covered = inner
        .store
        .get_summary(companion_id)
        .await?
        .map(|summary| summary.up_to_message_seq);
    let turns = inner
        .store
        .list_turns_with_steps(companion_id, covered)
        .await?;
    let mut kept = BTreeSet::new();
    // A failed turn is never replayed, so it keeps nothing.
    for (_, steps) in turns.iter().filter(|(turn, _)| turn.state != "failed") {
        for step in steps {
            keep_step_references(&step.parts_json, &mut kept);
        }
    }
    for row in inner.store.list_inbox(companion_id).await? {
        // A row that cannot be read is dropped by the loop, so it keeps nothing.
        if let Ok(stimulus) = serde_json::from_str::<Stimulus>(&row.payload_json) {
            kept.extend(stimulus.blob_ids);
        }
    }
    Ok(kept)
}

/// Adds the blobs one recorded step's message names.
fn keep_step_references(parts_json: &str, kept: &mut BTreeSet<BlobId>) {
    let Ok(Message::User { content }) = serde_json::from_str::<Message>(parts_json) else {
        return;
    };
    kept.extend(content.iter().filter_map(blob_reference_id));
}

/// How the person's words arrived, when the stimulus declares it.
fn message_input(stimulus: &Stimulus) -> Option<String> {
    stimulus
        .metadata
        .get("input")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The small heading a turn is shown under, when its cause carries one.
pub(crate) fn stimulus_label(stimulus: &Stimulus) -> Option<String> {
    stimulus
        .metadata
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The stored name of one stimulus kind, as the turn record keeps it.
pub(crate) fn stimulus_kind_name(kind: StimulusKind) -> &'static str {
    match kind {
        StimulusKind::UserText => "user.text",
        StimulusKind::PresenceTouch => "presence.touch",
        StimulusKind::PresenceObservation => "presence.observation",
        StimulusKind::PresenceReturned => "presence.returned",
        StimulusKind::NodeEvent => "node.event",
        StimulusKind::TimeIdle => "time.idle",
        StimulusKind::ScheduleDue => "schedule.due",
        StimulusKind::WorkFinished => "work.finished",
        StimulusKind::WorkProgress => "work.progress",
        StimulusKind::WorkAsked => "work.asked",
        StimulusKind::InteractionOpened => "interaction.opened",
        StimulusKind::CompanionRelay => "companion.relay",
        StimulusKind::PluginEvent => "plugin.event",
    }
}

pub(crate) fn stimulus_kind_from_name(name: &str) -> Option<StimulusKind> {
    match name {
        "user.text" => Some(StimulusKind::UserText),
        "presence.touch" => Some(StimulusKind::PresenceTouch),
        "presence.observation" => Some(StimulusKind::PresenceObservation),
        "presence.returned" => Some(StimulusKind::PresenceReturned),
        "node.event" => Some(StimulusKind::NodeEvent),
        "time.idle" => Some(StimulusKind::TimeIdle),
        "schedule.due" => Some(StimulusKind::ScheduleDue),
        "work.finished" => Some(StimulusKind::WorkFinished),
        "work.progress" => Some(StimulusKind::WorkProgress),
        "work.asked" => Some(StimulusKind::WorkAsked),
        "interaction.opened" => Some(StimulusKind::InteractionOpened),
        "companion.relay" => Some(StimulusKind::CompanionRelay),
        "plugin.event" => Some(StimulusKind::PluginEvent),
        _ => None,
    }
}

fn plugin_list(plugins: &[PluginId]) -> String {
    plugins
        .iter()
        .map(PluginId::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// One stored message as a `before_tool` hook reads the recent conversation.
fn conversation_turn(message: StoredMessage) -> ConversationTurn {
    ConversationTurn {
        speaker_kind: message.speaker_kind,
        speaker_name: message.speaker_name,
        text: message.text,
    }
}

fn parse_instant(text: &str) -> KernelResult<jiff::Timestamp> {
    text.parse()
        .map_err(|_| KernelError::invalid("opened_at", format!("{text} is not an ISO instant")))
}

/// Builds one plugin's callback surface without knowing which plugin it is.
struct KernelEnvironment {
    store: CoreStore,
    router: Arc<ModelRouter>,
    blobs: Option<Arc<dyn BlobReader>>,
    stimuli: StimulusHandle,
    erasures: EraseGeneration,
}

impl HostContextFactory for KernelEnvironment {
    fn context_for(&self, plugin_id: &PluginId) -> Arc<dyn HostContext> {
        Arc::new(KernelHostContext::new(
            self.store.clone(),
            self.router.clone(),
            self.blobs.clone(),
            plugin_id.clone(),
            self.stimuli.clone(),
            self.erasures.clone(),
        ))
    }
}
