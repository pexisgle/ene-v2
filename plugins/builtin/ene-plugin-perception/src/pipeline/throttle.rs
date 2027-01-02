//! The frequency rules for proactive stimuli: the tiers with their intervals and
//! daily caps, the quiet window, the budget one companion has spent and the dedup
//! gate that spares the triage model a repeat.
//!
//! Everything here is pure: the caller injects `now` and the host's timezone, and
//! one budget belongs to one companion, so one companion speaking never mutes
//! another.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::time::Duration;

use ene_domain::id::CompanionId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// The longest a doubled interval may grow.
const MAX_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// How often the interval may double before the cap above holds it anyway.
const MAX_DOUBLINGS: u32 = 16;

/// How long after the last triaged text an identical one counts as a repeat.
const DEDUP_WINDOW_SECS: i64 = 10 * 60;

/// How often the companion may proactively speak, from the `frequency` setting.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Frequency {
    Off,
    Low,
    Normal,
    High,
}

impl Frequency {
    /// The tier's own interval, `None` when the tier is off.
    pub(crate) fn interval(self) -> Option<Duration> {
        match self {
            Self::Off => None,
            Self::Low => Some(Duration::from_secs(3 * 60 * 60)),
            Self::Normal => Some(Duration::from_secs(60 * 60)),
            Self::High => Some(Duration::from_secs(20 * 60)),
        }
    }

    /// The most proactive stimuli the tier allows in one local day.
    pub(crate) fn daily_cap(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Low => 3,
            Self::Normal => 8,
            Self::High => 20,
        }
    }
}

/// The rules one companion speaks under, with its tier and its own overrides
/// already applied.
pub(crate) struct Limits {
    /// The interval between two stimuli while the person reacts.
    pub(crate) interval: Duration,
    /// The most stimuli one local day may pass.
    pub(crate) daily_cap: u32,
    /// The first quiet hour, 0..=23; `start == end` disables quiet hours.
    pub(crate) quiet_start: u8,
    /// The hour the quiet window ends (exclusive), 0..=23.
    pub(crate) quiet_end: u8,
}

impl Limits {
    /// The interval after `unanswered` passes nobody reacted to: doubled for each
    /// of them and never longer than a day.
    fn interval_after(&self, unanswered: u32) -> Duration {
        let factor = 1u64 << unanswered.min(MAX_DOUBLINGS);
        let seconds = self.interval.as_secs().saturating_mul(factor);
        Duration::from_secs(seconds.min(MAX_INTERVAL_SECS))
    }
}

/// What one companion's budget remembers, in memory and in the store: no
/// conversation text, only when it last passed a stimulus, the local day and count
/// that belong together, and how many passes went unanswered.
#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct Budget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_pass: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) day: Option<String>,
    #[serde(default)]
    pub(crate) daily_count: u32,
    #[serde(default)]
    pub(crate) unanswered: u32,
}

/// One budget's key: the companion a stimulus is for, or none for a stimulus with
/// no target at all.
pub(crate) type Key = Option<CompanionId>;

/// The plugin's frequency memory: one budget per companion, plus the hash of the
/// text each companion last sent to triage.
#[derive(Default)]
pub(crate) struct Budgets {
    spent: BTreeMap<Key, Budget>,
    triaged: BTreeMap<Key, (u64, i64)>,
}

impl Budgets {
    /// The budgets a restart loaded, with no repeat memory yet.
    pub(crate) fn restored(spent: BTreeMap<Key, Budget>) -> Self {
        Self {
            spent,
            triaged: BTreeMap::new(),
        }
    }

    /// Whether one companion may pass a stimulus now, changing nothing: one with
    /// no budget yet is due, and the first stimulus spends it.
    pub(crate) fn due(
        &self,
        limits: &Limits,
        companion: Option<&CompanionId>,
        date: &str,
        now: &Timestamp,
    ) -> bool {
        let Some(budget) = self.spent.get(&companion.cloned()) else {
            return limits.daily_cap > 0;
        };
        let counted = if budget.day.as_deref() == Some(date) {
            budget.daily_count
        } else {
            0
        };
        if counted >= limits.daily_cap {
            return false;
        }
        let Some(last) = budget.last_pass else {
            return true;
        };
        // A pass in the future means the clock was set back, which must not silence
        // the companion until it catches up.
        let interval = limits.interval_after(budget.unanswered).as_secs();
        let elapsed = now.as_second().saturating_sub(last);
        !(0..i64::try_from(interval).unwrap_or(i64::MAX)).contains(&elapsed)
    }

    /// Spends one pass, or answers `false` when it is no longer due, so a stimulus
    /// a concurrent one overtook is dropped instead of counted.
    pub(crate) fn spend(
        &mut self,
        limits: &Limits,
        companion: Option<&CompanionId>,
        date: &str,
        now: &Timestamp,
    ) -> bool {
        if !self.due(limits, companion, date, now) {
            return false;
        }
        let budget = self.spent.entry(companion.cloned()).or_default();
        budget.last_pass = Some(now.as_second());
        if budget.day.as_deref() != Some(date) {
            budget.day = Some(date.to_owned());
            budget.daily_count = 0;
        }
        budget.daily_count = budget.daily_count.saturating_add(1);
        budget.unanswered = budget.unanswered.saturating_add(1);
        true
    }

    /// Forgets the unanswered streak of one companion, or of every one when the
    /// stimulus named no target, and answers which budgets changed so only those
    /// are written back.
    pub(crate) fn reset_unanswered(&mut self, companion: Option<&CompanionId>) -> Vec<Key> {
        let mut reset = Vec::new();
        for (key, budget) in &mut self.spent {
            let wanted = companion.is_none_or(|target| key.as_ref() == Some(target));
            if wanted && std::mem::take(&mut budget.unanswered) > 0 {
                reset.push(key.clone());
            }
        }
        reset
    }

    /// Whether this text repeats the one the companion last sent to triage within
    /// [`DEDUP_WINDOW_SECS`], remembering it when it does not.
    pub(crate) fn repeat(
        &mut self,
        companion: Option<&CompanionId>,
        hash: u64,
        now: &Timestamp,
    ) -> bool {
        let key = companion.cloned();
        let repeated = self.triaged.get(&key).is_some_and(|(last, at)| {
            *last == hash && now.as_second().saturating_sub(*at) < DEDUP_WINDOW_SECS
        });
        if !repeated {
            self.triaged.insert(key, (hash, now.as_second()));
        }
        repeated
    }

    /// The budget one companion has spent, when it has one.
    pub(crate) fn record(&self, companion: Option<&CompanionId>) -> Option<&Budget> {
        self.spent.get(&companion.cloned())
    }

    /// Drops one companion's budget and repeat memory, for a companion that no
    /// longer exists.
    pub(crate) fn forget(&mut self, companion: &CompanionId) {
        let key = Some(companion.clone());
        self.spent.remove(&key);
        self.triaged.remove(&key);
    }
}

/// Whether `hour` (local, 0..=23) falls inside the quiet window: a wrapping one
/// like 23..7 covers both sides, and `start == end` disables it.
pub(crate) fn is_quiet_hour(hour: i8, start: u8, end: u8) -> bool {
    let hour = hour.clamp(0, 23) as u8;
    if start == end {
        return false;
    }
    if start < end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

/// The hash of one stimulus text, for the dedup gate: a hash rather than the text,
/// so what the person was looking at is not kept in memory.
pub(crate) fn text_hash(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}
