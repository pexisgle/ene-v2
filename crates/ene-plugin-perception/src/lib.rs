#![forbid(unsafe_code)]

//! The built-in perception Host plugin (`ene.perception`): advisory watch and
//! event triage for proactive stimuli.
//!
//! One `on_stimulus` hook covers screen observations (`presence.observation`),
//! node events (`node.event`) and time passage (`time.idle`). For each stimulus
//! it applies, in order:
//!
//! 1. [`mask`]: blocked-app drops and privacy redaction of secrets,
//! 2. [`throttle`]: the companion's own tier, interval and daily cap, checked
//!    without spending anything,
//! 3. [`triage`]: a bounded, advisory Decision Model call on the
//!    `attention.triage` slot, which never blocks the watch when the model is
//!    unassigned, busy or slow, and never sends a `local_only` observation to
//!    a cloud model,
//! 4. the atomic spend, right before the stimulus travels on: a stimulus a
//!    triage dropped, or one a concurrent stimulus overtook, costs nothing.
//!
//! The budget is counted on what really reaches the head
//! ([tasks](docs/features/tasks.md#自発的な行動の頻度と歯止め)), and it is that
//! far per companion: a row in the `companions` setting moves one companion's
//! tier, interval, cap and quiet hours without touching the others, and every
//! pass nobody reacts to doubles the interval up to a day, while a
//! `user.text` or a `presence.touch` sets it back.
//!
//! A `local_only` observation fails closed: only the text-only summary of a
//! triage that actually answered may reach the head, so an observation whose
//! triage was turned off, dropped, timed out or answered nothing is dropped
//! rather than passing its raw screen and blobs on. A quiet hour keeps the head
//! silent, so such a stimulus travels with `gesture_only` metadata and its
//! urgency unchanged, and the host renders a gesture instead of speech.
//!
//! The hook is `critical: false`: it may drop or annotate proactive stimuli,
//! but a failure inside it must never take the companion's attention layer
//! down. The plugin stores no conversation data: its own budgets hold only
//! times and counts.

mod budget;
mod mask;
mod throttle;
mod triage;

use std::collections::BTreeMap;
use std::sync::Arc;

use ene_domain::id::{CompanionId, PluginId};
use ene_domain::safety::{Stimulus, StimulusKind, StimulusPatch};
use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use ene_domain::types::{LocalizedText, Modality};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor};
use ene_plugin_abi::hooks::{OnCompanionDeletedInput, OnStimulusInput, OnStimulusOutput};
use ene_plugin_abi::host::{BoxFuture, Extension, HostContext, HostPlugin, HostSlot};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use parking_lot::{Mutex, RwLock};
use serde_json::{Map, Value};

pub use mask::PrivacyMask;
pub use throttle::{
    Budget, Budgets, CompanionOverrides, Frequency, Limits, ThrottleConfig, is_quiet_hour,
    local_hour_and_date, text_hash,
};
pub use triage::{DEFAULT_TIMEOUT, TRIAGE_SLOT, TriageOutcome, run_triage};

/// The plugin id this crate declares.
pub const PLUGIN_ID: &str = "ene.perception";

