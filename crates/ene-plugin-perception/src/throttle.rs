//! Deduplication, frequency caps and quiet hours for proactive stimuli.
//!
//! Every helper here is pure: the caller injects `now` as a [`Timestamp`] and
//! the host's IANA timezone as a [`TimeZone`], so tests exercise quiet hours,
//! midnight wrap-around, dedup windows and daily resets without sleeping.
//! The plugin keeps one [`ThrottleState`] in memory and feeds it through
//! [`evaluate`] for each droppable proactive stimulus.
//!
//! The interval and the daily cap belong to one companion: the dedup key already
//! names the target, and the budget is kept per target too, so companion A
//! speaking does not mute companion B for the next three hours.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use ene_domain::id::CompanionId;
use ene_domain::safety::StimulusKind;
use jiff::Timestamp;
use jiff::tz::TimeZone;

/// The most dedup keys kept in memory before the oldest are evicted.
const MAX_RECENT_KEYS: usize = 256;

/// How often the companion may proactively speak, from the `frequency` setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frequency {
    Off,
    Low,
    Normal,
    High,
}

impl Frequency {
    /// Parses the setting word; anything else is `None` and the caller falls
    /// back to the default tier.
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "off" => Some(Self::Off),
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "high" => Some(Self::High),
            _ => None,
        }
    }

    /// The minimum interval between two proactive stimuli, `None` when off.
    pub fn min_interval(self) -> Option<Duration> {
        match self {
            Self::Off => None,
            Self::Low => Some(Duration::from_secs(3 * 60 * 60)),
            Self::Normal => Some(Duration::from_secs(60 * 60)),
            Self::High => Some(Duration::from_secs(20 * 60)),
        }
    }

    /// The most proactive stimuli one local day allows.
    pub fn daily_cap(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Low => 3,
            Self::Normal => 8,
            Self::High => 20,
        }
    }
}

/// The throttle-relevant settings, resolved from the plugin settings.
#[derive(Clone, Debug)]
pub struct ThrottleConfig {
    pub frequency: Frequency,
    /// The first quiet hour, 0..=23; `quiet_hours_start == quiet_hours_end`
    /// disables quiet hours.
    pub quiet_hours_start: u8,
    /// The hour the quiet window ends (exclusive), 0..=23.
    pub quiet_hours_end: u8,
    /// Identical stimuli inside this many seconds are duplicates.
    pub dedup_window_seconds: u64,
}

impl Default for ThrottleConfig {
    fn default() -> Self {
        Self {
            frequency: Frequency::Normal,
            quiet_hours_start: 23,
            quiet_hours_end: 7,
            dedup_window_seconds: 60,
        }
    }
}

/// What [`evaluate`] decided for one stimulus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThrottleDecision {
    /// Let the stimulus through; the state now counts it.
    Allow,
    /// Drop the stimulus.
    Drop,
    /// Keep it but tag `quiet_hours` and downgrade its urgency, so the head
    /// stays silent or gesture-only.
    QuietHours,
}

/// One stimulus, as the throttle reads it.
#[derive(Clone, Copy, Debug)]
pub struct ThrottleSubject<'a> {
    /// The companion the stimulus is for, whose own budget it spends.
    pub companion: Option<&'a CompanionId>,
    pub kind: StimulusKind,
    /// The normalized `(kind, target_companion_id, text)` dedup key.
    pub dedup_key: &'a str,
    pub now: &'a Timestamp,
    pub timezone: &'a TimeZone,
}

/// One companion's own interval and daily budget.
#[derive(Clone, Debug, Default)]
struct CompanionBudget {
    /// When this companion last spent its interval budget.
    last_pass: Option<Timestamp>,
    /// The local date `daily_count` belongs to.
    day: Option<String>,
    /// How many proactive stimuli this companion spoke on during `day`.
    daily_count: u32,
}

