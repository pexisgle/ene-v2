//! One resident loop per companion: the only owner of its running turn, the
//! stimuli it waits on and where it lives.
//!
//! The loop never awaits a model or the network. A turn runs in a cancellable
//! job, and the loop keeps reading orders while it runs, so a stop, a call or
//! an erasure still arrives in the middle of a reply. The job fixes how the turn
//! ended; the loop tells the clients, once it has done everything that end
//! implies, so a client that sees an end never finds work the turn left behind.

use crate::{
    KernelInner, KernelResult,
    clock::now_iso8601,
    dialogue::{TurnEnd, TurnPlan, close_record, run_turn},
    state::RunningTurn,
    stimulus_kind_name, stimulus_label, stimulus_text,
};
use ene_domain::{
    id::{ClientId, CompanionId, TurnId, UtteranceId},
    safety::Stimulus,
    types::{ErrorReason, Urgency},
};
use ene_protocol::control::{ActiveTurnState, TurnFailure, TurnPhase};
use ene_store::work::InboxRecord;
use jiff::{SignedDuration, Timestamp};
use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::{JoinError, JoinHandle},
};
use tokio_util::sync::CancellationToken;

/// How many background texts a loop keeps for the next turn.
const MAX_NOTES: usize = 20;
/// The first wait before a kept inbox row is tried again.
const BACKOFF_SECS: i64 = 5;
/// The longest wait before a kept inbox row is tried again.
const MAX_BACKOFF_SECS: i64 = 300;
/// What a turn whose job panicked is reported as.
const BROKE_OFF: &str = "the turn broke off";

/// What one companion's loop is asked to do.
pub(crate) enum Order {
    /// A stimulus that may start, interrupt or wait for a turn.
    Stimulus {
        plan: TurnPlan,
        urgency: Urgency,
        /// Answers `false` when the loop discarded it.
        accepted: oneshot::Sender<bool>,
    },
    /// The person's words are about to be saved: settle the running turn, say
    /// when that is done, and then take the plan that answers them.
    ///
    /// The reply they cut off is written and numbered before their sentence,
    /// which is why their words wait for `settled`.
    Yield {
        settled: oneshot::Sender<()>,
        words: oneshot::Receiver<TurnPlan>,
    },
    /// A row was added to the SQLite inbox.
    Inbox,
    /// Stops the running turn, or the one waiting to answer an utterance.
    Stop(StopTarget),
    /// Moves the companion and answers the presence generation it left it at.
    Move {
        change: Move,
        done: oneshot::Sender<KernelResult<u64>>,
    },
    /// Stops for an erasure, answers when stopped, and waits to be let go.
    Pause {
        stopped: oneshot::Sender<()>,
        resume: oneshot::Receiver<()>,
    },
}

/// What one [`Order::Stop`] matches.
pub(crate) enum StopTarget {
    Turn(TurnId),
    Utterance(UtteranceId),
}

/// Where one companion should be after an [`Order::Move`].
#[derive(Clone)]
pub(crate) enum Move {
    Call { client_id: ClientId },
    Dismiss { client_id: ClientId },
    PlaceIfUnheld { client_id: ClientId },
    Vacate { client_id: ClientId },
}

/// Starts the resident loop of one companion.
pub(crate) fn spawn(inner: &Arc<KernelInner>, companion_id: CompanionId) {
    let (orders, inbox) = mpsc::unbounded_channel();
    inner.loops.lock().insert(companion_id.clone(), orders);
    tokio::spawn(
        Resident {
            companion_id,
            inner: Arc::downgrade(inner),
            running: None,
            next: None,
            notes: VecDeque::new(),
            due: None,
        }
        .run(inbox),
    );
}

/// What one companion's loop keeps between orders.
struct Resident {
    companion_id: CompanionId,
    /// The kernel, held weakly so its end ends this loop.
    inner: Weak<KernelInner>,
    /// The turn running now, if any.
    running: Option<Running>,
    /// One interrupting turn waiting for the running one to finish.
    next: Option<TurnPlan>,
    /// Background texts the next turn carries.
    notes: VecDeque<Note>,
    /// How long the inbox is not worth reading yet.
    due: Option<Duration>,
}

