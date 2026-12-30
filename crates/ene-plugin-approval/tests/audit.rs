//! The audit log, driven through the `after_tool` hook and the `audit.list`
//! action: what is recorded, what is scrubbed, how it is pruned and how it
//! pages.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use std::sync::Arc;

use ene_domain::safety::{Answerer, ApprovalAnswer, CallScope, CallTarget, FrozenCall};
use ene_domain::types::Risk;
use ene_plugin_abi::actions::{AuditDecision, AuditEntry, AuditListResponse};
use ene_plugin_abi::hooks::{AfterToolInput, ToolOutcome};
use ene_plugin_abi::host::{Extension, HostPlugin};
use ene_plugin_approval::ApprovalPlugin;
use jiff::Timestamp;
use serde_json::{Value, json};
use support::{MockHost, session, start};

/// One finished run of `tool`.
fn finished(tool: &str, outcome: ToolOutcome, summary: Option<&str>) -> AfterToolInput {
    finished_with(tool, json!({"command": "ls -la"}), outcome, summary)
}

/// One finished run of `tool`, with the arguments the call carried.
fn finished_with(
    tool: &str,
    arguments: Value,
    outcome: ToolOutcome,
    summary: Option<&str>,
) -> AfterToolInput {
    let session = session();
    AfterToolInput {
        call: FrozenCall::new(
            CallTarget::Core,
            tool.to_owned(),
            arguments,
            CallScope::WorkRun {
                session_id: session.clone(),
                run_id: ene_domain::id::WorkRunId::new_uuid(),
            },
        ),
        outcome,
        duration_ms: 12,
        summary: summary.map(str::to_owned),
        tool: None,
        answer: None,
    }
}

/// Records one finished run.
async fn after(plugin: &ApprovalPlugin, input: AfterToolInput) {
    plugin
        .extension()
        .expect("the plugin offers its hooks")
        .after_tool(input)
        .await
        .expect("the audit entry is written");
}

/// Reads one page of the log.
async fn list(plugin: &ApprovalPlugin, request: Value) -> AuditListResponse {
    let response = plugin
        .extension()
        .expect("the plugin offers its actions")
        .invoke_action("audit.list", request)
        .await
        .expect("the log is readable");
    serde_json::from_value(response).expect("the log answers its own shape")
}

#[tokio::test]
async fn a_finished_run_is_recorded() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    after(
        &plugin,
        finished("shell", ToolOutcome::Succeeded, Some("listed three files")),
    )
    .await;

    assert_eq!(host.count("audit/"), 1);
    let page = list(&plugin, json!({})).await;
    assert_eq!(page.entries.len(), 1);
    let entry = &page.entries[0];
    assert_eq!(entry.tool_name, "shell");
    assert_eq!(entry.target, "core");
    assert_eq!(entry.decision, AuditDecision::Allowed);
    assert_eq!(entry.reason.as_deref(), Some("listed three files"));
    assert_eq!(entry.duration_ms, Some(12));
    assert!(entry.command, "a command line is marked as one");
    assert!(page.next_cursor.is_none(), "one entry is one page");
}

#[tokio::test]
async fn a_cancelled_run_is_kept_apart_from_a_refused_one() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    after(&plugin, finished("shell", ToolOutcome::Denied, None)).await;
    after(&plugin, finished("shell", ToolOutcome::Cancelled, None)).await;
    after(&plugin, finished("shell", ToolOutcome::Failed, None)).await;

    let decisions: Vec<AuditDecision> = list(&plugin, json!({}))
        .await
        .entries
        .iter()
        .map(|entry| entry.decision)
        .collect();
    assert_eq!(
        decisions,
        vec![
            AuditDecision::Failed,
            AuditDecision::Cancelled,
            AuditDecision::Denied
        ],
        "the newest first, and a call nobody refused is not a denial"
    );
}

#[tokio::test]
async fn who_answered_and_how_risky_the_call_was_are_recorded() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let mut input = finished_with(
        "shell",
        json!({"command": "git push origin main"}),
        ToolOutcome::Succeeded,
        Some("pushed"),
    );
    input.answer = Some(ApprovalAnswer {
        answerer: Answerer::User,
        choice_id: Some("allow_once".to_owned()),
    });
    after(&plugin, input).await;

    let entry = &list(&plugin, json!({})).await.entries[0];
    assert_eq!(entry.answerer, Some(Answerer::User), "the person agreed");
    assert_eq!(entry.risk, Risk::External, "a send is the riskiest class");
    assert!(entry.command, "a command line is marked as one");
}

#[tokio::test]
async fn a_declared_risk_is_what_the_log_says() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let mut input = finished_with(
        "workspace.read",
        json!({"path": "/home/u/ene/a.txt"}),
        ToolOutcome::Succeeded,
        None,
    );
    input.tool = Some(support::declaring("workspace.read", Risk::ReadOnly));
    after(&plugin, input).await;

    let entry = &list(&plugin, json!({})).await.entries[0];
    assert_eq!(
        entry.risk,
        Risk::ReadOnly,
        "the declaration is what the log keeps"
    );
    assert_eq!(entry.answerer, None, "nothing was confirmed");
}