/// The clock the throttle reads, injectable so tests stay deterministic.
type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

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
    budgets: Mutex<Budgets>,
    context: HostSlot,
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

    /// Now, from the injected clock or the real one.
    fn now(&self) -> Timestamp {
        match &*self.clock.0.read() {
            Some(clock) => clock(),
            None => Timestamp::now(),
        }
    }

    /// The host's IANA timezone, falling back to UTC when it is unknown.
    async fn host_timezone(&self) -> TimeZone {
        let name = match self.context.get() {
            Ok(context) => context
                .host_timezone()
                .await
                .unwrap_or_else(|_| "UTC".to_owned()),
            Err(_) => "UTC".to_owned(),
        };
        match TimeZone::get(&name) {
            Ok(zone) => zone,
            Err(error) => {
                tracing::warn!(%error, %name, "unknown host timezone; reading quiet hours in UTC");
                TimeZone::UTC
            }
        }
    }

    /// Runs the whole masking -> frequency -> triage -> spend pipeline for one
    /// stimulus.
    ///
    /// The order is the point: nothing spends a companion's budget until a
    /// stimulus is certain to reach the head, so noise a triage dropped, a
    /// blocked app or a stimulus inside the interval costs the companion
    /// nothing.
    async fn evaluate_stimulus(&self, stimulus: &Stimulus) -> OnStimulusOutput {
        let kind = stimulus.kind;
        if is_person_activity(kind) {
            self.note_person_activity(stimulus.target_companion_id.as_ref())
                .await;
            return OnStimulusOutput::Continue;
        }
        let config = self.config.read().clone();
        let original_text = stimulus.text.as_deref().unwrap_or("");
        let app = stimulus.metadata.get("app").and_then(Value::as_str);
        if config.mask.is_blocked_app(app, original_text) && kind.can_drop() {
            return OnStimulusOutput::Drop;
        }
        let mut patch = StimulusPatch::default();
        if let Some(redacted) = config.mask.mask_text(original_text) {
            patch.text = Some(redacted);
        }
        let text = patch.text.as_deref().unwrap_or(original_text).to_owned();
        if !is_proactive(kind) {
            return finish(patch);
        }
        let companion = stimulus.target_companion_id.clone();
        // A tier of `off` asks for no proactive stimulus at all, whatever
        // interval or cap a setting names.
        let Some(limits) = config.throttle.limits(companion.as_ref()) else {
            return OnStimulusOutput::Drop;
        };
        let now = self.now();
        let timezone = self.host_timezone().await;
        let (hour, date) = local_hour_and_date(&now, &timezone);
        // This check only reads the budget; the spend happens once the
        // stimulus is sure to pass.
        let due = self
            .budgets
            .lock()
            .due(&limits, companion.as_ref(), &date, &now);
        if !due {
            return OnStimulusOutput::Drop;
        }
        let quiet = is_quiet_hour(hour, limits.quiet_hours_start, limits.quiet_hours_end);
        // `time.idle` only ever asks for speech, which a quiet hour silences.
        if quiet && kind == StimulusKind::TimeIdle {
            return OnStimulusOutput::Drop;
        }
        let summary = match self
            .triage(&config, stimulus, &text, companion.as_ref(), &now)
            .await
        {
            TriageOutcome::Drop => return OnStimulusOutput::Drop,
            TriageOutcome::Summarize { summary } => Some(summary),
            TriageOutcome::Continue | TriageOutcome::Unavailable => None,
        };
        if stimulus.local_only {
            // Fail closed: only a summary a triage actually answered may carry
            // a local-only stimulus, never its raw screen or images.
            if summary.is_none() {
                tracing::debug!(
                    "ene.perception drops a local-only stimulus that has no triage summary to travel as"
                );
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
        let spent = self.spend(&limits, companion.as_ref(), &date, &now).await;
        if !spent {
            return OnStimulusOutput::Drop;
        }
        finish(patch)
    }

    /// The Decision Model's verdict, or `Unavailable` when triage is off, the
    /// kind is never triaged, or the host handed no context to call it with.
    ///
    /// An identical repeat of the text this companion last sent to triage is
    /// dropped here, before any model call.
    async fn triage(
        &self,
        config: &PerceptionConfig,
        stimulus: &Stimulus,
        text: &str,
        companion: Option<&CompanionId>,
        now: &Timestamp,
    ) -> TriageOutcome {
        if !config.triage_enabled || !is_triageable(stimulus.kind) {
            return TriageOutcome::Unavailable;
        }
        let hash = text_hash(text);
        let repeat = {
            let mut budgets = self.budgets.lock();
            if budgets.is_repeat(companion, hash, now) {
                true
            } else {
                budgets.remember_triage(companion, hash, now);
                false
            }
        };
        if repeat {
            tracing::debug!("ene.perception drops a repeat of the text it last triaged");
            return TriageOutcome::Drop;
        }
        let Ok(context) = self.context.get() else {
            return TriageOutcome::Unavailable;
        };
        run_triage(&context, stimulus, text, DEFAULT_TIMEOUT).await
    }

    /// Spends one pass of a companion's budget, or answers `false` when a
    /// concurrent stimulus spent it first.
    async fn spend(
        &self,
        limits: &Limits,
        companion: Option<&CompanionId>,
        date: &str,
        now: &Timestamp,
    ) -> bool {
        let spent = self.budgets.lock().spend(limits, companion, date, now);
        if spent {
            self.persist(companion).await;
        }
        spent
    }

    /// The person spoke to or touched a companion, so its unanswered streak
    /// starts over. Their words are neither read nor logged, and nothing is
    /// written when there was no streak to reset.
    async fn note_person_activity(&self, companion: Option<&CompanionId>) {
        let changed = self.budgets.lock().reset_unanswered(companion);
        for key in changed {
            self.persist(key.as_ref()).await;
        }
    }

    /// Saves one companion's budget. A store that cannot answer is logged and
    /// swallowed: it must never block or fail the hook.
    async fn persist(&self, companion: Option<&CompanionId>) {
        let record = self.budgets.lock().record(companion).cloned();
        let Some(record) = record else {
            return;
        };
        let Ok(context) = self.context.get() else {
            return;
        };
        if let Err(error) = budget::save(&context, companion, &record).await {
            tracing::warn!(%error, "ene.perception could not save a pass budget");
        }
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
        Box::pin(async move {
            *self.config.write() = PerceptionConfig::from_settings(&settings);
            let restored = budget::load_all(&context).await;
            {
                let mut budgets = self.budgets.lock();
                *budgets = Budgets::default();
                for (companion, record) in restored {
                    budgets.restore(companion, record);
                }
            }
            self.context.set(context);
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        self.context.clear();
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

    fn on_companion_deleted(
        &self,
        input: OnCompanionDeletedInput,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let companion = input.companion_id;
            self.budgets.lock().forget(&companion);
            let Ok(context) = self.context.get() else {
                return Ok(());
            };
            if let Err(error) = budget::delete(&context, &companion).await {
                tracing::warn!(%error, "ene.perception could not delete a saved budget");
            }
            Ok(())
        })
    }
}

/// Whether the kind is the person's own doing: it only resets the unanswered
/// streak of the companion it is for.
fn is_person_activity(kind: StimulusKind) -> bool {
    matches!(kind, StimulusKind::UserText | StimulusKind::PresenceTouch)
}

/// Whether the frequency limits apply to this kind: the droppable proactive
/// stimuli this plugin subscribes to.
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
        id: TRIAGE_SLOT.to_owned(),
        modality: Modality::Language,
        fallback: Some("decision".to_owned()),
        companion_overridable: false,
    }];
    descriptor.hooks = vec![
        HookSubscription {
            event: HookEvent::OnStimulus,
            kinds: vec![
                StimulusKind::UserText,
                StimulusKind::PresenceTouch,
                StimulusKind::PresenceObservation,
                StimulusKind::NodeEvent,
                StimulusKind::TimeIdle,
            ],
            critical: false,
            priority: 100,
            timeout_ms: 10_000,
        },
        HookSubscription {
            event: HookEvent::OnCompanionDeleted,
            kinds: Vec::new(),
            critical: false,
            priority: 100,
            timeout_ms: 10_000,
        },
    ];
    descriptor.settings = settings_fields();
    descriptor
}

