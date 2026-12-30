//! One resident loop per companion: the only owner of its running turn, the
//! stimuli it waits on and where it lives.
//!
//! The loop never awaits a model or the network. A turn runs in a cancellable
//! job, and the loop keeps reading orders while it runs, so a stop, a call or
//! an erasure still arrives in the middle of a reply. The job fixes how the turn
//! ended; the loop tells the clients, once it has done everything that end
//! implies, so a client that sees an end never finds work the turn left behind.

use crate::{
    KernelInner,
    dialogue::{TurnEnd, TurnPlan, close_record, run_turn},
    gesture_only, idle,
    plugins::OnStimulusOutcome,
    state::RunningTurn,
    stimulus_kind_name, stimulus_label, stimulus_text,
};
use ene_domain::{
    id::{ClientId, CompanionId, TurnId, UtteranceId},
    safety::{Stimulus, StimulusKind},
    types::{ErrorReason, Urgency},
};
use ene_plugin_abi::descriptor::HookEvent;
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
            quiet_since: tokio::time::Instant::now(),
            idle_job: None,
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
    /// When the companion last had anything to say: the idle moment is counted
    /// from here.
    quiet_since: tokio::time::Instant,
    /// The hooks judging an idle moment, while they run in their own job.
    idle_job: Option<IdleJob>,
}

