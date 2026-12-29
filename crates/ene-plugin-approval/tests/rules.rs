//! The fast static stage, driven through the `before_tool` hook: what passes
//! without a model call, what is kept out of the fast path, and what an answer
//! grants afterwards.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use std::sync::Arc;

use ene_domain::safety::Answerer;
use ene_domain::types::WorkOrigin;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{BeforeToolInput, BeforeToolVerdict};
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_approval::ApprovalPlugin;
use serde_json::{Value, json};
use support::{MockHost, Reply, answered, input, input_of, originated, session, start};

/// Runs one call through the plugin's `before_tool` hook.
async fn before(plugin: &ApprovalPlugin, input: BeforeToolInput) -> BeforeToolVerdict {
    plugin
        .extension()
        .expect("the plugin offers its hooks")
        .before_tool(input)
        .await
        .expect("the hook never fails a call")
}

/// Who a confirmation asks.
fn answerer(verdict: &BeforeToolVerdict) -> Answerer {
    match verdict {
        BeforeToolVerdict::Ask(ask) => ask.answerer,
        other => panic!("{other:?} is not a confirmation"),
    }
}

/// The choice ids a confirmation offers.
fn choice_ids(verdict: &BeforeToolVerdict) -> Vec<String> {
    match verdict {
        BeforeToolVerdict::Ask(ask) => ask.choices.iter().map(|choice| choice.id.clone()).collect(),
        other => panic!("{other:?} is not a confirmation"),
    }
}

/// A model answer that asks the companion.
fn ask_companion() -> Reply {
    Reply::Answer(r#"{"verdict": "ask_companion", "reason": "check the conversation"}"#.to_owned())
}

/// A model answer that lets the call through.
fn allow() -> Reply {
    Reply::Answer(r#"{"verdict": "allow", "reason": "in line with the request"}"#.to_owned())
}

#[tokio::test]
async fn an_explicit_allow_rule_bypasses_every_escalation() {
    let host = Arc::new(MockHost::new());
    let plugin = start(
        host.clone(),
        json!({"rules": [{"effect": "allow", "tool": "git push *"}]}),
    )
    .await;

    let verdict = before(
        &plugin,
        input("shell", json!({"command": "git push origin main"})),
    )
    .await;

    assert_eq!(
        verdict,
        BeforeToolVerdict::Allow,
        "the person named this call, so it needs no screening"
    );
    assert_eq!(host.model_calls(), 0);
}

#[tokio::test]
async fn allow_all_passes_what_auto_would_screen() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({"mode": "allow_all"})).await;

    for (tool, arguments) in [
        ("shell", json!({"command": "git push origin main"})),
        ("shell", json!({"command": "rm -rf build"})),
        ("computer.click", json!({"app": "Mail", "label": "Pay now"})),
    ] {
        let verdict = before(
            &plugin,
            originated(input(tool, arguments), WorkOrigin::Proactive),
        )
        .await;
        assert_eq!(
            verdict,
            BeforeToolVerdict::Allow,
            "{tool} is let through in the allow-all mode"
        );
    }
    assert_eq!(host.model_calls(), 0);
}

#[tokio::test]
async fn a_read_only_call_passes_with_no_model_call() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(
        &plugin,
        input("workspace.read", json!({"path": "/home/u/ene/a.txt"})),
    )
    .await;

    assert_eq!(verdict, BeforeToolVerdict::Allow);
    assert_eq!(host.model_calls(), 0, "a read costs no model call at all");
}

#[tokio::test]
async fn a_write_outside_an_allowed_scope_reaches_the_decision_model() {
    let host = Arc::new(MockHost::with_replies([allow()]));
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(
        &plugin,
        input("workspace.write", json!({"path": "/home/u/ene/new.txt"})),
    )
    .await;

    assert_eq!(verdict, BeforeToolVerdict::Allow);
    assert_eq!(host.model_calls(), 1, "the hard case is screened once");
}

