//! Frequency limits, quiet hours and text repeats for proactive stimuli.
//!
//! Every helper here is pure: the caller injects `now` as a [`Timestamp`] and
//! the host's IANA timezone as a [`TimeZone`], so tests exercise the tier
//! limits, the quiet window across midnight, the daily reset and the doubling
//! after an unanswered stimulus without sleeping. [`Budgets`] is the plugin's
//! memory of what each companion has spent; [`crate::budget`] keeps it across a
//! restart.
//!
//! The interval, the daily cap and the repeat gate all belong to one
//! companion, so companion A speaking never mutes companion B. Only a stimulus
//! that really travels to the head spends a budget: [`Budgets::due`] checks
//! without spending, and [`Budgets::spend`] is the one call that does, so a
//! stimulus a triage dropped, or one a concurrent stimulus overtook, costs
//! nothing.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::time::Duration;

use ene_domain::id::CompanionId;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

/// The longest a doubled interval may grow.
const MAX_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// How often the interval may double before the cap is reached anyway, so a
/// long silence cannot shift the arithmetic out of range.
const MAX_DOUBLINGS: u32 = 16;

/// How long after the last triaged text an identical one counts as a repeat.
pub(crate) const REPEAT_WINDOW: Duration = Duration::from_secs(10 * 60);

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

    /// The tier's own minimum interval, `None` when the tier is off.
    pub fn min_interval(self) -> Option<Duration> {
        match self {
            Self::Off => None,
            Self::Low => Some(Duration::from_secs(3 * 60 * 60)),
            Self::Normal => Some(Duration::from_secs(60 * 60)),
            Self::High => Some(Duration::from_secs(20 * 60)),
        }
    }

    /// The most proactive stimuli the tier allows in one local day.
    pub fn daily_cap(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Low => 3,
            Self::Normal => 8,
            Self::High => 20,
        }
    }
}

/// The parts of one companion's row in the `companions` setting that differ
/// from the global defaults; every one of them is optional, because a row may
/// change only the interval, only the quiet hours, or only the tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompanionOverrides {
    pub frequency: Option<Frequency>,
    pub min_interval_minutes: Option<u32>,
    pub daily_limit: Option<u32>,
    pub quiet_hours_start: Option<u8>,
    pub quiet_hours_end: Option<u8>,
}

/// The throttle-relevant settings, resolved from the plugin settings: one global
/// tier with optional overrides, plus one row per companion that wants its own.
#[derive(Clone, Debug)]
pub struct ThrottleConfig {
    /// The tier every companion without a row of its own speaks under.
    pub frequency: Frequency,
    /// Replaces the tier's interval, in minutes.
    pub min_interval_minutes: Option<u32>,
    /// Replaces the tier's daily cap.
    pub daily_limit: Option<u32>,
    /// The first quiet hour, 0..=23; `quiet_hours_start == quiet_hours_end`
    /// disables quiet hours.
    pub quiet_hours_start: u8,
    /// The hour the quiet window ends (exclusive), 0..=23.
    pub quiet_hours_end: u8,
    /// The companions that keep their own tier, interval, cap or quiet hours.
    pub companions: BTreeMap<CompanionId, CompanionOverrides>,
}

impl Default for ThrottleConfig {
    fn default() -> Self {
        Self {
            frequency: Frequency::Normal,
            min_interval_minutes: None,
            daily_limit: None,
            quiet_hours_start: 23,
            quiet_hours_end: 7,
            companions: BTreeMap::new(),
        }
    }
}

impl ThrottleConfig {
    /// The rules one companion speaks under, or `None` when its tier is off:
    /// no number setting can talk an `off` tier into speaking.
    pub fn limits(&self, companion: Option<&CompanionId>) -> Option<Limits> {
        let overrides = companion.and_then(|id| self.companions.get(id));
        let frequency = overrides
            .and_then(|own| own.frequency)
            .unwrap_or(self.frequency);
        let tier_interval = frequency.min_interval()?;
        let minutes = overrides
            .and_then(|own| own.min_interval_minutes)
            .or(self.min_interval_minutes);
        let daily_limit = overrides
            .and_then(|own| own.daily_limit)
            .or(self.daily_limit);
        Some(Limits {
            interval: Duration::from_secs(
                minutes.map_or(tier_interval.as_secs(), |minutes| u64::from(minutes) * 60),
            ),
            daily_cap: daily_limit.unwrap_or_else(|| frequency.daily_cap()),
            quiet_hours_start: overrides
                .and_then(|own| own.quiet_hours_start)
                .unwrap_or(self.quiet_hours_start),
            quiet_hours_end: overrides
                .and_then(|own| own.quiet_hours_end)
                .unwrap_or(self.quiet_hours_end),
        })
    }
}

/// The frequency rules one companion speaks under, with every override of its
/// tier already applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The interval between two proactive stimuli while the person reacts.
    pub interval: Duration,
    /// The most stimuli one local day may pass.
    pub daily_cap: u32,
    /// The first quiet hour, 0..=23.
    pub quiet_hours_start: u8,
    /// The hour the quiet window ends (exclusive), 0..=23.
    pub quiet_hours_end: u8,
}

impl Limits {
    /// The interval after `unanswered` passes nobody reacted to: doubled for
    /// each of them (1x, 2x, 4x, …) and never longer than a day.
    pub fn interval_after(&self, unanswered: u32) -> Duration {
        let seconds = self
            .interval
            .as_secs()
            .saturating_mul(1u64 << unanswered.min(MAX_DOUBLINGS));
        Duration::from_secs(seconds.min(MAX_INTERVAL.as_secs()))
    }
}

