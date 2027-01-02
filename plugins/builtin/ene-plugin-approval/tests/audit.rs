//! The audit log through the `after_tool` hook and the `audit.list` action: what
//! is recorded, what is scrubbed, how it is pruned and how it pages.

#![expect(
    clippy::expect_used,
    reason = "test helpers outside #[test] bodies panic on setup failure"
)]

mod support;

use ene_domain::safety::{Answerer, ApprovalAnswer, CallScope, CallTarget, FrozenCall};
use ene_domain::types::Risk;
use ene_plugin_abi::actions::{AuditDecision, AuditEntry, AuditListResponse};
use ene_plugin_abi::hooks::{AfterToolInput, ToolOutcome};
use ene_plugin_abi::host::{Extension, HostContext};
use ene_plugin_abi::rpc::generation_channel;
use ene_plugin_abi::testing::FakeHost;
use ene_plugin_approval::{ApprovalPlugin, ApprovalSession};
use jiff::Timestamp;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use support::*;

/// One finished run of `tool`, with the arguments the call carried.
fn run_with(tool: &str, arguments: Value, outcome: ToolOutcome) -> AfterToolInput {
    let run = ene_domain::id::WorkRunId::new_uuid();
    let scope = CallScope::WorkRun {
        session_id: session(),
        run_id: run,
    };
    let call = FrozenCall::new(CallTarget::Core, tool.to_owned(), arguments, scope);
    let (duration_ms, summary, tool, answer) = (12, None, None, None);
    AfterToolInput {
        call,
        outcome,
        duration_ms,
        summary,
        tool,
        answer,
    }
}

/// One finished run of `shell`.
fn run(outcome: ToolOutcome) -> AfterToolInput {
    run_with("shell", json!({ "command": "ls -la" }), outcome)
}

/// One finished run of `shell` with a summary the log scrubs.
fn run_saying(summary: &str) -> AfterToolInput {
    AfterToolInput {
        summary: Some(summary.to_owned()),
        ..run(ToolOutcome::Succeeded)
    }
}

/// Reads one page of the log.
async fn list(session: &ApprovalSession, request: Value) -> AuditListResponse {
    let response = action(session, "audit.list", request)
        .await
        .expect("readable");
    serde_json::from_value(response).expect("the log answers its own shape")
}

/// One stored entry, as an earlier run would have left it.
fn entry_json(tool: &str) -> Value {
    json!({
        "id": "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
        "created_at": "2024-01-01T00:00:00Z",
        "tool_name": tool,
        "target": "core",
        "decision": "allowed",
        "risk": "read_only"
    })
}

/// The key an entry written `days_ago` days ago would have.
fn old_key(days_ago: i64) -> String {
    let millis = Timestamp::now().as_millisecond() - days_ago * 24 * 60 * 60 * 1_000;
    format!("audit/{millis:020}_0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b")
}

#[tokio::test]
async fn a_finished_run_is_recorded() {
    let (host, plugin) = started().await;
    recorded(&plugin, run_saying("listed three files")).await;

    assert_eq!(host.count("audit/"), 1);
    let page = list(&plugin, json!({})).await;
    let entry = &page.entries[0];
    assert_eq!(entry.tool_name, "shell");
    assert_eq!(entry.target, "core");
    assert_eq!(entry.decision, AuditDecision::Allowed);
    assert_eq!(entry.reason.as_deref(), Some("listed three files"));
    assert_eq!(entry.duration_ms, Some(12));
    assert!(entry.command, "a command line is marked as one");
    assert!(page.next_cursor.is_none(), "one entry is one page");

    let key = host
        .keys()
        .into_iter()
        .find(|key| key.starts_with("audit/"));
    let stored = host.get(&key.unwrap()).expect("a stored entry");
    let stored: AuditEntry = serde_json::from_value(stored).expect("the entry's own shape");
    assert!(stored.created_at.contains('T') && stored.id.len() >= 32);
}