/// One allowed value of a `choice` setting.
fn choice(value: &str, ja: &str, en: &str) -> SettingChoice {
    SettingChoice {
        value: value.to_owned(),
        label: LocalizedText::ja_en(ja, en),
        description: None,
    }
}

/// The four tiers the `frequency` choice offers, in escalating order.
fn frequency_choices() -> Vec<SettingChoice> {
    vec![
        choice("off", "しない", "Off"),
        choice("low", "控えめ (3時間・1日3回)", "Low (3h interval, 3/day)"),
        choice(
            "normal",
            "ふつう (1時間・1日8回)",
            "Normal (1h interval, 8/day)",
        ),
        choice(
            "high",
            "よく話す (20分・1日20回)",
            "High (20m interval, 20/day)",
        ),
    ]
}

/// The `frequency` choice, defaulting to the middle tier.
fn frequency_field() -> SettingField {
    SettingField::new(
        "frequency",
        SettingType::Choice,
        LocalizedText::ja_en("自発的な声かけの頻度", "Proactive frequency"),
    )
    .with_choices(frequency_choices())
    .with_default(Value::String("normal".to_owned()))
}

/// The row fields of the `companions` setting: every value but the companion
/// id is optional, and an absent one follows the global setting.
fn companion_row_fields() -> Vec<SettingField> {
    let mut companion_id = SettingField::new(
        "companion_id",
        SettingType::Text,
        LocalizedText::ja_en("コンパニオンの ID", "Companion id"),
    );
    companion_id.required = true;
    vec![
        companion_id,
        SettingField::new(
            "frequency",
            SettingType::Choice,
            LocalizedText::ja_en(
                "この子の声かけの頻度 (未設定なら全体の設定)",
                "This companion's frequency (unset follows the global one)",
            ),
        )
        .with_choices(frequency_choices()),
        SettingField::new(
            "min_interval_minutes",
            SettingType::Number,
            LocalizedText::ja_en(
                "この子の最短間隔 (分)",
                "This companion's interval (minutes)",
            ),
        ),
        SettingField::new(
            "daily_limit",
            SettingType::Number,
            LocalizedText::ja_en("この子の 1 日の回数", "This companion's daily limit"),
        ),
        SettingField::new(
            "quiet_hours_start",
            SettingType::Number,
            LocalizedText::ja_en(
                "この子の声を出さない時間帯の開始 (0-23)",
                "This companion's quiet hours start (0-23)",
            ),
        ),
        SettingField::new(
            "quiet_hours_end",
            SettingType::Number,
            LocalizedText::ja_en(
                "この子の声を出さない時間帯の終了 (0-23)",
                "This companion's quiet hours end (0-23)",
            ),
        ),
    ]
}