#[tokio::test]
async fn an_explicit_deny_rule_stops_a_call_in_allow_all() {
    let host = Arc::new(MockHost::new());
    let plugin = start(
        host.clone(),
        json!({
            "mode": "allow_all",
            "rules": [{"effect": "deny", "tool": "shell", "pattern": "git push *"}]
        }),
    )
    .await;

    let verdict = before(
        &plugin,
        input("shell", json!({"command": "git push origin main"})),
    )
    .await;

    assert!(
        matches!(verdict, BeforeToolVerdict::Deny { ref reason } if reason.contains("git push *")),
        "{verdict:?}"
    );
    assert_eq!(host.model_calls(), 0);
}

#[tokio::test]
async fn an_explicit_deny_rule_still_stops_a_call_the_person_allowed() {
    let host = Arc::new(MockHost::new());
    let plugin = start(
        host.clone(),
        json!({"rules": [{"effect": "deny", "tool": "shell", "pattern": "git push *"}]}),
    )
    .await;

    let call = input("shell", json!({"command": "git push origin main"}));
    let verdict = before(&plugin, answered(call, Answerer::User, Some("allow_once"))).await;

    assert!(
        matches!(verdict, BeforeToolVerdict::Deny { .. }),
        "one deny is final, even against an answered card: {verdict:?}"
    );
    assert_eq!(host.model_calls(), 0, "no model is asked about a veto");
}

#[tokio::test]
async fn the_persons_own_deny_answer_is_final() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let call = input("workspace.write", json!({"path": "/home/u/ene/a.txt"}));
    let verdict = before(&plugin, answered(call, Answerer::User, Some("deny"))).await;

    assert!(
        matches!(verdict, BeforeToolVerdict::Deny { .. }),
        "{verdict:?}"
    );
    assert_eq!(host.count("grants/"), 0, "a refusal grants nothing");
}