/// What one companion's budget remembers, in memory and in the store.
///
/// It holds no conversation text: only when the companion last let a stimulus
/// through, the local day that count belongs to, how many passed that day and
/// how many of them in a row went unanswered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    /// When the companion last passed a stimulus, in epoch seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass: Option<i64>,
    /// The local date (`YYYY-MM-DD`) `daily_count` belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
    /// How many stimuli passed during `day`.
    #[serde(default)]
    pub daily_count: u32,
    /// How many passes in a row the person has not reacted to.
    #[serde(default)]
    pub unanswered: u32,
}

impl Budget {
    /// The passes counted for `date`, which is none once the day moved on.
    fn count_on(&self, date: &str) -> u32 {
        if self.day.as_deref() == Some(date) {
            self.daily_count
        } else {
            0
        }
    }
}

/// One companion's budget key: the companion a stimulus is for, or `None` for a
/// stimulus with no target at all.
type Key = Option<CompanionId>;

/// The plugin's frequency memory: one budget per companion, plus the hash of
/// the text each companion last sent to triage.
#[derive(Debug, Default)]
pub struct Budgets {
    companions: BTreeMap<Key, Budget>,
    triaged: BTreeMap<Key, (u64, i64)>,
}

impl Budgets {
    /// Whether one companion may pass a stimulus now, changing nothing.
    ///
    /// A companion with no budget yet is due: the first stimulus of a day
    /// spends it.
    pub fn due(
        &self,
        limits: &Limits,
        companion: Option<&CompanionId>,
        date: &str,
        now: &Timestamp,
    ) -> bool {
        if limits.daily_cap == 0 {
            return false;
        }
        let Some(budget) = self.companions.get(&companion.cloned()) else {
            return true;
        };
        if let Some(last) = budget.last_pass {
            let interval = limits.interval_after(budget.unanswered);
            let elapsed = now.as_second().saturating_sub(last);
            // A pass that lies in the future means the clock was set back, which
            // must not silence the companion until it catches up.
            if (0..i64::try_from(interval.as_secs()).unwrap_or(i64::MAX)).contains(&elapsed) {
                return false;
            }
        }
        budget.count_on(date) < limits.daily_cap
    }

    /// Spends one pass, or answers `false` when it is no longer due — which is
    /// how a stimulus a concurrent one overtook is dropped instead of counted.
    pub fn spend(
        &mut self,
        limits: &Limits,
        companion: Option<&CompanionId>,
        date: &str,
        now: &Timestamp,
    ) -> bool {
        if !self.due(limits, companion, date, now) {
            return false;
        }
        let budget = self.companions.entry(companion.cloned()).or_default();
        budget.last_pass = Some(now.as_second());
        if budget.day.as_deref() != Some(date) {
            budget.day = Some(date.to_owned());
            budget.daily_count = 0;
        }
        budget.daily_count = budget.daily_count.saturating_add(1);
        budget.unanswered = budget.unanswered.saturating_add(1);
        true
    }

    /// Forgets the unanswered streak of one companion, or of every one of them
    /// when the stimulus named no target, and answers which budgets changed so
    /// only those are written back.
    pub fn reset_unanswered(
        &mut self,
        companion: Option<&CompanionId>,
    ) -> Vec<Option<CompanionId>> {
        match companion {
            Some(target) => {
                let key = Some(target.clone());
                let reset = self
                    .companions
                    .get_mut(&key)
                    .is_some_and(|budget| std::mem::take(&mut budget.unanswered) > 0);
                if reset { vec![key] } else { Vec::new() }
            }
            None => {
                let mut reset = Vec::new();
                for (key, budget) in &mut self.companions {
                    if std::mem::take(&mut budget.unanswered) > 0 {
                        reset.push(key.clone());
                    }
                }
                reset
            }
        }
    }

    /// Whether this text repeats the one the companion last sent to triage,
    /// within [`REPEAT_WINDOW`].
    pub fn is_repeat(&self, companion: Option<&CompanionId>, hash: u64, now: &Timestamp) -> bool {
        let seen = self.triaged.get(&companion.cloned());
        let window = i64::try_from(REPEAT_WINDOW.as_secs()).unwrap_or(i64::MAX);
        seen.is_some_and(|(last, at)| *last == hash && now.as_second().saturating_sub(*at) < window)
    }

    /// Remembers the text one companion just sent to triage.
    pub fn remember_triage(&mut self, companion: Option<&CompanionId>, hash: u64, now: &Timestamp) {
        self.triaged
            .insert(companion.cloned(), (hash, now.as_second()));
    }

    /// The budget one companion has spent, when it has one.
    pub fn record(&self, companion: Option<&CompanionId>) -> Option<&Budget> {
        self.companions.get(&companion.cloned())
    }

    /// Puts a restored record in place of whatever this companion had, so a
    /// restart continues the budget instead of handing out a fresh one.
    pub fn restore(&mut self, companion: Option<CompanionId>, budget: Budget) {
        self.companions.insert(companion, budget);
    }

    /// Drops one companion's budget and repeat memory, for a companion that no
    /// longer exists.
    pub fn forget(&mut self, companion: &CompanionId) {
        let key = Some(companion.clone());
        self.companions.remove(&key);
        self.triaged.remove(&key);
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

/// The hash of one stimulus text, for the in-memory repeat gate. A hash rather
/// than the text, so what the person was looking at is not kept in memory.
pub fn text_hash(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}