/// One turn in flight, with the job that runs it.
struct Running {
    turn_id: TurnId,
    utterance_id: UtteranceId,
    cancel: CancellationToken,
    job: JoinHandle<TurnEnd>,
    /// What the turn was given as input, for a hand-over note.
    input: String,
    local_only: bool,
    /// The inbox rows this turn delivers.
    rows: Vec<Carried>,
    /// The person stopped it.
    stopped: bool,
}

/// One inbox row a turn delivers.
struct Carried {
    id: String,
    attempts: u64,
}

/// One background text waiting for a turn.
struct Note {
    text: String,
    local_only: bool,
}

impl Resident {
    /// Reads one order at a time, and starts the next turn once the previous
    /// job has fully ended.
    async fn run(mut self, mut orders: mpsc::UnboundedReceiver<Order>) {
        loop {
            let order = if let Some(mut running) = self.running.take() {
                let order = tokio::select! {
                    order = orders.recv() => order,
                    joined = &mut running.job => {
                        self.end_turn(running, joined).await;
                        continue;
                    }
                };
                self.running = Some(running);
                order
            } else if self.pump().await {
                continue;
            } else {
                match self.due {
                    Some(wait) => tokio::select! {
                        order = orders.recv() => order,
                        () = tokio::time::sleep(wait) => {
                            self.due = None;
                            continue;
                        }
                    },
                    None => orders.recv().await,
                }
            };
            match order {
                Some(order) => self.handle(order).await,
                None => break,
            }
        }
    }

