//! The cohesive pieces of the single actor's state.
//!
//! The host keeps exactly one actor, so these structs own their contents
//! outright: no lock guards them, and every transition happens on the actor's
//! own task. Splitting them keeps one invariant per struct instead of one long
//! list of fields on `Actor`.

use crate::{approval::Pending, journal::Journal};
use anyhow::Result;
use sqlx::SqlitePool;
use std::collections::{BTreeMap, HashMap, VecDeque, hash_map::Entry};
use tokio_util::sync::CancellationToken;

/// Upper bound on queued non-forced notices per companion.
const PENDING_NOTICES: usize = 4;

/// Upper bound on reports waiting for an idle companion.
const PENDING_REPORTS: usize = 128;

/// One dialogue turn in flight.
pub(crate) struct Turn {
    pub id: String,
    pub cancel: CancellationToken,
    pub partial_text: String,
}

/// Everything one companion conversation owns: the journal, the turn in
/// flight, the group it answers, and the notices and reports that wait for a
/// turn to carry them.
///
/// A companion has at most one journal and at most one turn, which is why both
/// maps key on the companion id and neither is ever shared between actors.
#[derive(Default)]
pub(crate) struct Conversations {
    journals: HashMap<String, Journal>,
    pub turns: HashMap<String, Turn>,
    /// The companion that won a grouped utterance, keyed by group id.
    pub groups: HashMap<String, Option<String>>,
    /// Notices a client must see but that must not force a dialogue turn.
    notices: HashMap<String, Vec<String>>,
    reports: VecDeque<(String, String)>,
    /// The message count a running reflection already covers, so one
    /// companion never starts two reflections over the same transcript.
    pub reflecting: HashMap<String, u64>,
    /// The spoken input each companion's running turn answers, `(turn, text)`,
    /// while that turn has shown, said and done nothing: a speaker who goes on
    /// talking is then still saying the same thing.
    pub unanswered: HashMap<String, (String, String)>,
}

impl Conversations {
    pub(crate) fn companions(&self) -> Vec<String> {
        self.journals.keys().cloned().collect()
    }

    /// Opens the journal of a companion the first time a turn needs it.
    pub(crate) async fn journal(
        &mut self,
        companion: &str,
        db: &SqlitePool,
        shutdown: CancellationToken,
    ) -> Result<&mut Journal> {
        Ok(match self.journals.entry(companion.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(Journal::open(companion.to_owned(), db.clone(), shutdown).await?)
            }
        })
    }

    /// Takes the notices the next turn must carry, leaving none behind.
    pub(crate) fn take_notices(&mut self, companion: &str) -> Vec<String> {
        self.notices.remove(companion).unwrap_or_default()
    }

    /// Queues a notice for the next turn of a companion, dropping the oldest
    /// once the cap is reached so a companion that stops answering cannot grow
    /// the queue without bound.
    pub(crate) fn queue_notice(&mut self, companion: &str, text: String) {
        let pending = self.notices.entry(companion.to_owned()).or_default();
        if pending.len() == PENDING_NOTICES {
            pending.remove(0);
        }
        pending.push(text);
    }

    pub(crate) fn report(&mut self, companion: String, message: String) {
        if self.reports.len() == PENDING_REPORTS {
            self.reports.pop_front();
        }
        self.reports.push_back((companion, message));
    }

    /// Removes the first report whose companion is idle, if there is one.
    pub(crate) fn next_report(&mut self) -> Option<(String, String)> {
        let index = self
            .reports
            .iter()
            .position(|(companion, _)| !self.turns.contains_key(companion))?;
        self.reports.remove(index)
    }

    /// Drops a group claim no turn answers any more.
    pub(crate) fn clean_group(&mut self, turn: &str) {
        if !self.turns.values().any(|active| active.id == turn) {
            self.groups.remove(turn);
        }
    }
}

/// The approval cards a person may still answer.
#[derive(Default)]
pub(crate) struct Approvals {
    pub pending: BTreeMap<String, Pending>,
    /// Counts the times a receiver changed; an approval given before the
    /// latest change fails its last check.
    pub revision: u64,
    /// What a person allowed for the rest of one run. Kept in memory only.
    pub for_run: Vec<RunGrant>,
}

/// "Allow for this run": the same companion, run, receiver and operation on
/// the same device, until a receiver changes or the device says hello again.
#[derive(PartialEq, Eq)]
pub(crate) struct RunGrant {
    pub companion: String,
    pub run: String,
    pub receiver: String,
    pub operation: String,
    pub device: String,
    pub revision: u64,
}

impl Approvals {
    /// Withdraws the cards of one run and returns how many were withdrawn.
    pub(crate) fn revoke(&mut self, companion: &str, run: &str) -> usize {
        let before = self.pending.len();
        self.pending.retain(|_, approval| {
            approval.card.companion_id != companion || approval.card.run_id != run
        });
        self.for_run
            .retain(|grant| grant.companion != companion || grant.run != run);
        before - self.pending.len()
    }
}

/// Which companion may speak, and over what.
///
/// Two companions never talk over each other, so the floor names the exact
/// `(companion, utterance)` allowed to play; a newer one replaces it.
#[derive(Default)]
pub(crate) struct Speech {
    pub speaking: HashMap<String, CancellationToken>,
    pub floor: Option<(String, String)>,
    /// How many input streams are open on each device: a voice that has not
    /// started there waits until the speaker is done.
    pub listening: HashMap<String, usize>,
}