/// Every setting the descriptor declares.
fn settings_fields() -> Vec<SettingField> {
    vec![
        frequency_field(),
        SettingField::new(
            "min_interval_minutes",
            SettingType::Number,
            LocalizedText::ja_en(
                "最短間隔の上書き (分。未設定なら頻度の値)",
                "Interval override (minutes; unset follows the frequency)",
            ),
        ),
        SettingField::new(
            "daily_limit",
            SettingType::Number,
            LocalizedText::ja_en(
                "1 日の回数の上書き (未設定なら頻度の値)",
                "Daily limit override (unset follows the frequency)",
            ),
        ),
        SettingField::new(
            "quiet_hours_start",
            SettingType::Number,
            LocalizedText::ja_en(
                "声を出さない時間帯の開始 (0-23)",
                "Quiet hours start (0-23)",
            ),
        )
        .with_default(Value::from(23)),
        SettingField::new(
            "quiet_hours_end",
            SettingType::Number,
            LocalizedText::ja_en("声を出さない時間帯の終了 (0-23)", "Quiet hours end (0-23)"),
        )
        .with_default(Value::from(7)),
        SettingField::new(
            "triage_enabled",
            SettingType::Boolean,
            LocalizedText::ja_en("Decision Model による選別", "Decision Model triage"),
        )
        .with_default(Value::Bool(true)),
        SettingField::new(
            "companions",
            SettingType::List,
            LocalizedText::ja_en(
                "コンパニオンごとの頻度と時間帯",
                "Per-companion frequency and quiet hours",
            ),
        )
        .with_item_fields(companion_row_fields()),
        SettingField::new(
            "masked_patterns",
            SettingType::List,
            LocalizedText::ja_en(
                "追加のマスクパターン (正規表現)",
                "Extra masking patterns (regex)",
            ),
        )
        .with_item_fields(vec![SettingField::new(
            "pattern",
            SettingType::Text,
            LocalizedText::ja_en("正規表現", "Pattern"),
        )]),
        SettingField::new(
            "blocked_apps",
            SettingType::List,
            LocalizedText::ja_en("ブロックするアプリ", "Blocked apps"),
        )
        .with_item_fields(vec![SettingField::new(
            "name",
            SettingType::Text,
            LocalizedText::ja_en("アプリ名", "App name"),
        )]),
    ]
}

