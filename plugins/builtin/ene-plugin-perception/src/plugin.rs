//! The plugin itself: `PerceptionPlugin`, the factory that starts one
//! `PerceptionSession` per set of settings, the [`HostPlugin`] and [`Extension`]
//! implementations, the descriptor the host registers, and the one screening
//! path every stimulus walks.

use std::sync::Arc;

use ene_domain::id::{CompanionId, PluginId};
use ene_domain::safety::{Stimulus, StimulusKind, StimulusPatch};
use ene_domain::types::{LocalizedText, Modality};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor};
use ene_plugin_abi::hooks::{OnCompanionDeletedInput, OnStimulusInput, OnStimulusOutput};
use ene_plugin_abi::host::{Extension, HostContext, HostPlugin, RpcError, SessionExports};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use parking_lot::Mutex;
use serde_json::{Map, Value};

use crate::config::{Config, Settings, finish, settings_fields};
use crate::pipeline::budget;
use crate::pipeline::mask::Mask;
use crate::pipeline::throttle::{Budgets, is_quiet_hour, text_hash};
use crate::pipeline::triage::{self, Verdict};

/// The plugin id this crate declares.
const PLUGIN_ID: &str = "ene.perception";

/// The kinds the `on_stimulus` hook subscribes to: the person's own words and
/// touch, read only to set the unanswered streak back, then the screened ones.
const KINDS: [StimulusKind; 5] = [
    StimulusKind::UserText,
    StimulusKind::PresenceTouch,
    StimulusKind::PresenceObservation,
    StimulusKind::NodeEvent,
    StimulusKind::TimeIdle,
];

/// The built-in perception plugin: privacy masking, frequency control and
/// lightweight triage for proactive stimuli.
///
/// The factory holds only the clock, so a test holds the watch at one instant
/// and moves it on; everything else lives in the session it starts.
pub struct PerceptionPlugin {
    /// The clock the frequency rules read.
    clock: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl Default for PerceptionPlugin {
    fn default() -> Self {
        Self {
            clock: Arc::new(Timestamp::now),
        }
    }
}

impl std::fmt::Debug for PerceptionPlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PerceptionPlugin")
    }
}

impl PerceptionPlugin {
    /// A plugin with the default settings and the real clock.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same plugin reading `clock` instead of the system time, so a test can
    /// hold the watch at one instant and move it on.
    pub fn with_clock(clock: impl Fn() -> Timestamp + Send + Sync + 'static) -> Self {
        Self {
            clock: Arc::new(clock),
        }
    }

    /// Starts one session directly, the same way [`HostPlugin::start`] does, so
    /// a test drives the session itself instead of the wire.
    pub async fn start_session(
        &self,
        host: HostContext,
        settings: Map<String, Value>,
    ) -> PerceptionSession {
        PerceptionSession::start(host, settings, Arc::clone(&self.clock)).await
    }
}

impl HostPlugin for PerceptionPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn start(
        &self,
        context: HostContext,
        settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        let clock = Arc::clone(&self.clock);
        async move {
            let session = PerceptionSession::start(context, settings, clock).await;
            Ok(SessionExports::new().extension(Arc::new(session)))
        }
    }
}