#[tokio::test]
async fn who_answered_and_how_risky_the_call_was_are_recorded() {
    let (_, plugin) = started().await;

    let mut send = run_with(
        "shell",
        json!({ "command": "git push" }),
        ToolOutcome::Succeeded,
    );
    let answerer = Answerer::User;
    send.answer = Some(ApprovalAnswer {
        answerer,
        choice_id: None,
    });
    recorded(&plugin, send).await;
    let mut read = run_with(
        "workspace.read",
        json!({ "path": "/a.txt" }),
        ToolOutcome::Succeeded,
    );
    read.tool = Some(support::declaring("workspace.read", Risk::ReadOnly));
    recorded(&plugin, read).await;

    let page = list(&plugin, json!({})).await;
    assert_eq!(page.entries[0].risk, Risk::ReadOnly); // the declaration is kept
    assert_eq!(page.entries[0].answerer, None, "nothing was confirmed");
    assert_eq!(page.entries[1].answerer, Some(Answerer::User));
    assert_eq!(page.entries[1].risk, Risk::External); // a send is the riskiest class
}

#[tokio::test]
async fn a_cancelled_run_is_kept_apart_from_a_refused_one() {
    let (_, plugin) = started().await;
    for outcome in [
        ToolOutcome::Denied,
        ToolOutcome::Cancelled,
        ToolOutcome::Failed,
    ] {
        recorded(&plugin, run(outcome)).await;
    }

    let page = list(&plugin, json!({})).await;
    let decisions: Vec<AuditDecision> = page.entries.iter().map(|entry| entry.decision).collect();
    let expected = [
        AuditDecision::Failed,
        AuditDecision::Cancelled,
        AuditDecision::Denied,
    ];
    assert_eq!(decisions, expected);
}