impl PerceptionConfig {
    /// Resolves the saved settings, falling back to the declared defaults for
    /// anything absent, and logging (then ignoring) anything invalid.
    fn from_settings(settings: &Map<String, Value>) -> Self {
        let masked_patterns = list_setting(settings, "masked_patterns", "pattern");
        let blocked_apps = list_setting(settings, "blocked_apps", "name");
        Self {
            throttle: ThrottleConfig {
                frequency: frequency_value(settings.get("frequency"), "frequency")
                    .unwrap_or(Frequency::Normal),
                min_interval_minutes: minutes_value(
                    settings.get("min_interval_minutes"),
                    "min_interval_minutes",
                ),
                daily_limit: daily_value(settings.get("daily_limit"), "daily_limit"),
                quiet_hours_start: hour_value(
                    settings.get("quiet_hours_start"),
                    "quiet_hours_start",
                )
                .unwrap_or(23),
                quiet_hours_end: hour_value(settings.get("quiet_hours_end"), "quiet_hours_end")
                    .unwrap_or(7),
                companions: companion_overrides(settings),
            },
            triage_enabled: settings
                .get("triage_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            mask: PrivacyMask::new(&masked_patterns, &blocked_apps),
        }
    }
}

/// The tier one `frequency` value names, or `None` when it is absent or
/// invalid; an invalid one is logged so the person can see why it was ignored.
fn frequency_value(value: Option<&Value>, key: &str) -> Option<Frequency> {
    let word = value?.as_str()?;
    let tier = Frequency::parse(word);
    if tier.is_none() {
        tracing::warn!(%key, %word, "unknown frequency; ignoring it");
    }
    tier
}

/// An hour setting in 0..=23, or `None` when it is absent or out of range.
fn hour_value(value: Option<&Value>, key: &str) -> Option<u8> {
    let number = value?.as_u64()?;
    match u8::try_from(number) {
        Ok(hour) if hour <= 23 => Some(hour),
        _ => {
            tracing::warn!(%key, %number, "quiet hour outside 0..=23; ignoring it");
            None
        }
    }
}

/// A minutes setting in 1..=1440, or `None` when it is absent or out of range.
fn minutes_value(value: Option<&Value>, key: &str) -> Option<u32> {
    let number = value?.as_u64()?;
    match u32::try_from(number) {
        Ok(minutes) if (1..=1440).contains(&minutes) => Some(minutes),
        _ => {
            tracing::warn!(%key, %number, "interval outside 1..=1440 minutes; ignoring it");
            None
        }
    }
}

/// A daily limit, or `None` when it is absent or out of range. Zero is a limit
/// too: the person asked for no proactive stimulus.
fn daily_value(value: Option<&Value>, key: &str) -> Option<u32> {
    let number = value?.as_u64()?;
    match u32::try_from(number) {
        Ok(limit) => Some(limit),
        Err(_) => {
            tracing::warn!(%key, %number, "daily limit out of range; ignoring it");
            None
        }
    }
}

/// The per-companion rows of the `companions` setting, keyed by companion id.
/// A row without an id, or with an id that is only whitespace, is skipped.
fn companion_overrides(settings: &Map<String, Value>) -> BTreeMap<CompanionId, CompanionOverrides> {
    let Some(rows) = settings.get("companions").and_then(Value::as_array) else {
        return BTreeMap::new();
    };
    let mut overrides = BTreeMap::new();
    for row in rows {
        let Some(id) = row
            .get("companion_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            tracing::warn!("skipping a companions row without a companion id");
            continue;
        };
        overrides.insert(
            CompanionId::from(id),
            CompanionOverrides {
                frequency: frequency_value(row.get("frequency"), "companions.frequency"),
                min_interval_minutes: minutes_value(
                    row.get("min_interval_minutes"),
                    "companions.min_interval_minutes",
                ),
                daily_limit: daily_value(row.get("daily_limit"), "companions.daily_limit"),
                quiet_hours_start: hour_value(
                    row.get("quiet_hours_start"),
                    "companions.quiet_hours_start",
                ),
                quiet_hours_end: hour_value(
                    row.get("quiet_hours_end"),
                    "companions.quiet_hours_end",
                ),
            },
        );
    }
    overrides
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
