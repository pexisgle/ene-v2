#![forbid(unsafe_code)]

//! The built-in perception Host plugin (`ene.perception`): advisory watch and
//! event triage for proactive stimuli.
//!
//! One `on_stimulus` hook covers screen observations (`presence.observation`),
//! node events (`node.event`) and time passage (`time.idle`). For each stimulus
//! it applies, in order:
//!
//! 1. [`mask`]: blocked-app drops and privacy redaction of secrets,
//! 2. [`throttle`]: dedup, frequency caps and IANA-timezone quiet hours, each
//!    companion on its own interval and daily budget,
//! 3. [`triage`]: a bounded, advisory Decision Model call on the
//!    `attention.triage` slot, which never blocks the watch when the model is
//!    unassigned, busy or slow, and never sends a `local_only` observation to
//!    a cloud model.
//!
//! A `local_only` observation fails closed: only the text-only summary of a
//! triage that actually answered may reach the head, so an observation whose
//! triage was turned off, dropped, timed out or answered nothing is dropped
//! rather than passing its raw screen and blobs on.
//!
//! The hook is `critical: false`: it may drop or annotate proactive stimuli,
//! but a failure inside it must never take the companion's attention layer
//! down. The plugin stores no conversation data.

mod mask;
mod throttle;
mod triage;

use std::collections::BTreeMap;
use std::sync::Arc;

use ene_domain::id::PluginId;
use ene_domain::safety::{Stimulus, StimulusKind, StimulusPatch};
use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use ene_domain::types::{LocalizedText, Modality, Urgency};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor};
use ene_plugin_abi::hooks::{OnStimulusInput, OnStimulusOutput};
use ene_plugin_abi::host::{BoxFuture, Extension, HostContext, HostPlugin};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use parking_lot::{Mutex, RwLock};
use serde_json::{Map, Value};

pub use mask::PrivacyMask;
pub use throttle::{
    Frequency, ThrottleConfig, ThrottleDecision, ThrottleState, ThrottleSubject, evaluate,
    is_quiet_hour, local_hour_and_date,
};
pub use triage::{DEFAULT_TIMEOUT, TRIAGE_SLOT, TriageOutcome, run_triage};

/// The plugin id this crate declares.
pub const PLUGIN_ID: &str = "ene.perception";

/// The clock the throttle reads, injectable so tests stay deterministic.
type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// The host callback surface, handed over at `initialize`.
#[derive(Default)]
struct ContextSlot(RwLock<Option<Arc<dyn HostContext>>>);

impl std::fmt::Debug for ContextSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContextSlot")
            .field("initialized", &self.0.read().is_some())
            .finish()
    }
}

/// The clock override, `None` while the plugin reads the real clock.
#[derive(Default)]
struct ClockSlot(RwLock<Option<Clock>>);

impl std::fmt::Debug for ClockSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClockSlot")
            .field("overridden", &self.0.read().is_some())
            .finish()
    }
}

/// The resolved settings the pipeline reads for every stimulus.
#[derive(Clone, Debug)]
struct PerceptionConfig {
    throttle: ThrottleConfig,
    triage_enabled: bool,
    mask: PrivacyMask,
}

impl Default for PerceptionConfig {
    fn default() -> Self {
        Self::from_settings(&Map::new())
    }
}

/// The built-in perception plugin: privacy masking, frequency control and
/// lightweight triage for proactive stimuli.
#[derive(Debug, Default)]
pub struct PerceptionPlugin {
    config: RwLock<PerceptionConfig>,
    state: Mutex<ThrottleState>,
    context: ContextSlot,
    clock: ClockSlot,
}

impl PerceptionPlugin {
    /// A plugin with the default settings and the real clock.
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the clock the throttle reads. Intended for deterministic
    /// tests; production wiring never calls this.
    pub fn set_clock(&self, clock: impl Fn() -> Timestamp + Send + Sync + 'static) {
        *self.clock.0.write() = Some(Arc::new(clock));
    }

    /// The host callback surface, once `initialize` ran.
    fn context(&self) -> Option<Arc<dyn HostContext>> {
        self.context.0.read().clone()
    }

    /// Now, from the injected clock or the real one.
    fn now(&self) -> Timestamp {
        match &*self.clock.0.read() {
            Some(clock) => clock(),
            None => Timestamp::now(),
        }
    }