#[tokio::test]
async fn a_secret_in_the_summary_never_reaches_the_log() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    after(
        &plugin,
        finished(
            "shell",
            ToolOutcome::Succeeded,
            Some("curl -H 'Authorization: Bearer sk-live-abc123456789' https://x?token=tok-42"),
        ),
    )
    .await;

    let page = list(&plugin, json!({})).await;
    let reason = page.entries[0].reason.clone().expect("a reason");
    assert!(!reason.contains("sk-live-abc123456789"), "{reason}");
    assert!(!reason.contains("tok-42"), "{reason}");
    assert!(reason.contains("[redacted]"), "{reason}");

    let stored = host
        .keys()
        .into_iter()
        .find(|key| key.starts_with("audit/"))
        .and_then(|key| host.get(&key))
        .unwrap_or(Value::Null);
    assert!(
        !stored.to_string().contains("tok-42"),
        "the value itself is scrubbed, not only what the screen shows"
    );
}

#[tokio::test]
async fn the_log_is_newest_first() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    for tool in ["first", "second", "third"] {
        after(&plugin, finished(tool, ToolOutcome::Succeeded, None)).await;
    }

    let page = list(&plugin, json!({})).await;
    let names: Vec<&str> = page
        .entries
        .iter()
        .map(|entry| entry.tool_name.as_str())
        .collect();
    assert_eq!(names, vec!["third", "second", "first"]);
}

#[tokio::test]
async fn a_page_is_limited_and_continues_from_its_cursor() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;
    for tool in ["one", "two", "three", "four", "five"] {
        after(&plugin, finished(tool, ToolOutcome::Succeeded, None)).await;
    }

    let first = list(&plugin, json!({"limit": 2})).await;
    let names: Vec<&str> = first
        .entries
        .iter()
        .map(|entry| entry.tool_name.as_str())
        .collect();
    assert_eq!(names, vec!["five", "four"]);
    let cursor = first.next_cursor.clone().expect("more pages exist");

    let second = list(&plugin, json!({"limit": 2, "cursor": cursor})).await;
    let names: Vec<&str> = second
        .entries
        .iter()
        .map(|entry| entry.tool_name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["three", "two"],
        "the page continues, never repeats"
    );
    let cursor = second.next_cursor.clone().expect("more pages exist");

    let last = list(&plugin, json!({"limit": 2, "cursor": cursor})).await;
    let names: Vec<&str> = last
        .entries
        .iter()
        .map(|entry| entry.tool_name.as_str())
        .collect();
    assert_eq!(names, vec!["one"]);
    assert!(last.next_cursor.is_none(), "the last page says so");
}

#[tokio::test]
async fn a_page_holds_fifty_entries_unless_it_says_otherwise() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;
    for index in 0..60 {
        after(
            &plugin,
            finished(&format!("tool-{index}"), ToolOutcome::Succeeded, None),
        )
        .await;
    }

    let page = list(&plugin, json!({})).await;
    assert_eq!(page.entries.len(), 50);
    assert!(page.next_cursor.is_some());
    let page = list(&plugin, json!({"limit": 5_000})).await;
    assert_eq!(
        page.entries.len(),
        60,
        "sixty is fewer than the page's 200 cap"
    );
}

#[tokio::test]
async fn the_since_filter_keeps_only_what_is_new_enough() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;
    after(&plugin, finished("shell", ToolOutcome::Succeeded, None)).await;

    let past = Timestamp::now().as_second() - 3_600;
    let old = Timestamp::from_second(past)
        .expect("a valid instant")
        .to_string();
    let page = list(&plugin, json!({"since": old})).await;
    assert_eq!(page.entries.len(), 1, "an hour ago is inside the window");

    let future = Timestamp::now().as_second() + 3_600;
    let later = Timestamp::from_second(future)
        .expect("a valid instant")
        .to_string();
    let page = list(&plugin, json!({"since": later})).await;
    assert_eq!(
        page.entries.len(),
        0,
        "an entry older than since is left out"
    );
}

#[tokio::test]
async fn an_unreadable_since_is_an_invalid_input_not_an_empty_page() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let error = plugin
        .extension()
        .expect("the plugin offers its actions")
        .invoke_action("audit.list", json!({"since": "yesterday"}))
        .await
        .expect_err("a bad since is refused");
    assert!(error.to_string().contains("since"), "{error}");
}

#[tokio::test]
async fn an_entry_past_ninety_days_is_pruned_on_the_next_write() {
    let host = Arc::new(MockHost::new());
    let old_millis = Timestamp::now().as_millisecond() - 91 * 24 * 60 * 60 * 1_000;
    let old_key = format!("audit/{old_millis:020}_0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b");
    host.seed(&old_key, entry_json("ancient"));
    let plugin = start(host.clone(), json!({})).await;

    after(&plugin, finished("shell", ToolOutcome::Succeeded, None)).await;

    assert!(host.get(&old_key).is_none(), "the expired entry is gone");
    assert_eq!(host.count("audit/"), 1, "the new entry stays");
}

