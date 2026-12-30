//! Decision Model triage: outcomes, the `local_only` invariant, the images that
//! travel with the call, the single retry without them and the advisory
//! fallback, both through `run_triage` directly and through the plugin's
//! `on_stimulus` hook.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    ModelBehavior, StubContext, initialized_plugin, language_response, request_blob_ids,
    request_images, run_hook, stimulus,
};
use ene_domain::id::CompanionId;
use ene_domain::safety::StimulusKind;
use ene_domain::types::ModelPriority;
use ene_plugin_abi::hooks::OnStimulusOutput;
use ene_plugin_abi::host::HostContext;
use ene_plugin_abi::model::Effort;
use ene_plugin_perception::{TriageOutcome, run_triage};
use jiff::Timestamp;
use serde_json::json;

fn ts(text: &str) -> Timestamp {
    match text.parse() {
        Ok(timestamp) => timestamp,
        Err(error) => panic!("bad timestamp {text}: {error}"),
    }
}

fn noon() -> Timestamp {
    ts("2026-01-15T12:00:00Z")
}

fn dyn_context(context: &Arc<StubContext>) -> Arc<dyn HostContext> {
    context.clone()
}

fn continue_answer() -> ModelBehavior {
    ModelBehavior::Answer("{\"action\":\"continue\"}".to_owned())
}

fn summarize_answer() -> ModelBehavior {
    ModelBehavior::Answer("{\"action\":\"summarize\",\"summary\":\"brief gist\"}".to_owned())
}

#[tokio::test]
async fn a_drop_answer_drops_the_stimulus() {
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Answer("{\"action\":\"drop\"}".to_owned()),
    );
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::PresenceObservation, "screen text"),
        "screen text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Drop);
}

#[tokio::test]
async fn a_summarize_answer_carries_the_summary() {
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Answer(
            "{\"action\":\"summarize\",\"summary\":\"a window opened\"}".to_owned(),
        ),
    );
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::NodeEvent, "long raw text"),
        "long raw text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(
        outcome,
        TriageOutcome::Summarize {
            summary: "a window opened".to_owned()
        }
    );
}

#[tokio::test]
async fn a_fenced_json_answer_still_parses() {
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Answer("```json\n{\"action\":\"drop\"}\n```".to_owned()),
    );
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::NodeEvent, "text"),
        "text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Drop);
}

#[tokio::test]
async fn continue_and_unparseable_answers_map_to_their_outcomes() {
    let context = StubContext::new("UTC", continue_answer());
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::NodeEvent, "text"),
        "text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Continue);

    context.set_behavior(ModelBehavior::Answer("not json at all".to_owned()));
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::NodeEvent, "text"),
        "text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Unavailable);

    context.set_behavior(ModelBehavior::Answer("{\"action\":\"explode\"}".to_owned()));
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::NodeEvent, "text"),
        "text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Unavailable);
}

#[tokio::test]
async fn a_failing_model_is_the_advisory_fallback() {
    let context = StubContext::new("UTC", ModelBehavior::Fail("no model assigned".to_owned()));
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::NodeEvent, "text"),
        "text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Unavailable);
}

#[tokio::test]
async fn a_slow_model_times_out_into_the_fallback() {
    let context = StubContext::new("UTC", ModelBehavior::Pending);
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::NodeEvent, "text"),
        "text",
        Duration::from_millis(50),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Unavailable);
}

#[tokio::test]
async fn the_request_forwards_local_only_the_companion_and_the_triage_slot() {
    let context = StubContext::new("UTC", continue_answer());
    let mut local = stimulus(StimulusKind::PresenceObservation, "screen text");
    local.local_only = true;
    let outcome = run_triage(
        &dyn_context(&context),
        &local,
        "screen text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Continue);

    let requests = context.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.model, "attention.triage");
    assert!(
        request.local_only,
        "a local-only observation never leaves the host"
    );
    assert_eq!(request.priority, ModelPriority::Background);
    assert_eq!(request.reasoning, Some(Effort::Low));
    assert_eq!(
        request.companion_id,
        Some(CompanionId::from("ene")),
        "the companion's own triage assignment applies"
    );

    // A stimulus that is not local-only asks for no local-only handling.
    let context = StubContext::new("UTC", continue_answer());
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::PresenceObservation, "screen text"),
        "screen text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Continue);
    assert!(!context.requests()[0].local_only);
}

