#![forbid(unsafe_code)]

//! The `call_id` idempotency and unfinished-call tracker a `Node`
//! implementation keeps, per `docs/api.md` section 3-7.
//!
//! Two conventions protect a node from double execution:
//!
//! 1. The same `call_id` is executed only once. [`CallTracker`] remembers
//!    every call that is running or completed within [`CALL_RETENTION`]
//!    (300 seconds); a re-sent `call_id` answers [`CallAction::AlreadyRunning`]
//!    or [`CallAction::Replay`] with the saved result instead of executing
//!    again.
//! 2. A result that could not be delivered is kept for [`CALL_RETENTION`]
//!    after completion, listed in `hello.node.unfinished` on reconnect
//!    ([`CallTracker::unfinished`]) and re-sent right after
//!    ([`CallTracker::pending_results`]).
//!
//! The tracker is pure and in-memory: the caller supplies `now`, so tests
//! and embedded nodes decide the clock.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ene_domain::id::CallId;
use ene_protocol::control::{
    ClientControlMessage, NodeCallOutcome, NodeToolResult, UnfinishedCall, UnfinishedCallState,
};

/// How long a `call_id` is remembered and an undelivered result is kept:
/// 300 seconds, comfortably beyond the 25 s disconnect detection plus the
/// 30 s reconnect grace (`docs/api.md` sections 3-3 and 3-7).
pub const CALL_RETENTION: Duration = Duration::from_secs(300);

/// The payload of one `node.result` frame, kept whole so a saved result can
/// be re-sent as-is after a reconnect.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeResultPayload {
    /// The call this result answers.
    pub call_id: CallId,
    /// How the call ended.
    pub outcome: NodeCallOutcome,
    /// The MCP-compatible result the tool produced.
    pub result: NodeToolResult,
}

impl NodeResultPayload {
    /// The `node.result` control message carrying this payload.
    pub fn into_message(self) -> ClientControlMessage {
        ClientControlMessage::NodeResult {
            call_id: self.call_id,
            outcome: self.outcome,
            result: self.result,
        }
    }
}

/// What a node should do when a `node.invoke` arrives, per [`CallTracker::begin`].
#[derive(Clone, Debug, PartialEq)]
pub enum CallAction {
    /// No record of this `call_id`: execute the tool now.
    Execute,
    /// The call is already running: do not execute it again.
    AlreadyRunning,
    /// The call already completed: answer with the saved result instead of
    /// executing again.
    Replay(NodeResultPayload),
}

/// Where one remembered call stands.
#[derive(Clone, Debug)]
enum CallState {
    Running {
        started: Instant,
    },
    Completed {
        result: NodeResultPayload,
        completed: Instant,
        delivered: bool,
    },
}

impl CallState {
    /// The moment this entry's retention window started.
    fn since(&self) -> Instant {
        match self {
            Self::Running { started } => *started,
            Self::Completed { completed, .. } => *completed,
        }
    }

    /// Whether `now` still falls inside the entry's retention window.
    fn is_fresh(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since()) <= CALL_RETENTION
    }
}

/// The in-memory `call_id` idempotency and unfinished-call tracker.
#[derive(Debug, Default)]
pub struct CallTracker {
    calls: HashMap<CallId, CallState>,
}

impl CallTracker {
    /// An empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an incoming `node.invoke` and says what to do with it.
    ///
    /// A `call_id` last seen more than [`CALL_RETENTION`] ago counts as
    /// forgotten and executes again.
    pub fn begin(&mut self, call_id: CallId, now: Instant) -> CallAction {
        match self.calls.get(&call_id) {
            Some(state) if state.is_fresh(now) => match state {
                CallState::Running { .. } => CallAction::AlreadyRunning,
                CallState::Completed { result, .. } => CallAction::Replay(result.clone()),
            },
            _ => {
                self.calls
                    .insert(call_id, CallState::Running { started: now });
                CallAction::Execute
            }
        }
    }

    /// Records a finished call and its result, ready to be delivered.
    pub fn complete(&mut self, result: NodeResultPayload, now: Instant) {
        self.calls.insert(
            result.call_id.clone(),
            CallState::Completed {
                result,
                completed: now,
                delivered: false,
            },
        );
    }

    /// Marks a result as delivered to the host, so it is neither listed as
    /// unfinished nor re-sent after a reconnect.
    pub fn ack_delivered(&mut self, call_id: &CallId) {
        if let Some(CallState::Completed { delivered, .. }) = self.calls.get_mut(call_id) {
            *delivered = true;
        }
    }

    /// Forgets a call the host cancelled: the node stops it and sends no
    /// result, so it must not appear in `unfinished` either.
    pub fn cancel(&mut self, call_id: &CallId) {
        self.calls.remove(call_id);
    }

    /// The calls to declare in `hello.node.unfinished` on reconnect: every
    /// fresh call still running, and every fresh completed call whose result
    /// was not delivered yet. Sorted by `call_id` for a stable declaration.
    pub fn unfinished(&self, now: Instant) -> Vec<UnfinishedCall> {
        let mut calls: Vec<UnfinishedCall> = self
            .calls
            .iter()
            .filter(|(_, state)| state.is_fresh(now))
            .filter_map(|(call_id, state)| match state {
                CallState::Running { .. } => Some(UnfinishedCall {
                    call_id: call_id.clone(),
                    state: UnfinishedCallState::Running,
                }),
                CallState::Completed { delivered, .. } if !delivered => Some(UnfinishedCall {
                    call_id: call_id.clone(),
                    state: UnfinishedCallState::Completed,
                }),
                CallState::Completed { .. } => None,
            })
            .collect();
        calls.sort_by(|a, b| a.call_id.cmp(&b.call_id));
        calls
    }

    /// The results to re-send immediately after a reconnect: every fresh
    /// completed call whose result was not delivered yet. Sorted by `call_id`.
    pub fn pending_results(&self, now: Instant) -> Vec<NodeResultPayload> {
        let mut results: Vec<NodeResultPayload> = self
            .calls
            .iter()
            .filter(|(_, state)| state.is_fresh(now))
            .filter_map(|(_, state)| match state {
                CallState::Completed {
                    result, delivered, ..
                } if !delivered => Some(result.clone()),
                _ => None,
            })
            .collect();
        results.sort_by(|a, b| a.call_id.cmp(&b.call_id));
        results
    }

    /// Drops every entry whose retention window has passed.
    pub fn prune(&mut self, now: Instant) {
        self.calls.retain(|_, state| state.is_fresh(now));
    }
}