    /// The host's IANA timezone, falling back to UTC when it is unknown.
    async fn host_timezone(&self) -> TimeZone {
        let name = match self.context() {
            Some(context) => context
                .host_timezone()
                .await
                .unwrap_or_else(|_| "UTC".to_owned()),
            None => "UTC".to_owned(),
        };
        match TimeZone::get(&name) {
            Ok(zone) => zone,
            Err(error) => {
                tracing::warn!(%error, %name, "unknown host timezone; reading quiet hours in UTC");
                TimeZone::UTC
            }
        }
    }

    /// The throttle verdict for one proactive stimulus.
    async fn throttle(
        &self,
        config: &PerceptionConfig,
        stimulus: &Stimulus,
        text: &str,
    ) -> ThrottleDecision {
        let timezone = self.host_timezone().await;
        let now = self.now();
        let key = dedup_key(stimulus, text);
        let mut state = self.state.lock();
        evaluate(
            &config.throttle,
            &mut state,
            &ThrottleSubject {
                companion: stimulus.target_companion_id.as_ref(),
                kind: stimulus.kind,
                dedup_key: &key,
                now: &now,
                timezone: &timezone,
            },
        )
    }

    /// The Decision Model's verdict, or `Unavailable` when triage is off, the
    /// kind is never triaged, or the host handed no context to call it with.
    async fn triage(
        &self,
        config: &PerceptionConfig,
        stimulus: &Stimulus,
        text: &str,
    ) -> TriageOutcome {
        if !config.triage_enabled || !is_triageable(stimulus.kind) {
            return TriageOutcome::Unavailable;
        }
        let Some(context) = self.context() else {
            return TriageOutcome::Unavailable;
        };
        run_triage(&context, stimulus, text, DEFAULT_TIMEOUT).await
    }

    /// Runs the whole masking -> throttle -> triage pipeline for one stimulus.
    ///
    /// A `local_only` observation fails closed: it may only travel as the
    /// text-only summary of a triage that actually answered, so a dropped
    /// summary, a disabled triage, a quiet hour or an absent model drops the
    /// stimulus instead of sending the raw screen or its blobs to the head.
    async fn evaluate_stimulus(&self, stimulus: &Stimulus) -> OnStimulusOutput {
        let config = self.config.read().clone();
        let original_text = stimulus.text.as_deref().unwrap_or("");
        let app = stimulus.metadata.get("app").and_then(Value::as_str);
        if config.mask.is_blocked_app(app, original_text) && stimulus.kind.can_drop() {
            return OnStimulusOutput::Drop;
        }
        let mut patch = StimulusPatch::default();
        if let Some(redacted) = config.mask.mask_text(original_text) {
            patch.text = Some(redacted);
        }
        let effective_text = patch.text.as_deref().unwrap_or(original_text).to_owned();
        if is_proactive(stimulus.kind) {
            match self.throttle(&config, stimulus, &effective_text).await {
                ThrottleDecision::Drop => return OnStimulusOutput::Drop,
                // Quiet hours keep the head silent, so a local-only observation
                // has nothing left to travel as and is dropped.
                ThrottleDecision::QuietHours if stimulus.local_only => {
                    tracing::debug!(
                        "ene.perception drops a local-only stimulus instead of tagging it for quiet hours"
                    );
                    return OnStimulusOutput::Drop;
                }
                ThrottleDecision::QuietHours => {
                    patch
                        .metadata
                        .insert("quiet_hours".to_owned(), Value::Bool(true));
                    patch.urgency_downgrade = Some(Urgency::Background);
                    return finish(patch);
                }
                ThrottleDecision::Allow => {}
            }
        }
        match self.triage(&config, stimulus, &effective_text).await {
            TriageOutcome::Drop => return OnStimulusOutput::Drop,
            TriageOutcome::Summarize { summary } => {
                patch.text = Some(summary);
                // A local-only observation keeps only its summary: the raw
                // screen images must not keep traveling after it.
                patch.drop_blobs = stimulus.local_only;
                return finish(patch);
            }
            TriageOutcome::Continue | TriageOutcome::Unavailable => {}
        }
        if stimulus.local_only && is_proactive(stimulus.kind) {
            tracing::debug!(
                "ene.perception drops a local-only stimulus that has no triage summary to travel as"
            );
            return OnStimulusOutput::Drop;
        }
        finish(patch)
    }
}