#[tokio::test]
async fn the_request_carries_the_stimulus_images_as_its_blobs() {
    let context = StubContext::new("UTC", continue_answer());
    let observation = stimulus(StimulusKind::PresenceObservation, "screen text");
    let blobs = observation.blob_ids.clone();
    assert_eq!(blobs.len(), 1, "the fixture attaches one blob");

    run_triage(
        &dyn_context(&context),
        &observation,
        "screen text",
        Duration::from_secs(1),
    )
    .await;

    let requests = context.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(request_images(&requests[0]), 1);
    assert_eq!(request_blob_ids(&requests[0]), blobs);
}

#[tokio::test]
async fn a_call_that_fails_with_images_is_retried_once_without_them() {
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Script(vec![
            ModelBehavior::Fail("this model cannot read images".to_owned()),
            continue_answer(),
        ]),
    );
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::PresenceObservation, "screen text"),
        "screen text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Continue);

    let requests = context.requests();
    assert_eq!(requests.len(), 2, "one retry, and only one");
    assert_eq!(request_images(&requests[0]), 1);
    assert_eq!(
        request_images(&requests[1]),
        0,
        "the retry asks about the text alone"
    );
    assert_eq!(
        requests[1].local_only, requests[0].local_only,
        "the retry keeps the local-only flag"
    );
}

#[tokio::test]
async fn a_stimulus_without_images_is_not_retried() {
    let context = StubContext::new("UTC", ModelBehavior::Fail("no model".to_owned()));
    let mut plain = stimulus(StimulusKind::NodeEvent, "text");
    plain.blob_ids.clear();
    let outcome = run_triage(
        &dyn_context(&context),
        &plain,
        "text",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Unavailable);
    assert_eq!(
        context.requests().len(),
        1,
        "there was nothing to leave out"
    );
}

#[tokio::test]
async fn a_retry_that_never_answers_still_times_out_into_the_fallback() {
    // The whole pair shares the caller's one bound, so a retry that hangs is
    // bounded too: with a bound per attempt this test would wait forever.
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Script(vec![
            ModelBehavior::Fail("no images for this model".to_owned()),
            ModelBehavior::Pending,
        ]),
    );
    let outcome = run_triage(
        &dyn_context(&context),
        &stimulus(StimulusKind::PresenceObservation, "screen text"),
        "screen text",
        Duration::from_millis(50),
    )
    .await;
    assert_eq!(outcome, TriageOutcome::Unavailable);
    assert_eq!(context.requests().len(), 2);
}

#[tokio::test]
async fn the_hook_drops_on_a_drop_answer() {
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Answer("{\"action\":\"drop\"}".to_owned()),
    );
    let plugin = initialized_plugin(context, json!({}), noon()).await;
    let output = run_hook(
        &plugin,
        stimulus(StimulusKind::PresenceObservation, "noise"),
    )
    .await;
    assert_eq!(output, OnStimulusOutput::Drop);
}