    /// Applies one order.
    async fn handle(&mut self, order: Order) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        match order {
            Order::Stimulus {
                plan,
                urgency,
                accepted,
            } => self.on_stimulus(&inner, plan, urgency, accepted).await,
            Order::Inbox => {}
            Order::Yield { settled, words } => self.on_yield(settled, words).await,
            Order::Stop(target) => self.stop(&target),
            Order::Move { change, done } => {
                done.send(self.apply_move(&inner, change).await).ok();
            }
            Order::Pause { stopped, resume } => self.pause(stopped, resume).await,
        }
    }

    /// Takes one stimulus the way its urgency says.
    async fn on_stimulus(
        &mut self,
        inner: &Arc<KernelInner>,
        plan: TurnPlan,
        urgency: Urgency,
        accepted: oneshot::Sender<bool>,
    ) {
        let taken = match urgency {
            Urgency::Background => {
                self.push_note(plan.text, plan.local_only);
                true
            }
            Urgency::DropIfBusy if self.busy(inner).await => false,
            // A `Queue` stimulus waits in the SQLite inbox instead.
            Urgency::DropIfBusy | Urgency::Interrupt | Urgency::Queue => {
                // What was already waiting was woken by something other than the
                // person, so it is kept as a note rather than dropped.
                self.keep_waiting();
                self.next = Some(plan);
                self.interrupt();
                true
            }
        };
        accepted.send(taken).ok();
    }

    /// Settles the running turn for the person's words, then takes them.
    ///
    /// The turn is cut off but not stopped by the person: `stopped` stays
    /// false, so queued news is still handed over as it always was. Nothing
    /// here waits on a lock the caller may hold while it waits on this loop, so
    /// a submit, a pause and an erasure can never wait on each other.
    async fn on_yield(&mut self, settled: oneshot::Sender<()>, words: oneshot::Receiver<TurnPlan>) {
        if let Some(mut running) = self.running.take() {
            running.cancel.cancel();
            let joined = (&mut running.job).await;
            self.end_turn(running, joined).await;
        }
        // The reply the person talked over is settled and numbered now, before
        // the sentence that interrupted it is saved.
        settled.send(()).ok();
        let Ok(plan) = words.await else {
            // The words were never saved, or a hook dropped them: go on as if
            // nothing had been said.
            return;
        };
        self.keep_waiting();
        self.next = Some(plan);
    }

    /// Keeps a plan that was waiting for its turn as a note, so a plan another
    /// stimulus woke does not vanish when the person starts talking.
    fn keep_waiting(&mut self) {
        if let Some(waiting) = self.next.take() {
            self.push_note(waiting.text, waiting.local_only);
        }
    }

    /// Stops the running turn, or the turn waiting to answer an utterance.
    fn stop(&mut self, target: &StopTarget) {
        if let Some(running) = self.running.as_mut() {
            let hit = match target {
                StopTarget::Turn(turn_id) => running.turn_id == *turn_id,
                StopTarget::Utterance(utterance_id) => running.utterance_id == *utterance_id,
            };
            if hit {
                running.stopped = true;
                running.cancel.cancel();
            }
        }
        if let (StopTarget::Utterance(utterance_id), Some(plan)) = (target, &self.next)
            && plan.utterance_id == *utterance_id
        {
            self.next = None;
        }
    }

    /// Stops everything for an erasure, answers when stopped, and reads nothing
    /// until it is let go.
    async fn pause(&mut self, stopped: oneshot::Sender<()>, resume: oneshot::Receiver<()>) {
        if let Some(mut running) = self.running.take() {
            running.cancel.cancel();
            let joined = (&mut running.job).await;
            self.end_turn(running, joined).await;
        }
        self.next = None;
        self.notes.clear();
        self.due = None;
        stopped.send(()).ok();
        resume.await.ok();
    }

    /// Moves the companion, then writes the row, so memory and database move in
    /// one order. The state sends the frames the move implies itself.
    async fn apply_move(&mut self, inner: &Arc<KernelInner>, change: Move) -> KernelResult<u64> {
        let companion_id = &self.companion_id;
        let write = match change {
            Move::Call { client_id } => {
                inner.with_state(|state| state.call_companion(&client_id, companion_id))?;
                Some((Some(client_id), false))
            }
            Move::Dismiss { client_id } => {
                inner.with_state(|state| state.dismiss_companion(&client_id, companion_id))?;
                Some((None, true))
            }
            Move::PlaceIfUnheld { client_id } => {
                let placed = inner
                    .with_state(|state| state.place_companion_if_unheld(&client_id, companion_id));
                placed.then_some((Some(client_id), false))
            }
            Move::Vacate { client_id } => {
                let freed =
                    inner.with_state(|state| state.vacate_companion(&client_id, companion_id));
                freed.then_some((None, false))
            }
        };
        if let Some((client_id, dismissed)) = write
            && let Err(error) = inner
                .store
                .set_companion_presence(companion_id, client_id.as_ref(), dismissed, &now_iso8601())
                .await
        {
            tracing::warn!(%error, companion = %self.companion_id, "the companion presence was not saved");
        }
        Ok(inner.with_state(|state| {
            state
                .residency_of(companion_id)
                .map_or(0, |residency| residency.presence_epoch)
        }))
    }

    /// Applies the end of the turn this loop was running: what it left behind
    /// first, then the end itself, in one change of the state.
    async fn end_turn(&mut self, running: Running, joined: Result<TurnEnd, JoinError>) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let end = match joined {
            Ok(end) => end,
            Err(error) => {
                tracing::warn!(%error, companion = %self.companion_id, "the turn broke off");
                // The job never got to close its own record.
                close_record(&inner, &running.turn_id, TurnPhase::Failed, Some(BROKE_OFF)).await;
                TurnEnd {
                    phase: TurnPhase::Failed,
                    failure: Some(TurnFailure {
                        reason: ErrorReason::Internal,
                        retracted_text: None,
                    }),
                    spoke: false,
                }
            }
        };
        if !running.rows.is_empty() {
            self.settle_rows(&inner, &running, &end).await;
        }
        inner.with_state(|state| state.end_turn(&running.turn_id, end.phase, end.failure));
    }

    /// Clears the rows the turn delivered, or holds them for another try.
    async fn settle_rows(&mut self, inner: &Arc<KernelInner>, running: &Running, end: &TurnEnd) {
        if end.phase == TurnPhase::Completed || end.spoke || running.stopped {
            clear_rows(inner, &running.rows).await;
            // Half a report is worse than none: the next turn hands it over.
            let interrupted = running.cancel.is_cancelled() && !running.stopped;
            if end.spoke && end.phase != TurnPhase::Completed && interrupted {
                let note = format!(
                    "（直前の知らせは途中で利用者が話し始めたため、最後まで伝えられていません：{}）",
                    running.input
                );
                self.push_note(note, running.local_only);
            }
        } else {
            hold_rows(inner, &running.rows).await;
        }
    }

    /// Starts the turn that should run now, if one is waiting. Answers whether
    /// it started one.
    async fn pump(&mut self) -> bool {
        let Some(inner) = self.inner.upgrade() else {
            return false;
        };
        if let Some(plan) = self.next.take() {
            self.begin(&inner, plan, Vec::new());
            return true;
        }
        if self.on_presence(&inner).is_none() {
            self.due = None;
            return false;
        }
        match self.due_turn(&inner).await {
            Some((plan, rows)) => {
                self.begin(&inner, plan, rows);
                true
            }
            None => false,
        }
    }

    /// Starts one turn as a cancellable job, and owns it from then on.
    fn begin(&mut self, inner: &Arc<KernelInner>, mut plan: TurnPlan, rows: Vec<Carried>) {
        plan.notes = self.take_notes(plan.local_only);
        let turn_id = TurnId::new_uuid();
        let cancel = CancellationToken::new();
        let input = plan.text.clone();
        let local_only = plan.local_only;
        let utterance_id = plan.utterance_id.clone();
        // Only a turn that answers the person's own words names their utterance
        // and their device; a turn something else woke carries neither. The
        // words are counted, never held here: the job must be their last owner,
        // or a failure cannot take them back.
        let (origin_utterance_id, origin_client_id) = if plan.said.is_some() {
            (Some(utterance_id.clone()), Some(plan.client_id.clone()))
        } else {
            (None, None)
        };
        inner.with_state(|state| {
            state.begin_turn(RunningTurn {
                state: ActiveTurnState {
                    companion_id: self.companion_id.clone(),
                    turn_id: turn_id.clone(),
                    origin_utterance_id,
                    phase: TurnPhase::Thinking,
                    buffered_text: String::new(),
                },
                origin_client_id,
            })
        });
        self.running = Some(Running {
            turn_id: turn_id.clone(),
            utterance_id,
            cancel: cancel.clone(),
            job: tokio::spawn(run_turn(inner.clone(), plan, turn_id, cancel)),
            input,
            local_only,
            rows,
            stopped: false,
        });
    }

    /// The turn the inbox has ready, with the rows it carries.
    async fn due_turn(&mut self, inner: &Arc<KernelInner>) -> Option<(TurnPlan, Vec<Carried>)> {
        let now = Timestamp::now();
        let rows = match inner.store.list_inbox(&self.companion_id).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, companion = %self.companion_id, "the inbox could not be read");
                return None;
            }
        };
        let ready = self.read_rows(inner, rows, now).await;
        let first = ready.first()?;
        let local_only = first.1.local_only;
        let client_id = first
            .1
            .source_client_id
            .clone()
            .or_else(|| self.on_presence(inner))?;
        let mut input = String::new();
        let mut blob_ids = Vec::new();
        let mut carried = Vec::new();
        let mut redelivery = true;
        let mut cause = None;
        for (row, stimulus) in ready {
            if stimulus.local_only != local_only {
                continue;
            }
            let minutes = row
                .created_at
                .parse::<Timestamp>()
                .map_or(0, |created| now.duration_since(created).as_mins().max(0));
            input.push_str(&stimulus_text(&stimulus, Some(minutes)));
            blob_ids.extend(stimulus.blob_ids.iter().cloned());
            redelivery &= row.attempts > 0;
            cause.get_or_insert_with(|| {
                (
                    stimulus_kind_name(stimulus.kind).to_owned(),
                    stimulus_label(&stimulus),
                )
            });
            carried.push(Carried {
                id: row.id,
                attempts: row.attempts,
            });
        }
        let (cause_kind, cause_label) = cause.unwrap_or_default();
        Some((
            TurnPlan {
                companion_id: self.companion_id.clone(),
                client_id,
                utterance_id: UtteranceId::new_uuid(),
                said: None,
                text: input,
                blob_ids,
                local_only,
                cause_kind,
                cause_label,
                notes: Vec::new(),
                redelivery,
            },
            carried,
        ))
    }

    /// The rows one turn may deliver now, dropping the ones it never can and
    /// keeping how long the others still wait.
    async fn read_rows(
        &mut self,
        inner: &Arc<KernelInner>,
        rows: Vec<InboxRecord>,
        now: Timestamp,
    ) -> Vec<(InboxRecord, Stimulus)> {
        let mut ready = Vec::new();
        let mut earliest = None;
        for row in rows {
            let expired = row
                .ttl_at
                .as_deref()
                .is_some_and(|at| at.parse::<Timestamp>().is_ok_and(|at| at <= now));
            let news = if expired { None } else { read_news(&row) };
            let Some(stimulus) = news else {
                if let Err(error) = inner.store.delete_inbox_item(&row.id).await {
                    tracing::warn!(%error, row = %row.id, "an inbox row was not dropped");
                }
                continue;
            };
            match row
                .next_attempt_at
                .as_deref()
                .and_then(|at| at.parse::<Timestamp>().ok())
                .filter(|at| *at > now)
            {
                Some(at) => {
                    let wait = at.duration_since(now);
                    earliest = Some(earliest.map_or(wait, |best: SignedDuration| best.min(wait)));
                }
                None => ready.push((row, stimulus)),
            }
        }
        self.due = earliest
            .map(SignedDuration::unsigned_abs)
            .filter(|wait| !wait.is_zero());
        ready
    }

    /// The device the companion is on now, when anything holds it.
    fn on_presence(&self, inner: &Arc<KernelInner>) -> Option<ClientId> {
        inner.with_state(|state| {
            state
                .presence_of(&self.companion_id)
                .map(|presence| presence.client_id.clone())
        })
    }

    /// Whether a turn or a waiting stimulus already holds the companion.
    async fn busy(&self, inner: &Arc<KernelInner>) -> bool {
        if self.running.is_some() || self.next.is_some() {
            return true;
        }
        match inner.store.list_inbox(&self.companion_id).await {
            Ok(rows) => !rows.is_empty(),
            Err(error) => {
                tracing::warn!(%error, companion = %self.companion_id, "the inbox could not be read");
                true
            }
        }
    }

    /// Keeps one background text for the next turn.
    fn push_note(&mut self, text: String, local_only: bool) {
        if self.notes.len() == MAX_NOTES {
            self.notes.pop_front();
        }
        self.notes.push_back(Note { text, local_only });
    }

    /// Takes the notes this turn may carry, leaving the rest behind.
    fn take_notes(&mut self, local_only: bool) -> Vec<String> {
        let mut kept = VecDeque::new();
        let mut taken = Vec::new();
        for note in self.notes.drain(..) {
            if note.local_only && !local_only {
                kept.push_back(note);
            } else {
                taken.push(note.text);
            }
        }
        self.notes = kept;
        taken
    }

    /// Drops the running turn, so the waiting one answers both.
    fn interrupt(&mut self) {
        if let Some(running) = &mut self.running {
            running.cancel.cancel();
        }
    }
}