/// The in-memory throttle memory: one budget per companion plus the recent dedup
/// keys, which every companion shares. A daily budget resets on its own when the
/// local date changes.
#[derive(Debug, Default)]
pub struct ThrottleState {
    companions: BTreeMap<Option<CompanionId>, CompanionBudget>,
    recent: VecDeque<(String, Timestamp)>,
}

impl ThrottleState {
    /// The budget one companion has spent so far.
    fn budget(&mut self, companion: Option<&CompanionId>) -> &mut CompanionBudget {
        self.companions.entry(companion.cloned()).or_default()
    }
}

/// Whether `hour` (local, 0..=23) falls inside the quiet window.
///
/// Supports wrapping windows like `23..7` (quiet at 23:30 and 06:30) and
/// same-day windows like `1..5`; `start == end` disables quiet hours.
pub fn is_quiet_hour(hour: i8, start: u8, end: u8) -> bool {
    if start == end {
        return false;
    }
    let hour = hour.clamp(0, 23) as u8;
    if start < end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

/// The local hour and local date (`YYYY-MM-DD`) of `now` in `tz`.
pub fn local_hour_and_date(now: &Timestamp, tz: &TimeZone) -> (i8, String) {
    let zoned = now.to_zoned_datetime(tz.clone());
    (zoned.hour(), zoned.date().to_string())
}

/// Decides one droppable proactive stimulus against the config and state.
///
/// Order: frequency off, dedup, quiet hours, minimum interval, daily cap. Only
/// an [`ThrottleDecision::Allow`] consumes interval and daily budget, and only
/// the budget of the companion the stimulus is for.
pub fn evaluate(
    config: &ThrottleConfig,
    state: &mut ThrottleState,
    subject: &ThrottleSubject<'_>,
) -> ThrottleDecision {
    if config.frequency == Frequency::Off {
        return ThrottleDecision::Drop;
    }
    let window_seconds = i64::try_from(config.dedup_window_seconds).unwrap_or(i64::MAX);
    prune_recent(state, subject.now, window_seconds);
    if state.recent.iter().any(|(key, _)| key == subject.dedup_key) {
        return ThrottleDecision::Drop;
    }
    let (hour, date) = local_hour_and_date(subject.now, subject.timezone);
    if is_quiet_hour(hour, config.quiet_hours_start, config.quiet_hours_end) {
        if subject.kind == StimulusKind::TimeIdle {
            return ThrottleDecision::Drop;
        }
        remember(state, subject.dedup_key, subject.now);
        return ThrottleDecision::QuietHours;
    }
    let budget = state.budget(subject.companion);
    if let (Some(interval), Some(last)) = (config.frequency.min_interval(), budget.last_pass)
        && elapsed_seconds(subject.now, &last)
            < i64::try_from(interval.as_secs()).unwrap_or(i64::MAX)
    {
        return ThrottleDecision::Drop;
    }
    if budget.day.as_deref() != Some(date.as_str()) {
        budget.day = Some(date);
        budget.daily_count = 0;
    }
    if budget.daily_count >= config.frequency.daily_cap() {
        return ThrottleDecision::Drop;
    }
    budget.last_pass = Some(*subject.now);
    budget.daily_count += 1;
    remember(state, subject.dedup_key, subject.now);
    ThrottleDecision::Allow
}

/// Whole seconds from `earlier` to `now`; negative when the clock moved back.
fn elapsed_seconds(now: &Timestamp, earlier: &Timestamp) -> i64 {
    now.as_second() - earlier.as_second()
}

/// Drops dedup keys that fell out of the window and evicts the oldest keys
/// beyond the bound.
fn prune_recent(state: &mut ThrottleState, now: &Timestamp, window_seconds: i64) {
    state
        .recent
        .retain(|(_, at)| elapsed_seconds(now, at) < window_seconds);
    while state.recent.len() > MAX_RECENT_KEYS {
        state.recent.pop_front();
    }
}

/// Records one seen dedup key.
fn remember(state: &mut ThrottleState, dedup_key: &str, now: &Timestamp) {
    state.recent.push_back((dedup_key.to_owned(), *now));
}