impl HostPlugin for PerceptionPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }

    fn initialize(
        &self,
        context: Arc<dyn HostContext>,
        settings: Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        *self.config.write() = PerceptionConfig::from_settings(&settings);
        *self.context.0.write() = Some(context);
        Box::pin(async { Ok(()) })
    }
}

impl Extension for PerceptionPlugin {
    fn on_stimulus(
        &self,
        input: OnStimulusInput,
    ) -> BoxFuture<'_, anyhow::Result<OnStimulusOutput>> {
        Box::pin(async move { Ok(self.evaluate_stimulus(&input.stimulus).await) })
    }
}

/// Whether the throttle and quiet hours apply to this kind: the droppable
/// proactive stimuli this plugin subscribes to.
fn is_proactive(kind: StimulusKind) -> bool {
    matches!(
        kind,
        StimulusKind::PresenceObservation | StimulusKind::NodeEvent | StimulusKind::TimeIdle
    )
}

/// Whether the Decision Model triage may see this kind.
fn is_triageable(kind: StimulusKind) -> bool {
    matches!(
        kind,
        StimulusKind::PresenceObservation | StimulusKind::NodeEvent
    )
}

/// The normalized `(kind, target_companion_id, text)` dedup key.
fn dedup_key(stimulus: &Stimulus, text: &str) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let companion = stimulus
        .target_companion_id
        .as_ref()
        .map_or("", ene_domain::id::CompanionId::as_str);
    format!("{:?}|{companion}|{normalized}", stimulus.kind)
}

/// `Continue` when the patch is empty, `Mutate` when it carries anything.
fn finish(patch: StimulusPatch) -> OnStimulusOutput {
    if patch == StimulusPatch::default() {
        OnStimulusOutput::Continue
    } else {
        OnStimulusOutput::Mutate { patch }
    }
}

/// The single declaration the host registers at startup.
fn descriptor() -> PluginDescriptor {
    let mut descriptor = PluginDescriptor::new(
        PluginId::from(PLUGIN_ID),
        label("Perception", "見守り・イベント選別"),
        env!("CARGO_PKG_VERSION"),
        label(
            "Privacy masking, frequency caps and lightweight triage for proactive stimuli",
            "能動的な刺激へのプライバシーマスク・頻度制御・軽量トリアージ",
        ),
    );
    descriptor.stores_conversation_data = false;
    descriptor.stimulus_sources = false;
    descriptor.model_slots = vec![ModelSlotDecl {
        id: TRIAGE_SLOT.to_owned(),
        modality: Modality::Language,
        fallback: Some("decision".to_owned()),
        companion_overridable: false,
    }];
    descriptor.hooks = vec![HookSubscription {
        event: HookEvent::OnStimulus,
        kinds: vec![
            StimulusKind::PresenceObservation,
            StimulusKind::NodeEvent,
            StimulusKind::TimeIdle,
        ],
        critical: false,
        priority: 100,
        timeout_ms: 10_000,
    }];
    descriptor.settings = settings_fields();
    descriptor
}

/// One text per locale for the settings screen.
fn label(en: &str, ja: &str) -> LocalizedText {
    LocalizedText::ByLocale(BTreeMap::from([
        ("en".to_owned(), en.to_owned()),
        ("ja".to_owned(), ja.to_owned()),
    ]))
}

/// A setting field with everything optional left at its default.
fn setting_field(key: &str, kind: SettingType, label: LocalizedText) -> SettingField {
    SettingField {
        key: key.to_owned(),
        label,
        description: None,
        kind,
        required: false,
        choices: Vec::new(),
        default_value: None,
        fields: Vec::new(),
        item_fields: Vec::new(),
    }
}

/// One allowed value of a `choice` setting.
fn choice(value: &str, en: &str, ja: &str) -> SettingChoice {
    SettingChoice {
        value: value.to_owned(),
        label: label(en, ja),
        description: None,
    }
}

/// The `frequency` choice with its four tiers.
fn frequency_field() -> SettingField {
    let mut field = setting_field(
        "frequency",
        SettingType::Choice,
        label("Proactive frequency", "自発的な声かけの頻度"),
    );
    field.choices = vec![
        choice("off", "Off", "しない"),
        choice("low", "Low (3h interval, 3/day)", "控えめ (3時間・1日3回)"),
        choice(
            "normal",
            "Normal (1h interval, 8/day)",
            "ふつう (1時間・1日8回)",
        ),
        choice(
            "high",
            "High (20m interval, 20/day)",
            "よく話す (20分・1日20回)",
        ),
    ];
    field.default_value = Some(Value::String("normal".to_owned()));
    field
}