#[tokio::test]
async fn git_push_is_never_let_straight_through() {
    let host = Arc::new(MockHost::with_replies([ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(
        &plugin,
        input("shell", json!({"command": "git push origin main"})),
    )
    .await;

    assert_eq!(host.model_calls(), 1, "sending goes to the decision model");
    assert_eq!(answerer(&verdict), Answerer::Companion);
    let prompt = host.last_prompt();
    assert!(prompt.contains("git push origin main"), "{prompt}");
}

#[tokio::test]
async fn a_broad_delete_goes_to_the_person_when_the_model_is_down() {
    let host = Arc::new(MockHost::with_replies([Reply::Fail(
        "the connection dropped".to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(&plugin, input("shell", json!({"command": "rm -rf build"}))).await;

    assert_eq!(
        answerer(&verdict),
        Answerer::User,
        "an irreversible delete needs the person, not the companion"
    );
}

#[tokio::test]
async fn a_call_nobody_asked_for_is_screened_as_a_change() {
    let host = Arc::new(MockHost::with_replies([Reply::Fail(
        "no model assigned".to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    let call = originated(
        input("workspace.write", json!({"path": "/home/u/ene/a.txt"})),
        WorkOrigin::Proactive,
    );
    let verdict = before(&plugin, call).await;

    assert_eq!(
        host.model_calls(),
        1,
        "a proactive change is not let through"
    );
    assert_eq!(
        answerer(&verdict),
        Answerer::Companion,
        "a proactive change is not external, so the head may agree"
    );

    let read = originated(
        input("workspace.read", json!({"path": "/home/u/ene/a.txt"})),
        WorkOrigin::Proactive,
    );
    assert_eq!(before(&plugin, read).await, BeforeToolVerdict::Allow);
}

#[tokio::test]
async fn answering_allow_dir_grants_the_folder_and_its_subfolders() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([ask_companion(), ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let first = input_of(
        &session,
        "workspace.write",
        json!({"path": "/home/u/ene/reports/q3.md"}),
    );
    let asked = before(&plugin, first.clone()).await;
    assert_eq!(answerer(&asked), Answerer::Companion);
    assert!(
        choice_ids(&asked).contains(&"allow_dir".to_owned()),
        "the card offers the whole folder: {asked:?}"
    );

    let allowed = before(
        &plugin,
        answered(first, Answerer::Companion, Some("allow_dir")),
    )
    .await;
    assert_eq!(allowed, BeforeToolVerdict::Allow);

    let deeper = input_of(
        &session,
        "workspace.write",
        json!({"path": "/home/u/ene/reports/notes/today.md"}),
    );
    assert_eq!(
        before(&plugin, deeper).await,
        BeforeToolVerdict::Allow,
        "a file below the allowed folder passes on its own"
    );
    assert_eq!(host.model_calls(), 1, "the grant costs no model call");

    let elsewhere = input_of(
        &session,
        "workspace.write",
        json!({"path": "/home/u/other/a.md"}),
    );
    assert_eq!(
        answerer(&before(&plugin, elsewhere).await),
        Answerer::Companion
    );
    assert_eq!(host.model_calls(), 2, "another folder is screened again");
}

#[tokio::test]
async fn a_command_grant_passes_the_command_but_not_its_sending_form() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([ask_companion(), ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let first = input_of(&session, "shell", json!({"command": "git status --short"}));
    let asked = before(&plugin, first.clone()).await;
    assert!(
        choice_ids(&asked).contains(&"allow_cmd_prefix".to_owned()),
        "the card offers the command: {asked:?}"
    );

    let allowed = before(
        &plugin,
        answered(first, Answerer::Companion, Some("allow_cmd_prefix")),
    )
    .await;
    assert_eq!(allowed, BeforeToolVerdict::Allow);

    let ordinary = input_of(&session, "shell", json!({"command": "git log --oneline"}));
    assert_eq!(
        before(&plugin, ordinary).await,
        BeforeToolVerdict::Allow,
        "the same command prefix passes"
    );
    assert_eq!(host.model_calls(), 1, "the grant costs no model call");

    let sending = input_of(
        &session,
        "shell",
        json!({"command": "git push origin main"}),
    );
    let screened = before(&plugin, sending).await;
    assert_eq!(host.model_calls(), 2, "git push still reaches the model");
    assert_eq!(answerer(&screened), Answerer::Companion);
}

#[tokio::test]
async fn a_grant_belongs_to_its_own_work_session() {
    let first_session = session();
    let host = Arc::new(MockHost::with_replies([ask_companion(), ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let first = input_of(&first_session, "shell", json!({"command": "npm test"}));
    before(&plugin, first.clone()).await;
    before(
        &plugin,
        answered(first, Answerer::Companion, Some("allow_cmd_prefix")),
    )
    .await;

    let other_session = session();
    let other = input_of(&other_session, "shell", json!({"command": "npm test"}));
    before(&plugin, other).await;
    assert_eq!(
        host.model_calls(),
        2,
        "another work session starts from no grant"
    );
}

#[tokio::test]
async fn allow_always_is_saved_where_a_history_erase_keeps_it() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let first = input_of(
        &session,
        "shell",
        json!({"command": "ffmpeg -i in.mp4 out.mp4"}),
    );
    before(&plugin, first.clone()).await;
    let allowed = before(
        &plugin,
        answered(first, Answerer::User, Some("allow_always")),
    )
    .await;
    assert_eq!(allowed, BeforeToolVerdict::Allow);

    let key = "grants/command/ffmpeg";
    assert!(
        host.get(key).is_some(),
        "the grant is saved: {:?}",
        host.keys()
    );
    assert_eq!(host.data_class(key), Some(DataClass::Settings));

    let restarted = start(host.clone(), json!({})).await;
    let later = input_of(
        &session,
        "shell",
        json!({"command": "ffmpeg -i b.mp4 c.mp4"}),
    );
    assert_eq!(
        before(&restarted, later).await,
        BeforeToolVerdict::Allow,
        "a saved grant survives a restart"
    );
    assert_eq!(host.model_calls(), 1);
}

#[tokio::test]
async fn cautious_mode_asks_the_person_for_a_change_and_passes_a_read() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({"mode": "cautious"})).await;

    assert_eq!(
        before(
            &plugin,
            input("workspace.read", json!({"path": "/home/u/ene/a.txt"}))
        )
        .await,
        BeforeToolVerdict::Allow
    );

    let verdict = before(
        &plugin,
        input("workspace.write", json!({"path": "/home/u/ene/a.txt"})),
    )
    .await;
    assert_eq!(answerer(&verdict), Answerer::User);
    assert_eq!(host.model_calls(), 0, "cautious mode asks without a model");
}

#[tokio::test]
async fn allow_all_passes_a_change_and_honours_an_explicit_ask_rule() {
    let host = Arc::new(MockHost::new());
    let plugin = start(
        host.clone(),
        json!({
            "mode": "allow_all",
            "rules": [{"effect": "ask", "tool": "shell", "pattern": "curl *"}]
        }),
    )
    .await;

    assert_eq!(
        before(
            &plugin,
            input("workspace.write", json!({"path": "/etc/hosts"})),
        )
        .await,
        BeforeToolVerdict::Allow
    );

    let verdict = before(
        &plugin,
        input("shell", json!({"command": "curl https://x"})),
    )
    .await;
    assert_eq!(answerer(&verdict), Answerer::User, "the person asked to be");
    assert_eq!(host.model_calls(), 0);
}

#[tokio::test]
async fn a_trusted_mcp_server_passes_even_what_would_send() {
    let host = Arc::new(MockHost::new());
    let plugin = start(
        host.clone(),
        json!({"mcp_presets": [{"server": "github", "preset": "allow_all"}]}),
    )
    .await;

    let verdict = before(
        &plugin,
        input("mcp_github__send_message", json!({"body": "hello"})),
    )
    .await;

    assert_eq!(verdict, BeforeToolVerdict::Allow);
    assert_eq!(host.model_calls(), 0, "a trusted server is not screened");
}

#[tokio::test]
async fn a_careful_mcp_server_asks_the_person_for_a_change() {
    let host = Arc::new(MockHost::new());
    let plugin = start(
        host.clone(),
        json!({"mcp_presets": [{"server": "github", "preset": "cautious"}]}),
    )
    .await;

    let verdict = before(
        &plugin,
        input("mcp_github__create_issue", json!({"title": "a bug"})),
    )
    .await;

    assert_eq!(answerer(&verdict), Answerer::User);
    assert_eq!(host.model_calls(), 0, "asking needs no model");
}

#[tokio::test]
async fn an_ungraded_mcp_tool_is_read_from_its_name() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    assert_eq!(
        before(&plugin, input("mcp_github__list_issues", json!({}))).await,
        BeforeToolVerdict::Allow,
        "a listing tool passes on its own"
    );

    let verdict = before(
        &plugin,
        input("mcp_github__delete_repository", json!({"name": "ene"})),
    )
    .await;
    assert_eq!(host.model_calls(), 1, "a destructive tool is screened");
    assert_eq!(
        answerer(&verdict),
        Answerer::User,
        "a delete for good is the person's call, not the head's"
    );
}

#[tokio::test]
async fn a_card_offers_once_a_broad_scope_and_no() {
    let host = Arc::new(MockHost::with_replies([ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(
        &plugin,
        input("workspace.write", json!({"path": "/home/u/ene/a.txt"})),
    )
    .await;

    assert_eq!(
        choice_ids(&verdict),
        vec![
            "allow_once".to_owned(),
            "allow_dir".to_owned(),
            "deny".to_owned()
        ]
    );
}

#[tokio::test]
async fn an_answered_call_asks_no_model_even_for_a_screen_operation() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let call = input(
        "computer.click",
        json!({"app": "Mail", "label": "Send", "element": "send-button"}),
    );
    let verdict = before(&plugin, answered(call, Answerer::User, Some("allow_once"))).await;

    assert_eq!(verdict, BeforeToolVerdict::Allow);
    assert_eq!(host.model_calls(), 0);
}

#[tokio::test]
async fn the_screen_operation_scope_is_granted_by_its_app() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "ask_user"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    let call = input_of(
        &session,
        "computer.click",
        json!({"app": "Mail", "label": "Send"}),
    );
    let asked = before(&plugin, call.clone()).await;
    assert_eq!(
        answerer(&asked),
        Answerer::User,
        "pressing send asks the person"
    );
    assert!(choice_ids(&asked).contains(&"allow_app".to_owned()));

    before(&plugin, answered(call, Answerer::User, Some("allow_app"))).await;

    let reading = input_of(
        &session,
        "computer.click",
        json!({"app": "Mail", "label": "Inbox"}),
    );
    assert_eq!(
        before(&plugin, reading).await,
        BeforeToolVerdict::Allow,
        "the allowed app passes on its own"
    );
    assert_eq!(host.model_calls(), 1);
}

#[tokio::test]
async fn a_server_grant_passes_its_ordinary_tools_only() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let call = input_of(&session, "mcp_notes__create_page", json!({"title": "a"}));
    let asked = before(&plugin, call.clone()).await;
    assert!(
        choice_ids(&asked).contains(&"allow_mcp_session".to_owned()),
        "{asked:?}"
    );
    before(
        &plugin,
        answered(call, Answerer::Companion, Some("allow_mcp_session")),
    )
    .await;

    let ordinary = input_of(&session, "mcp_notes__create_page", json!({"title": "b"}));
    assert_eq!(before(&plugin, ordinary).await, BeforeToolVerdict::Allow);
    assert_eq!(host.model_calls(), 1);

    let external = input_of(&session, "mcp_notes__delete_page", json!({"title": "c"}));
    assert_eq!(
        answerer(&before(&plugin, external).await),
        Answerer::User,
        "a delete for good is asked of the person even inside a granted server"
    );
    assert_eq!(
        host.model_calls(),
        2,
        "a grant never covers a destructive call"
    );
}

#[tokio::test]
async fn an_unreadable_setting_does_not_stop_the_gate() {
    let host = Arc::new(MockHost::new());
    let plugin = start(
        host.clone(),
        json!({"mode": "sometimes", "rules": ["not a rule"], "mcp_presets": [1]}),
    )
    .await;

    assert_eq!(
        before(
            &plugin,
            input("workspace.read", json!({"path": "/home/u/ene/a.txt"}))
        )
        .await,
        BeforeToolVerdict::Allow,
        "a broken setting falls back to the default mode"
    );
}

#[tokio::test]
async fn a_call_with_no_answer_and_no_choice_passes() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let call: BeforeToolInput = answered(
        input("workspace.write", json!({"path": "/home/u/ene/a.txt"})),
        Answerer::User,
        None,
    );
    assert_eq!(before(&plugin, call).await, BeforeToolVerdict::Allow);
    assert_eq!(host.model_calls(), 0);
}

#[tokio::test]
async fn a_value_the_rule_cannot_read_keeps_the_call_conservative() {
    let host = Arc::new(MockHost::new());
    let plugin = start(
        host.clone(),
        json!({"rules": [{"effect": "deny", "tool": "shell", "pattern": "scp *"}]}),
    )
    .await;

    let verdict = before(
        &plugin,
        input("shell", json!({"command": "scp a.txt host:/tmp"})),
    )
    .await;
    assert!(
        matches!(verdict, BeforeToolVerdict::Deny { .. }),
        "{verdict:?}"
    );

    let other: Value = json!({"command": "ls -la"});
    let verdict = before(&plugin, input("shell", other)).await;
    assert_ne!(
        verdict,
        BeforeToolVerdict::Allow,
        "a command the rules do not name is still screened: {verdict:?}"
    );
}