/// One started session: the host surface it reaches, the settings and mask it
/// was started with, the frequency budgets it loaded, and the clock it reads.
pub struct PerceptionSession {
    host: HostContext,
    config: Config,
    budgets: Mutex<Budgets>,
    clock: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl PerceptionSession {
    /// Starts a session: decodes the settings, compiles the mask they name and
    /// loads the budgets an earlier run saved.
    async fn start(
        host: HostContext,
        settings: Map<String, Value>,
        clock: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    ) -> Self {
        let settings = Settings::decode(&settings);
        let mask = Mask::new(&settings.masked_patterns, &settings.blocked_apps);
        let budgets = Budgets::restored(budget::load_all(&host).await);
        Self {
            host,
            config: Config { settings, mask },
            budgets: Mutex::new(budgets),
            clock,
        }
    }

    fn now(&self) -> Timestamp {
        (self.clock)()
    }

    /// The host's IANA timezone, falling back to UTC when it is unknown.
    async fn host_timezone(&self) -> TimeZone {
        let name = self
            .host
            .host_timezone()
            .await
            .unwrap_or_else(|_| "UTC".to_owned());
        match TimeZone::get(&name) {
            Ok(zone) => zone,
            Err(error) => {
                tracing::warn!(%error, %name, "unknown host timezone; reading quiet hours in UTC");
                TimeZone::UTC
            }
        }
    }

    /// Screens one stimulus, in the one order that keeps a dropped stimulus from
    /// costing the companion anything.
    async fn screen(&self, stimulus: &Stimulus) -> OnStimulusOutput {
        let kind = stimulus.kind;
        let companion = stimulus.target_companion_id.as_ref();
        match kind {
            StimulusKind::UserText | StimulusKind::PresenceTouch => {
                let changed = self.budgets.lock().reset_unanswered(companion);
                for key in changed {
                    self.persist(key.as_ref()).await;
                }
                return OnStimulusOutput::Continue;
            }
            _ if !KINDS.contains(&kind) => return OnStimulusOutput::Continue,
            _ => {}
        }
        let config = &self.config;
        let original = stimulus.text.as_deref().unwrap_or_default();
        let app = stimulus.metadata.get("app").and_then(Value::as_str);
        if config.mask.is_blocked(app, original) {
            return OnStimulusOutput::Drop;
        }
        let mut patch = StimulusPatch::default();
        if let Some(masked) = config.mask.mask_text(original) {
            patch.text = Some(masked);
        }
        let text = patch.text.as_deref().unwrap_or(original);
        // A tier of `off` asks for no proactive stimulus at all, whatever
        // interval or cap a setting names.
        let Some(limits) = config.settings.limits(companion) else {
            return OnStimulusOutput::Drop;
        };
        let now = self.now();
        let zoned = now.to_zoned_datetime(self.host_timezone().await);
        let date = zoned.date().to_string();
        let quiet = is_quiet_hour(zoned.hour(), limits.quiet_start, limits.quiet_end);
        // `time.idle` only ever asks for speech, which a quiet hour silences.
        if quiet && kind == StimulusKind::TimeIdle {
            return OnStimulusOutput::Drop;
        }
        // The budget is only read here: nothing spends it before the stimulus is
        // certain to reach the head, so noise costs the companion nothing.
        if !self.budgets.lock().due(&limits, companion, &date, &now) {
            return OnStimulusOutput::Drop;
        }
        let mut summary = None;
        // Only an observation or a node event is triaged, and an identical repeat
        // of the text this companion last sent is dropped before any model call.
        if kind != StimulusKind::TimeIdle && config.settings.triage_enabled != Some(false) {
            if self.budgets.lock().repeat(companion, text_hash(text), &now) {
                return OnStimulusOutput::Drop;
            }
            match triage::ask(&self.host, stimulus, text).await {
                Verdict::Drop => return OnStimulusOutput::Drop,
                Verdict::Summarize(gist) => summary = Some(gist),
                Verdict::Pass => {}
            }
        }
        if stimulus.local_only {
            // Fail closed: only a summary a triage actually answered may carry a
            // local-only stimulus, never its raw screen or its images.
            if summary.is_none() {
                return OnStimulusOutput::Drop;
            }
            patch.drop_blobs = true;
        }
        if let Some(summary) = summary {
            patch.text = Some(summary);
        }
        if quiet {
            patch
                .metadata
                .insert("gesture_only".to_owned(), Value::Bool(true));
        }
        // The spend is the last word: a stimulus a concurrent one overtook costs
        // the companion nothing.
        if !self.budgets.lock().spend(&limits, companion, &date, &now) {
            return OnStimulusOutput::Drop;
        }
        self.persist(companion).await;
        finish(patch)
    }

    /// Saves one companion's budget. A store that cannot answer is logged and
    /// swallowed: it must never block or fail the hook.
    async fn persist(&self, companion: Option<&CompanionId>) {
        let record = self.budgets.lock().record(companion).cloned();
        let Some(record) = record else {
            return;
        };
        if let Err(error) = budget::save(&self.host, companion, &record).await {
            tracing::warn!(%error, "ene.perception could not save a pass budget");
        }
    }
}

impl std::fmt::Debug for PerceptionSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PerceptionSession")
    }
}

impl Extension for PerceptionSession {
    async fn on_stimulus(&self, input: OnStimulusInput) -> Result<OnStimulusOutput, RpcError> {
        Ok(self.screen(&input.stimulus).await)
    }

    async fn on_companion_deleted(&self, input: OnCompanionDeletedInput) -> Result<(), RpcError> {
        let companion = input.companion_id;
        self.budgets.lock().forget(&companion);
        if let Err(error) = budget::delete(&self.host, &companion).await {
            tracing::warn!(%error, "ene.perception could not delete a saved budget");
        }
        Ok(())
    }
}

/// The single declaration the host registers at startup.
fn descriptor() -> PluginDescriptor {
    let mut descriptor = PluginDescriptor::new(
        PluginId::from(PLUGIN_ID),
        LocalizedText::ja_en("見守り・イベント選別", "Perception"),
        env!("CARGO_PKG_VERSION"),
        LocalizedText::ja_en(
            "能動的な刺激へのプライバシーマスク・頻度制御・軽量トリアージ",
            "Privacy masking, frequency caps and lightweight triage for proactive stimuli",
        ),
    );
    descriptor.stores_conversation_data = false;
    descriptor.stimulus_sources = false;
    descriptor.model_slots = vec![ModelSlotDecl {
        id: triage::SLOT.to_owned(),
        modality: Modality::Language,
        fallback: Some("decision".to_owned()),
        companion_overridable: false,
    }];
    descriptor.hooks = vec![
        HookSubscription::advisory(HookEvent::OnStimulus, 10_000).with_kinds(KINDS.to_vec()),
        HookSubscription::advisory(HookEvent::OnCompanionDeleted, 10_000),
    ];
    descriptor.settings = settings_fields();
    descriptor
}