/// One idle moment being judged by the hooks, in a job of its own.
///
/// A hook may call a model, so it is never awaited by the loop itself: the
/// person's own message must not wait for it.
struct IdleJob {
    /// The moment the idle moment was raised. An answer that comes back after
    /// the companion spoke again belongs to a quiet that is already over.
    raised_at: tokio::time::Instant,
    /// Stops the chain when a turn starts, when an erasure pauses the loop, and
    /// when the loop ends.
    cancel: CancellationToken,
    job: JoinHandle<Option<Stimulus>>,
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
                let due = self.due;
                let idle = self.idle_at();
                match self.wait(&mut orders, due, idle).await {
                    Waited::Order(order) => order,
                    Waited::Rows => {
                        self.due = None;
                        continue;
                    }
                    Waited::IdleDue => {
                        self.on_idle().await;
                        continue;
                    }
                    Waited::IdleJudged(stimulus) => {
                        self.on_idle_judged(stimulus).await;
                        continue;
                    }
                }
            };
            match order {
                Some(order) => self.handle(order).await,
                None => break,
            }
        }
        // Nothing is left to judge an idle moment once the loop is gone.
        self.cancel_idle_job();
    }

    /// Waits for whichever comes first: an order, the next inbox retry, the next
    /// idle moment, or the hooks' answer about one.
    async fn wait(
        &mut self,
        orders: &mut mpsc::UnboundedReceiver<Order>,
        due: Option<Duration>,
        idle: tokio::time::Instant,
    ) -> Waited {
        let judged = self.idle_job.as_mut().map(|job| &mut job.job);
        tokio::select! {
            order = orders.recv() => Waited::Order(order),
            () = tokio::time::sleep_until(idle) => Waited::IdleDue,
            () = wait_for(due) => Waited::Rows,
            stimulus = judged_answer(judged) => Waited::IdleJudged(stimulus),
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
        self.cancel_idle_job();
        stopped.send(()).ok();
        resume.await.ok();
    }

    /// Applies the end of the turn this loop was running: what it left behind
    /// first, then the end itself, in one change of the state.
    async fn end_turn(&mut self, running: Running, joined: Result<TurnEnd, JoinError>) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        // A turn that has just ended is the last thing the companion said.
        self.quiet_since = tokio::time::Instant::now();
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

    /// The moment the companion becomes worth an idle word, counted from the last
    /// thing it had to say.
    fn idle_at(&self) -> tokio::time::Instant {
        match self.inner.upgrade() {
            Some(inner) => self.quiet_since + inner.idle_period(),
            // The kernel is gone, so this loop ends with the next order.
            None => tokio::time::Instant::now() + idle::PERIOD,
        }
    }

    /// Offers the companion an idle moment, when there is anyone to judge it.
    ///
    /// The clock starts again whether or not anything is said, because nothing
    /// else limits how often the host would ask
    /// ([core-concepts](docs/design/core-concepts.md) 3). The hooks judge it in
    /// a job of their own: a slow one must not hold the loop that answers the
    /// person.
    async fn on_idle(&mut self) {
        let quiet_for = self.quiet_since.elapsed();
        self.quiet_since = tokio::time::Instant::now();
        let raised_at = self.quiet_since;
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        // A turn in flight, or a stimulus already waiting, is the companion
        // being busy rather than quiet; an idle moment still being judged is
        // not asked about twice.
        if self.running.is_some() || self.next.is_some() || self.idle_job.is_some() {
            return;
        }
        if self.on_presence(&inner).is_none() {
            return;
        }
        if inner.is_quiet(&self.companion_id).await {
            return;
        }
        // Nobody would keep the companion from talking into every idle moment,
        // so without a hook that judges `time.idle` it does not speak up.
        if !inner
            .plugins
            .subscribes_to(HookEvent::OnStimulus, StimulusKind::TimeIdle)
        {
            return;
        }
        let cancel = CancellationToken::new();
        let stimulus = idle::stimulus(&self.companion_id, quiet_for);
        let job = tokio::spawn(idle_chain(inner, stimulus, cancel.clone()));
        self.idle_job = Some(IdleJob {
            raised_at,
            cancel,
            job,
        });
    }

    /// Applies what the hooks answered about one idle moment.
    ///
    /// An answer belongs to the quiet it was asked about: once the companion has
    /// spoken, another stimulus is waiting, or the person asked for silence, the
    /// moment is over and nothing is said.
    async fn on_idle_judged(&mut self, stimulus: Option<Stimulus>) {
        let Some(judged) = self.idle_job.take() else {
            return;
        };
        let Some(stimulus) = stimulus else {
            return;
        };
        let spoken_since = self.quiet_since != judged.raised_at;
        if spoken_since || self.running.is_some() || self.next.is_some() {
            return;
        }
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if inner.is_quiet(&self.companion_id).await {
            return;
        }
        let Some(client_id) = self.on_presence(&inner) else {
            return;
        };
        self.keep_waiting();
        self.next = Some(plan_for(&self.companion_id, client_id, &stimulus));
    }

    /// Stops the hooks judging an idle moment, if any still are.
    fn cancel_idle_job(&mut self) {
        if let Some(judged) = self.idle_job.take() {
            judged.cancel.cancel();
        }
    }

    /// Starts one turn as a cancellable job, and owns it from then on.
    fn begin(&mut self, inner: &Arc<KernelInner>, mut plan: TurnPlan, rows: Vec<Carried>) {
        // A turn is the companion saying something, so the idle count starts
        // over and any idle moment still being judged is over.
        self.quiet_since = tokio::time::Instant::now();
        self.cancel_idle_job();
        // A turn that shows only a gesture says nothing, so it leaves the
        // background notes to the next turn that speaks.
        if !plan.gesture_only {
            plan.notes = self.take_notes(plan.local_only);
        }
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
        // A turn shows only a gesture when every row it carries asked for one:
        // news that is not a gesture still has to be told.
        let mut gesture = true;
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
            // The flag a hook set before the news was queued still asks for a
            // gesture with no words.
            gesture &= gesture_only(&stimulus);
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
                gesture_only: gesture,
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

/// What one companion's loop was waiting for when something arrived.
enum Waited {
    /// The person, a device or a plugin sent an order.
    Order(Option<Order>),
    /// The inbox is worth reading again.
    Rows,
    /// The companion has heard nothing for the whole period.
    IdleDue,
    /// The hooks answered about an idle moment, or it was stopped.
    IdleJudged(Option<Stimulus>),
}

/// The hooks' answer about one idle moment, or a wait that never ends while no
/// idle moment is being judged.
async fn judged_answer(job: Option<&mut JoinHandle<Option<Stimulus>>>) -> Option<Stimulus> {
    match job {
        Some(job) => job.await.ok().flatten(),
        None => std::future::pending().await,
    }
}

/// Runs the hook chain that judges one idle moment, and answers the stimulus it
/// may be said as.
async fn idle_chain(
    inner: Arc<KernelInner>,
    mut stimulus: Stimulus,
    cancel: CancellationToken,
) -> Option<Stimulus> {
    match inner
        .plugins
        .run_on_stimulus_strictly(&mut stimulus, &cancel)
        .await
    {
        OnStimulusOutcome::Continue => Some(stimulus),
        OnStimulusOutcome::Drop => None,
    }
}

/// The plan one stimulus the loop raises itself hands to a turn.
fn plan_for(companion_id: &CompanionId, client_id: ClientId, stimulus: &Stimulus) -> TurnPlan {
    TurnPlan {
        companion_id: companion_id.clone(),
        client_id,
        utterance_id: UtteranceId::new_uuid(),
        said: None,
        text: stimulus_text(stimulus, None),
        blob_ids: stimulus.blob_ids.clone(),
        local_only: stimulus.local_only,
        gesture_only: gesture_only(stimulus),
        cause_kind: stimulus_kind_name(stimulus.kind).to_owned(),
        cause_label: stimulus_label(stimulus),
        notes: Vec::new(),
        redelivery: false,
    }
}

/// Waits for one inbox retry, or for ever when there is none to wait for, so
/// the other waits of the loop decide alone.
async fn wait_for(due: Option<Duration>) {
    match due {
        Some(due) => tokio::time::sleep(due).await,
        None => std::future::pending().await,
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