#[tokio::test]
async fn no_shape_of_secret_reaches_the_log() {
    let (host, plugin) = started().await;
    let summary = "'Bearer sk-live-abc123456789' ?token=tok-42 {\"api_key\": \"abc123secret\"} \
       sk-proj-abc.def/ghi AKIAIOSFODNN7EXAMPLE ghp_abcdefghij github_pat_abcdefghij \
       xoxb-abcdefghij AIzaSyA1234567890abcdef sk_live_abcdefgh";
    recorded(&plugin, run_saying(summary)).await;

    let reason = list(&plugin, json!({})).await.entries[0].reason.clone();
    let reason = reason.expect("a reason");
    let secrets = [
        "abc123456789",
        "tok-42",
        "abc123secret",
        "abc.def/ghi",
        "IOSFODNN7EXAMPLE",
        "ghp_abcdefghij",
        "github_pat_abcdefghij",
        "xoxb-abcdefghij",
        "AIzaSyA1234567890abcdef",
        "sk_live_abcdefgh",
    ];
    for secret in secrets {
        assert!(!reason.contains(secret), "{secret} stayed in {reason}");
    }
    assert!(
        reason.contains(r#""api_key": "[redacted]""#),
        "the key stays: {reason}"
    );
    assert!(reason.contains("sk-[redacted]") && reason.contains("AKIA[redacted]"));

    let key = host
        .keys()
        .into_iter()
        .find(|key| key.starts_with("audit/"));
    let stored = host.get(&key.expect("a stored entry")).expect("a value");
    assert!(!stored.to_string().contains("tok-42")); // the value itself is scrubbed
}

#[tokio::test]
async fn a_page_holds_fifty_entries_and_continues_from_its_cursor() {
    let (_, plugin) = started().await;
    for index in 0..60 {
        let tool = format!("tool-{index:02}");
        recorded(&plugin, run_with(&tool, json!({}), ToolOutcome::Succeeded)).await;
    }

    let first = list(&plugin, json!({})).await;
    let names: Vec<&str> = first.entries.iter().map(|e| e.tool_name.as_str()).collect();
    assert_eq!(names.len(), 50);
    assert_eq!(names[0], "tool-59", "the newest first");
    let cursor = first.next_cursor.clone().expect("more pages exist");

    let second = list(&plugin, json!({ "limit": 2, "cursor": cursor })).await;
    let names: Vec<&str> = second
        .entries
        .iter()
        .map(|e| e.tool_name.as_str())
        .collect();
    assert_eq!(names, vec!["tool-09", "tool-08"], "the page continues");

    let all = list(&plugin, json!({ "limit": 5_000 })).await;
    assert_eq!(all.entries.len(), 60, "fewer than the page's 200 cap");
    assert!(all.next_cursor.is_none(), "the last page says so");
}

#[tokio::test]
async fn the_since_filter_keeps_only_what_is_new_enough() {
    let (_, plugin) = started().await;
    recorded(&plugin, run(ToolOutcome::Succeeded)).await;

    let now = Timestamp::now().as_second();
    let hour_ago = Timestamp::from_second(now - 3_600).expect("an instant");
    let since = json!({ "since": hour_ago.to_string() });
    assert_eq!(list(&plugin, since).await.entries.len(), 1); // an hour ago is inside

    let later = Timestamp::from_second(now + 3_600).expect("an instant");
    let since = json!({ "since": later.to_string() });
    assert_eq!(list(&plugin, since).await.entries.len(), 0); // an older entry goes

    let error = action(&plugin, "audit.list", json!({ "since": "yesterday" })).await;
    assert!(
        error
            .expect_err("a bad since is refused")
            .to_string()
            .contains("since")
    );
}

#[tokio::test]
async fn an_expired_entry_goes_on_the_first_write_and_the_age_is_swept_every_64th() {
    let host = host();
    let expired = old_key(91);
    host.seed(&expired, entry_json("ancient"));
    let plugin = start(host.clone(), json!({})).await;

    recorded(&plugin, run(ToolOutcome::Succeeded)).await;
    assert!(host.get(&expired).is_none()); // the first write counts the log

    // An ordinary write lists nothing, so the sweep waits for its turn.
    let stale = old_key(91);
    host.seed(&stale, entry_json("stale"));
    recorded(&plugin, run(ToolOutcome::Succeeded)).await;
    assert!(host.get(&stale).is_some()); // an ordinary write lists nothing

    for _ in 0..62 {
        recorded(&plugin, run(ToolOutcome::Succeeded)).await;
    }
    assert!(host.get(&stale).is_none(), "the sweep by age ran");
    assert_eq!(host.count("audit/"), 64, "only the expired entry went");
}

#[tokio::test]
async fn a_full_log_is_emptied_down_to_ninety_five_percent_in_one_pass() {
    let host = host();
    let base = Timestamp::now().as_millisecond() - 1_000_000;
    for index in 0..10_000 {
        let key = format!("audit/{:020}_seed{index:06}", base + index);
        host.seed(&key, entry_json("old"));
    }
    let plugin = start(host.clone(), json!({})).await;
    recorded(&plugin, run(ToolOutcome::Succeeded)).await;
    assert_eq!(host.count("audit/"), 9_500); // the cap holds, with room to follow
    assert!(
        host.get(&format!("audit/{:020}_seed000000", base))
            .is_none()
    );

    for _ in 0..10 {
        recorded(&plugin, run(ToolOutcome::Succeeded)).await;
    }
    assert_eq!(host.count("audit/"), 9_510); // the writes after a prune are counted
}

#[tokio::test]
async fn an_unknown_action_is_reported_as_missing() {
    let (_, plugin) = started().await;
    let error = action(&plugin, "audit.erase", json!({})).await;
    assert!(
        error
            .expect_err("refused")
            .to_string()
            .contains("audit.erase")
    );
}

#[tokio::test]
async fn a_session_whose_host_was_let_go_cannot_record() {
    let host = Arc::new(FakeHost::new());
    let (context, handle) = HostContext::serve(host, None, generation_channel(0).1);
    drop(handle);
    let session = ApprovalPlugin::new().start_session(context, Map::new());
    let error = session.after_tool(run(ToolOutcome::Succeeded)).await;
    assert!(
        error
            .expect_err("nowhere to record it")
            .to_string()
            .contains("host")
    );
}