/// A `number` setting with a default.
fn number_field(key: &str, default: u64, en: &str, ja: &str) -> SettingField {
    let mut field = setting_field(key, SettingType::Number, label(en, ja));
    field.default_value = Some(Value::from(default));
    field
}

/// A `boolean` setting with a default.
fn boolean_field(key: &str, default: bool, en: &str, ja: &str) -> SettingField {
    let mut field = setting_field(key, SettingType::Boolean, label(en, ja));
    field.default_value = Some(Value::Bool(default));
    field
}

/// A `list` setting whose rows carry one text field.
fn list_field(key: &str, item_key: &str, en: &str, ja: &str) -> SettingField {
    let mut field = setting_field(key, SettingType::List, label(en, ja));
    field.item_fields = vec![setting_field(
        item_key,
        SettingType::Text,
        label(item_key, item_key),
    )];
    field
}

/// Every setting the descriptor declares.
fn settings_fields() -> Vec<SettingField> {
    vec![
        frequency_field(),
        number_field(
            "quiet_hours_start",
            23,
            "Quiet hours start (0-23)",
            "声を出さない時間帯の開始 (0-23)",
        ),
        number_field(
            "quiet_hours_end",
            7,
            "Quiet hours end (0-23)",
            "声を出さない時間帯の終了 (0-23)",
        ),
        boolean_field(
            "triage_enabled",
            true,
            "Decision Model triage",
            "Decision Model による選別",
        ),
        number_field(
            "dedup_window_seconds",
            60,
            "Dedup window (seconds)",
            "重複除外の窓 (秒)",
        ),
        list_field(
            "masked_patterns",
            "pattern",
            "Extra masking patterns (regex)",
            "追加のマスクパターン (正規表現)",
        ),
        list_field("blocked_apps", "name", "Blocked apps", "ブロックするアプリ"),
    ]
}

impl PerceptionConfig {
    /// Resolves the saved settings, falling back to the declared defaults for
    /// anything absent or invalid (and logging the invalid ones).
    fn from_settings(settings: &Map<String, Value>) -> Self {
        let masked_patterns = list_setting(settings, "masked_patterns", "pattern");
        let blocked_apps = list_setting(settings, "blocked_apps", "name");
        Self {
            throttle: ThrottleConfig {
                frequency: frequency_setting(settings),
                quiet_hours_start: hour_setting(settings, "quiet_hours_start", 23),
                quiet_hours_end: hour_setting(settings, "quiet_hours_end", 7),
                dedup_window_seconds: seconds_setting(settings, "dedup_window_seconds", 60),
            },
            triage_enabled: bool_setting(settings, "triage_enabled", true),
            mask: PrivacyMask::new(&masked_patterns, &blocked_apps),
        }
    }
}

/// The `frequency` tier, defaulting to `normal`.
fn frequency_setting(settings: &Map<String, Value>) -> Frequency {
    match settings.get("frequency").and_then(Value::as_str) {
        None => Frequency::Normal,
        Some(word) => Frequency::parse(word).unwrap_or_else(|| {
            tracing::warn!(%word, "unknown frequency setting; using `normal`");
            Frequency::Normal
        }),
    }
}

/// An hour setting clamped to 0..=23, defaulting when absent or out of range.
fn hour_setting(settings: &Map<String, Value>, key: &str, default: u8) -> u8 {
    let Some(value) = settings.get(key).and_then(Value::as_u64) else {
        return default;
    };
    match u8::try_from(value) {
        Ok(hour) if hour <= 23 => hour,
        _ => {
            tracing::warn!(%key, %value, "quiet hour outside 0..=23; using the default");
            default
        }
    }
}

/// A seconds setting, defaulting when absent.
fn seconds_setting(settings: &Map<String, Value>, key: &str, default: u64) -> u64 {
    settings.get(key).and_then(Value::as_u64).unwrap_or(default)
}

/// A boolean setting, defaulting when absent.
fn bool_setting(settings: &Map<String, Value>, key: &str, default: bool) -> bool {
    settings
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

/// The string values of one `list` setting's item field.
fn list_setting(settings: &Map<String, Value>, key: &str, item_key: &str) -> Vec<String> {
    let Some(rows) = settings.get(key).and_then(Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| row.get(item_key))
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}