#[tokio::test]
async fn the_hook_summarizes_and_drops_blobs_only_when_local_only() {
    // Local-only: the summary travels on, the raw blobs do not.
    let context = StubContext::new("UTC", summarize_answer());
    let plugin = initialized_plugin(context.clone(), json!({}), noon()).await;
    let mut local = stimulus(StimulusKind::PresenceObservation, "raw screen text");
    local.local_only = true;
    let output = run_hook(&plugin, local).await;
    let OnStimulusOutput::Mutate { patch } = output else {
        panic!("expected a mutation, got {output:?}");
    };
    assert_eq!(patch.text.as_deref(), Some("brief gist"));
    assert!(patch.drop_blobs, "local-only raw blobs stop traveling");
    assert!(context.requests()[0].local_only);

    // Not local-only: the summary travels on and the blobs stay.
    let context = StubContext::new("UTC", summarize_answer());
    let plugin = initialized_plugin(context, json!({}), noon()).await;
    let output = run_hook(
        &plugin,
        stimulus(StimulusKind::PresenceObservation, "raw text"),
    )
    .await;
    let OnStimulusOutput::Mutate { patch } = output else {
        panic!("expected a mutation, got {output:?}");
    };
    assert_eq!(patch.text.as_deref(), Some("brief gist"));
    assert!(!patch.drop_blobs);
}

#[tokio::test]
async fn the_hook_falls_back_advisory_when_no_model_is_configured() {
    // A clean stimulus passes through untouched.
    let context = StubContext::new("UTC", ModelBehavior::Fail("unassigned slot".to_owned()));
    let plugin = initialized_plugin(context, json!({}), noon()).await;
    let output = run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "plain event")).await;
    assert_eq!(output, OnStimulusOutput::Continue);

    // A stimulus that needed masking keeps its masking patch.
    let context = StubContext::new("UTC", ModelBehavior::Fail("unassigned slot".to_owned()));
    let plugin = initialized_plugin(context, json!({}), noon()).await;
    let output = run_hook(
        &plugin,
        stimulus(StimulusKind::NodeEvent, "key sk-abcdefgh1234 leaked"),
    )
    .await;
    let OnStimulusOutput::Mutate { patch } = output else {
        panic!("expected the masking patch to survive, got {output:?}");
    };
    let text = patch.text.expect("masked text");
    assert!(!text.contains("sk-abcdefgh1234"), "{text}");
    assert!(text.contains("[REDACTED]"), "{text}");
}

#[tokio::test]
async fn disabled_triage_never_calls_the_model() {
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Answer("{\"action\":\"drop\"}".to_owned()),
    );
    let plugin =
        initialized_plugin(context.clone(), json!({"triage_enabled": false}), noon()).await;
    let output = run_hook(&plugin, stimulus(StimulusKind::PresenceObservation, "text")).await;
    assert_eq!(output, OnStimulusOutput::Continue);
    assert!(context.requests().is_empty(), "the model was never called");
}

#[tokio::test]
async fn time_idle_is_never_triaged() {
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Answer("{\"action\":\"drop\"}".to_owned()),
    );
    let plugin = initialized_plugin(context.clone(), json!({}), noon()).await;
    let output = run_hook(&plugin, stimulus(StimulusKind::TimeIdle, "idle")).await;
    assert_eq!(output, OnStimulusOutput::Continue);
    assert!(
        context.requests().is_empty(),
        "only observations and node events are triaged"
    );
}

#[tokio::test]
async fn a_shared_answer_helper_builds_a_readable_answer() {
    // Guards the shared stub: the plugin reads the answer through `json()`.
    let answer = language_response("{\"action\":\"drop\"}");
    assert_eq!(answer.text(), "{\"action\":\"drop\"}");
}

#[tokio::test]
async fn a_local_only_observation_is_dropped_when_triage_is_turned_off() {
    let context = StubContext::new("UTC", summarize_answer());
    let plugin =
        initialized_plugin(context.clone(), json!({ "triage_enabled": false }), noon()).await;
    let mut local = stimulus(StimulusKind::PresenceObservation, "raw screen text");
    local.local_only = true;

    assert_eq!(
        run_hook(&plugin, local).await,
        OnStimulusOutput::Drop,
        "without triage nothing may carry a local-only observation"
    );
    assert!(
        context.requests().is_empty(),
        "and the model is never called to excuse it"
    );
}