#[tokio::test]
async fn a_full_log_is_emptied_down_to_ninety_five_percent_in_one_pass() {
    let host = Arc::new(MockHost::new());
    let base = Timestamp::now().as_millisecond() - 1_000_000;
    for index in 0..10_000 {
        let key = format!("audit/{:020}_seed{index:06}", base + index);
        host.seed(&key, entry_json("old"));
    }
    let plugin = start(host.clone(), json!({})).await;

    after(&plugin, finished("shell", ToolOutcome::Succeeded, None)).await;

    assert_eq!(
        host.count("audit/"),
        9_500,
        "the cap holds, with room for the writes that follow"
    );
    let oldest = format!("audit/{:020}_seed000000", base);
    assert!(host.get(&oldest).is_none(), "the oldest went first");

    // The writes after a prune are counted, not listed.
    for _ in 0..10 {
        after(&plugin, finished("shell", ToolOutcome::Succeeded, None)).await;
    }
    assert_eq!(host.count("audit/"), 9_510);
}

#[tokio::test]
async fn one_entry_as_the_log_saves_it() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    after(
        &plugin,
        finished_with(
            "shell",
            json!({"command": "git push origin main"}),
            ToolOutcome::Succeeded,
            Some("pushed"),
        ),
    )
    .await;

    let stored = host
        .keys()
        .into_iter()
        .find(|key| key.starts_with("audit/"))
        .and_then(|key| host.get(&key))
        .expect("one entry");
    let entry: AuditEntry = serde_json::from_value(stored).expect("the entry's own shape");
    assert_eq!(entry.tool_name, "shell");
    assert!(entry.created_at.contains('T'), "{}", entry.created_at);
    assert!(entry.id.len() >= 32, "a time-ordered id");
    assert_eq!(
        entry.risk,
        ene_domain::types::Risk::External,
        "sending is the riskiest class"
    );
}

#[tokio::test]
async fn an_unknown_action_is_reported_as_missing() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let error = plugin
        .extension()
        .expect("the plugin offers its actions")
        .invoke_action("audit.erase", json!({}))
        .await
        .expect_err("an unknown action is refused");
    assert!(error.to_string().contains("audit.erase"), "{error}");
}

#[tokio::test]
async fn a_plugin_that_was_never_started_cannot_record() {
    let plugin = ApprovalPlugin::new();

    let error = plugin
        .after_tool(finished("shell", ToolOutcome::Succeeded, None))
        .await
        .expect_err("there is nowhere to record it");
    assert!(error.to_string().contains("host"), "{error}");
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

#[tokio::test]
async fn every_shape_of_key_is_scrubbed_from_the_log() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    after(
        &plugin,
        finished(
            "shell",
            ToolOutcome::Succeeded,
            Some(r#"wrote {"api_key": "abc123secret"}"#),
        ),
    )
    .await;
    after(
        &plugin,
        finished(
            "shell",
            ToolOutcome::Succeeded,
            Some(
                "used sk-proj-abc.def/ghi and AKIAIOSFODNN7EXAMPLE and ghp_abcdefghij \
                 and github_pat_abcdefghij and xoxb-abcdefghij \
                 and AIzaSyA1234567890abcdef and sk_live_abcdefgh",
            ),
        ),
    )
    .await;

    let page = list(&plugin, json!({})).await;
    let reasons: Vec<String> = page
        .entries
        .iter()
        .filter_map(|entry| entry.reason.clone())
        .collect();
    let joined = reasons.join(" | ");
    for secret in [
        "abc123secret",
        "abc.def/ghi",
        "IOSFODNN7EXAMPLE",
        "ghp_abcdefghij",
        "github_pat_abcdefghij",
        "xoxb-abcdefghij",
        "AIzaSyA1234567890abcdef",
        "sk_live_abcdefgh",
        "abcdefgh",
    ] {
        assert!(!joined.contains(secret), "{secret} stayed in {joined}");
    }
    assert!(
        joined.contains(r#""api_key": "[redacted]""#),
        "the key of the JSON member stays, its value does not: {joined}"
    );
    assert!(joined.contains("sk-[redacted]"), "{joined}");
    assert!(joined.contains("AKIA[redacted]"), "{joined}");
}

#[tokio::test]
async fn the_age_cap_is_swept_even_when_the_log_is_small() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    // The first write counts the log, and it is small.
    after(&plugin, finished("shell", ToolOutcome::Succeeded, None)).await;

    let old_millis = Timestamp::now().as_millisecond() - 91 * 24 * 60 * 60 * 1_000;
    let old_key = format!("audit/{old_millis:020}_0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b");
    host.seed(&old_key, entry_json("ancient"));

    // An ordinary write lists nothing, so the sweep waits for its turn.
    after(&plugin, finished("shell", ToolOutcome::Succeeded, None)).await;
    assert!(
        host.get(&old_key).is_some(),
        "an ordinary audit write costs no storage listing"
    );

    for _ in 0..62 {
        after(&plugin, finished("shell", ToolOutcome::Succeeded, None)).await;
    }

    assert!(
        host.get(&old_key).is_none(),
        "the sweep by age ran at write 64"
    );
    assert_eq!(host.count("audit/"), 64, "only the expired entry went");
}