/// Drops the rows one turn delivered.
async fn clear_rows(inner: &Arc<KernelInner>, rows: &[Carried]) {
    for row in rows {
        if let Err(error) = inner.store.delete_inbox_item(&row.id).await {
            tracing::warn!(%error, "the delivered news was not cleared from the inbox");
        }
    }
}

/// Holds the rows of a turn that never started back for another try.
async fn hold_rows(inner: &Arc<KernelInner>, rows: &[Carried]) {
    let now = Timestamp::now();
    for row in rows {
        let wait = SignedDuration::from_secs(backoff_secs(row.attempts));
        let at = (now + wait).to_string();
        if let Err(error) = inner.store.defer_inbox_item(&row.id, &at).await {
            tracing::warn!(%error, "the news was not held back for another try");
        }
    }
}

/// The stimulus one stored row carries, when it can be read at all. What could
/// not be read came from a device, so it is never logged.
fn read_news(row: &InboxRecord) -> Option<Stimulus> {
    match serde_json::from_str::<Stimulus>(&row.payload_json) {
        Ok(news) => Some(news),
        Err(_) => {
            tracing::warn!(row = %row.id, "an inbox row could not be read");
            None
        }
    }
}

/// How long a kept row waits before its next attempt.
fn backoff_secs(attempts: u64) -> i64 {
    (BACKOFF_SECS << attempts.min(6)).min(MAX_BACKOFF_SECS)
}
