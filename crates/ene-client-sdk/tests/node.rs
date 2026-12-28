#![forbid(unsafe_code)]

//! Behavior tests for [`CallTracker`]: `call_id` idempotency, the 300-second
//! retention window, the `unfinished` declaration and the reconnect replay.

use std::time::{Duration, Instant};

use ene_client_sdk::node::{CALL_RETENTION, CallAction, CallTracker, NodeResultPayload};
use ene_domain::id::CallId;
use ene_protocol::control::{NodeCallOutcome, NodeToolOutput, UnfinishedCall, UnfinishedCallState};

fn result(call_id: &str, text: &str) -> NodeResultPayload {
    NodeResultPayload {
        call_id: CallId::from(call_id),
        outcome: NodeCallOutcome::Completed,
        output: NodeToolOutput {
            text: text.to_owned(),
            is_error: false,
            blob_ids: Vec::new(),
        },
    }
}

#[test]
fn the_same_call_id_never_executes_twice() {
    let now = Instant::now();
    let mut tracker = CallTracker::new();

    assert_eq!(
        tracker.begin(CallId::from("call_1"), now),
        CallAction::Execute
    );
    assert_eq!(
        tracker.begin(CallId::from("call_1"), now + Duration::from_secs(1)),
        CallAction::AlreadyRunning
    );

    tracker.complete(result("call_1", "done"), now + Duration::from_secs(2));
    assert_eq!(
        tracker.begin(CallId::from("call_1"), now + Duration::from_secs(3)),
        CallAction::Replay(result("call_1", "done"))
    );

    // A different call id is unaffected.
    assert_eq!(
        tracker.begin(CallId::from("call_2"), now + Duration::from_secs(3)),
        CallAction::Execute
    );
}

#[test]
fn calls_expire_after_300_seconds() {
    let now = Instant::now();
    let mut tracker = CallTracker::new();
    assert_eq!(CALL_RETENTION, Duration::from_secs(300));

    tracker.begin(CallId::from("call_1"), now);
    tracker.complete(result("call_1", "done"), now);

    // Still inside the window: the saved result replays.
    let inside = now + CALL_RETENTION;
    assert_eq!(
        tracker.begin(CallId::from("call_1"), inside),
        CallAction::Replay(result("call_1", "done"))
    );
    assert_eq!(
        tracker.pending_results(inside),
        vec![result("call_1", "done")]
    );

    // Past the window the old entry no longer counts for anything.
    let outside = now + CALL_RETENTION + Duration::from_secs(1);
    assert_eq!(tracker.pending_results(outside), Vec::new());
    assert_eq!(tracker.unfinished(outside), Vec::new());

    // A re-sent invoke past the window executes again, and the new run is
    // tracked from `outside`.
    assert_eq!(
        tracker.begin(CallId::from("call_1"), outside),
        CallAction::Execute
    );
    assert_eq!(
        tracker.unfinished(outside),
        vec![UnfinishedCall {
            call_id: CallId::from("call_1"),
            state: UnfinishedCallState::Running,
        }]
    );

    tracker.prune(outside);
    assert_eq!(
        tracker.begin(CallId::from("call_1"), outside),
        CallAction::AlreadyRunning,
        "the re-executed call is tracked again from `outside`"
    );
}

#[test]
fn unfinished_lists_running_and_undelivered_calls() {
    let now = Instant::now();
    let mut tracker = CallTracker::new();
    tracker.begin(CallId::from("call_running"), now);
    tracker.begin(CallId::from("call_done"), now);
    tracker.complete(result("call_done", "done"), now);
    tracker.begin(CallId::from("call_acked"), now);
    tracker.complete(result("call_acked", "done"), now);
    tracker.ack_delivered(&CallId::from("call_acked"));

    assert_eq!(
        tracker.unfinished(now),
        vec![
            UnfinishedCall {
                call_id: CallId::from("call_done"),
                state: UnfinishedCallState::Completed,
            },
            UnfinishedCall {
                call_id: CallId::from("call_running"),
                state: UnfinishedCallState::Running,
            },
        ],
        "sorted by call_id; the delivered call drops out"
    );
}

#[test]
fn reconnect_replays_only_undelivered_results() {
    let now = Instant::now();
    let mut tracker = CallTracker::new();
    tracker.begin(CallId::from("call_1"), now);
    tracker.complete(result("call_1", "first"), now);
    tracker.begin(CallId::from("call_2"), now);
    tracker.complete(result("call_2", "second"), now);
    tracker.ack_delivered(&CallId::from("call_1"));

    // Right after the reconnect, before anything new arrives.
    assert_eq!(
        tracker.pending_results(now + Duration::from_secs(5)),
        vec![result("call_2", "second")],
        "the acknowledged result is not re-sent"
    );

    // Once the replayed result is delivered, nothing is pending anymore.
    tracker.ack_delivered(&CallId::from("call_2"));
    assert_eq!(
        tracker.pending_results(now + Duration::from_secs(6)),
        Vec::new()
    );
    assert_eq!(tracker.unfinished(now + Duration::from_secs(6)), Vec::new());
}

#[test]
fn cancel_forgets_the_call() {
    let now = Instant::now();
    let mut tracker = CallTracker::new();
    tracker.begin(CallId::from("call_1"), now);
    tracker.cancel(&CallId::from("call_1"));

    assert_eq!(tracker.unfinished(now), Vec::new());
    assert_eq!(tracker.pending_results(now), Vec::new());
    assert_eq!(
        tracker.begin(CallId::from("call_1"), now),
        CallAction::Execute,
        "a cancelled call sends no result and is not remembered"
    );
}

#[test]
fn a_saved_result_converts_back_into_the_wire_message() {
    let payload = result("call_1", "done");
    let ene_protocol::control::ClientControlMessage::NodeResult {
        call_id,
        outcome,
        output,
    } = payload.into_message()
    else {
        panic!("expected a node.result message");
    };
    assert_eq!(call_id, CallId::from("call_1"));
    assert_eq!(outcome, NodeCallOutcome::Completed);
    assert_eq!(output.text, "done");
}