#[tokio::test]
async fn a_local_only_observation_is_dropped_when_triage_cannot_summarize_it() {
    for behavior in [
        // The slot is unassigned, the call fails, the answer is noise, and the
        // model simply passes it through: none of these yields a summary, so
        // none of them may send the raw text or its blobs on.
        ModelBehavior::Fail("unassigned slot".to_owned()),
        ModelBehavior::Answer("not json at all".to_owned()),
        ModelBehavior::Answer("{\"action\":\"explode\"}".to_owned()),
    ] {
        let context = StubContext::new("UTC", behavior.clone());
        let plugin = initialized_plugin(context, json!({}), noon()).await;
        let mut local = stimulus(StimulusKind::PresenceObservation, "raw screen text");
        local.local_only = true;
        assert_eq!(
            run_hook(&plugin, local).await,
            OnStimulusOutput::Drop,
            "{behavior:?} cannot vouch for a local-only observation"
        );
    }

    // A `continue` answer keeps the raw text, which a local-only observation
    // may not send, so it is dropped as well.
    let context = StubContext::new("UTC", continue_answer());
    let plugin = initialized_plugin(context, json!({}), noon()).await;
    let mut local = stimulus(StimulusKind::PresenceObservation, "raw screen text");
    local.local_only = true;
    assert_eq!(run_hook(&plugin, local).await, OnStimulusOutput::Drop);
}

#[tokio::test]
async fn a_slow_triage_model_drops_a_local_only_observation() {
    // `DEFAULT_TIMEOUT` bounds the call, so this test waits one bound out; the
    // point is that a model that never answers does not let the raw text
    // through.
    let context = StubContext::new("UTC", ModelBehavior::Pending);
    let plugin = initialized_plugin(context.clone(), json!({}), noon()).await;
    let mut local = stimulus(StimulusKind::PresenceObservation, "raw screen text");
    local.local_only = true;

    assert_eq!(run_hook(&plugin, local).await, OnStimulusOutput::Drop);
    assert_eq!(
        context.requests().len(),
        1,
        "triage was asked once, and timed out"
    );
}

#[tokio::test]
async fn a_local_only_time_idle_is_never_triaged_and_so_never_passes_raw() {
    let context = StubContext::new("UTC", continue_answer());
    let plugin = initialized_plugin(context.clone(), json!({}), noon()).await;
    let mut local = stimulus(StimulusKind::TimeIdle, "idle");
    local.local_only = true;

    assert_eq!(run_hook(&plugin, local).await, OnStimulusOutput::Drop);
    assert!(
        context.requests().is_empty(),
        "a kind this plugin never triages has no summary to travel as"
    );
}

#[tokio::test]
async fn a_quiet_local_only_observation_travels_as_its_summary_only() {
    // 23:30 in Tokyo: inside the default quiet window. The summary is all that
    // travels, as a gesture.
    let evening = ts("2026-01-15T14:30:00Z");
    let context = StubContext::new("Asia/Tokyo", summarize_answer());
    let plugin = initialized_plugin(context.clone(), json!({}), evening).await;
    let mut local = stimulus(StimulusKind::PresenceObservation, "raw screen text");
    local.local_only = true;

    let output = run_hook(&plugin, local).await;
    let OnStimulusOutput::Mutate { patch } = output else {
        panic!("expected the summary as a gesture, got {output:?}");
    };
    assert_eq!(patch.text.as_deref(), Some("brief gist"));
    assert!(patch.drop_blobs, "the raw screen images never travel");
    assert_eq!(patch.metadata.get("gesture_only"), Some(&json!(true)));
    assert_eq!(
        context.requests().len(),
        1,
        "a quiet hour still asks the triage model"
    );

    // The same evening, a local-only observation whose triage only passes it
    // through has no summary to travel as, so it is dropped.
    let context = StubContext::new("Asia/Tokyo", continue_answer());
    let plugin = initialized_plugin(context, json!({}), evening).await;
    let mut local = stimulus(StimulusKind::PresenceObservation, "raw screen text");
    local.local_only = true;
    assert_eq!(run_hook(&plugin, local).await, OnStimulusOutput::Drop);
}
