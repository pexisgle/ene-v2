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
        json!({"rules": [{"effect": "allow", "tool": "shell", "pattern": "git push *"}]}),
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
async fn a_folder_scope_alone_never_passes_an_escalated_call() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "ask_user", "reason": "it sends"}"#.to_owned(),
    )]));
    let plugin = start(
        host.clone(),
        json!({"rules": [{"effect": "allow", "scope": "/home/u/ene"}]}),
    )
    .await;

    let verdict = before(
        &plugin,
        input(
            "shell",
            json!({"command": "git push origin main", "path": "/home/u/ene/a.txt"}),
        ),
    )
    .await;

    assert_eq!(
        answerer(&verdict),
        Answerer::User,
        "a bare folder scope is no ground for a send"
    );
    assert_eq!(host.model_calls(), 1, "the send is still screened");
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
async fn a_call_nobody_asked_for_asks_the_person_when_the_model_is_silent() {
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
        Answerer::User,
        "nobody asked for this work, so the conversation is no ground to agree"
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
async fn an_ungraded_mcp_tool_is_screened_even_when_its_name_reads() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "allow", "reason": "it only lists"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    assert_eq!(
        before(&plugin, input("mcp_github__list_issues", json!({}))).await,
        BeforeToolVerdict::Allow,
        "the model may still let a listing through"
    );
    assert_eq!(
        host.model_calls(),
        1,
        "a name that reads like one is not a classification"
    );

    let verdict = before(
        &plugin,
        input("mcp_github__delete_repository", json!({"name": "ene"})),
    )
    .await;
    assert_eq!(host.model_calls(), 2, "a destructive tool is screened");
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
async fn a_send_on_a_screen_is_never_granted_for_the_whole_app() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([
        Reply::Answer(r#"{"verdict": "ask_user"}"#.to_owned()),
        ask_companion(),
    ]));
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
    assert!(
        choice_ids(&asked).contains(&"allow_app".to_owned()),
        "the card offers the app, so the next ordinary click is cheaper"
    );

    assert_eq!(
        before(&plugin, answered(call, Answerer::User, Some("allow_app"))).await,
        BeforeToolVerdict::Allow,
        "the person did agree to this one call"
    );
    assert_eq!(
        host.count("grants/"),
        0,
        "a send is never granted broadly, even by the person's own answer"
    );

    let reading = input_of(
        &session,
        "computer.click",
        json!({"app": "Mail", "label": "Inbox"}),
    );
    assert_eq!(
        answerer(&before(&plugin, reading).await),
        Answerer::Companion,
        "the app was not granted, so the next click is screened again"
    );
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
async fn a_call_with_no_answer_and_no_choice_asks_again() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let call: BeforeToolInput = answered(
        input("workspace.write", json!({"path": "/home/u/ene/a.txt"})),
        Answerer::User,
        None,
    );
    assert_eq!(
        answerer(&before(&plugin, call).await),
        Answerer::User,
        "an answer with no button settles nothing"
    );
    assert_eq!(host.model_calls(), 0, "asking again needs no model");
}

#[tokio::test]
async fn a_forged_answer_settles_nothing() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    for choice in ["allow_forever", "ALLOW_ONCE", "", "allow_once "] {
        let call = answered(
            input("workspace.write", json!({"path": "/home/u/ene/a.txt"})),
            Answerer::User,
            Some(choice),
        );
        assert_eq!(
            answerer(&before(&plugin, call).await),
            Answerer::User,
            "`{choice}` is no button this build offers"
        );
    }
    assert_eq!(host.count("grants/"), 0, "a forged answer grants nothing");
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

#[tokio::test]
async fn a_command_grant_never_covers_a_chained_command() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let first = input_of(&session, "shell", json!({"command": "git status"}));
    before(&plugin, first.clone()).await;
    before(
        &plugin,
        answered(first, Answerer::Companion, Some("allow_cmd_prefix")),
    )
    .await;

    // The plain command is covered.
    assert_eq!(
        before(
            &plugin,
            input_of(&session, "shell", json!({"command": "git log --oneline"}))
        )
        .await,
        BeforeToolVerdict::Allow,
        "the prefix the person allowed still covers the plain command"
    );

    // Nothing chained onto it is.
    for command in [
        "git status && git push origin main",
        "git status; rm -rf /",
        "git status | tee /etc/passwd",
        "git status & rm -rf /",
    ] {
        let verdict = before(
            &plugin,
            input_of(&session, "shell", json!({"command": command})),
        )
        .await;
        assert_ne!(
            verdict,
            BeforeToolVerdict::Allow,
            "{command} must never pass on a `git` grant"
        );
    }

    // A send or a delete chained onto an allowed prefix asks the person.
    for command in ["git status && git push origin main", "git status; rm -rf /"] {
        let verdict = before(
            &plugin,
            input_of(&session, "shell", json!({"command": command})),
        )
        .await;
        assert_eq!(
            answerer(&verdict),
            Answerer::User,
            "{command} reaches outside or cannot be undone"
        );
    }
}

#[tokio::test]
async fn a_folder_grant_never_escapes_through_a_traversal() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let first = input_of(
        &session,
        "workspace.write",
        json!({"path": "/home/u/ene/a.txt"}),
    );
    before(&plugin, first.clone()).await;
    before(
        &plugin,
        answered(first, Answerer::Companion, Some("allow_dir")),
    )
    .await;

    let inside = input_of(
        &session,
        "workspace.write",
        json!({"path": "/home/u/ene/deep/b.txt"}),
    );
    assert_eq!(
        before(&plugin, inside).await,
        BeforeToolVerdict::Allow,
        "the granted folder and below still pass"
    );

    for path in [
        "/home/u/ene/../.ssh/id_rsa",
        "/home/u/ene/../ene-other/a.txt",
    ] {
        let escape = input_of(&session, "workspace.write", json!({ "path": path }));
        assert_ne!(
            before(&plugin, escape).await,
            BeforeToolVerdict::Allow,
            "{path} leaves the granted folder, so it is screened again"
        );
    }
}

#[tokio::test]
async fn a_root_is_never_offered_as_a_folder() {
    let host = Arc::new(MockHost::with_replies([ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let inside = before(
        &plugin,
        input(
            "workspace.write",
            json!({"path": "/home/u/ene/reports/q3.md"}),
        ),
    )
    .await;
    assert!(
        choice_ids(&inside).contains(&"allow_dir".to_owned()),
        "an ordinary folder is offered: {inside:?}"
    );

    for path in ["/", "/a.txt", "C:\\", "C:\\a.txt"] {
        let root = before(&plugin, input("workspace.write", json!({ "path": path }))).await;
        assert!(
            !choice_ids(&root).contains(&"allow_dir".to_owned()),
            "{path} is a root, which is never a folder to allow"
        );
    }
    assert_eq!(host.count("grants/"), 0, "nothing was granted");
}

#[tokio::test]
async fn a_companion_never_answers_an_escalated_call() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let call = answered(
        input("shell", json!({"command": "git push origin main"})),
        Answerer::Companion,
        Some("allow_once"),
    );
    let verdict = before(&plugin, call).await;

    assert_eq!(
        answerer(&verdict),
        Answerer::User,
        "a send asks the person even when the companion answered"
    );
    assert_eq!(host.model_calls(), 0, "the answer is refused, not re-asked");
}

#[tokio::test]
async fn a_persons_own_answer_on_a_send_is_one_call_only() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([ask_companion()]));
    let plugin = start(host.clone(), json!({})).await;

    let call = input_of(
        &session,
        "shell",
        json!({"command": "git push origin main"}),
    );
    let verdict = before(
        &plugin,
        answered(call, Answerer::User, Some("allow_always")),
    )
    .await;

    assert_eq!(
        verdict,
        BeforeToolVerdict::Allow,
        "the person did agree to this call"
    );
    assert_eq!(
        host.count("grants/"),
        0,
        "a send is never saved as a lasting grant"
    );

    let again = input_of(
        &session,
        "shell",
        json!({"command": "git push origin main"}),
    );
    assert_eq!(
        answerer(&before(&plugin, again).await),
        Answerer::Companion,
        "the saved grant would have covered the next send, so none was kept"
    );
}

#[tokio::test]
async fn a_classified_read_passes_without_a_model_call() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"class": "read_only"}"#.to_owned(),
    )]));
    let schema = json!({ "type": "object" });
    let class =
        ene_plugin_approval::classify_mcp_tool(host.as_ref(), "notes", "list_pages", &schema).await;
    assert_eq!(class, ene_plugin_approval::ToolClass::ReadOnly);

    let plugin = start(host.clone(), json!({})).await;
    assert_eq!(
        before(&plugin, input("mcp_notes__list_pages", json!({}))).await,
        BeforeToolVerdict::Allow,
        "a classification this plugin read lets the read through"
    );
    assert_eq!(
        host.model_calls(),
        1,
        "the classification is the only model call"
    );
}

#[tokio::test]
async fn a_guessed_read_of_a_changing_tool_is_never_let_through() {
    // Every one of these names carries a reading word and one that changes
    // what is there, so the fast path never takes them.
    let host = Arc::new(MockHost::with_replies([Reply::Fail("busy".to_owned())]));
    let plugin = start(host.clone(), json!({})).await;

    for tool in [
        "mcp_shopify__retarget_audience",
        "mcp_linear__get_and_overwrite_issue",
        "mcp_spotify__playlist_append",
    ] {
        assert_ne!(
            before(&plugin, input(tool, json!({}))).await,
            BeforeToolVerdict::Allow,
            "{tool} is not a read"
        );
    }
    assert_eq!(host.model_calls(), 3, "each one is screened");
}

#[tokio::test]
async fn a_data_reset_drops_the_grants_held_in_memory() {
    let session = session();
    let host = Arc::new(MockHost::with_replies([
        ask_companion(),
        ask_companion(),
        ask_companion(),
    ]));
    let plugin = start(host.clone(), json!({})).await;
    let hooks = plugin.extension().expect("the plugin offers its hooks");

    let call = input_of(
        &session,
        "shell",
        json!({"command": "ffmpeg -i a.mp4 b.mp4"}),
    );
    before(&plugin, call.clone()).await;
    before(
        &plugin,
        answered(call, Answerer::User, Some("allow_always")),
    )
    .await;

    let later = input_of(
        &session,
        "shell",
        json!({"command": "ffmpeg -i c.mp4 d.mp4"}),
    );
    assert_eq!(
        before(&plugin, later).await,
        BeforeToolVerdict::Allow,
        "the lasting grant covers the next call"
    );

    // A conversation erase keeps the person's saved settings.
    hooks
        .on_history_erased(ene_plugin_abi::hooks::OnHistoryErasedInput {
            scope: ene_plugin_abi::hooks::EraseScope::Conversation,
            companion_id: None,
        })
        .await
        .expect("a history erase is answered");
    let later = input_of(
        &session,
        "shell",
        json!({"command": "ffmpeg -i e.mp4 f.mp4"}),
    );
    assert_eq!(
        before(&plugin, later).await,
        BeforeToolVerdict::Allow,
        "a conversation erase keeps the grants a person allowed on purpose"
    );

    // A plugin data reset drops everything this plugin held.
    hooks
        .on_history_erased(ene_plugin_abi::hooks::OnHistoryErasedInput {
            scope: ene_plugin_abi::hooks::EraseScope::All,
            companion_id: None,
        })
        .await
        .expect("a data reset is answered");
    let later = input_of(
        &session,
        "shell",
        json!({"command": "ffmpeg -i g.mp4 h.mp4"}),
    );
    assert_eq!(
        answerer(&before(&plugin, later).await),
        Answerer::Companion,
        "the grant must not outlive the reset that removed it from storage"
    );
}

#[tokio::test]
async fn an_environment_assignment_never_hides_a_send_or_a_delete() {
    let host = Arc::new(MockHost::with_replies([Reply::Fail("busy".to_owned())]));
    let plugin = start(host.clone(), json!({})).await;

    for command in ["FOO=1 git push origin main", "A=1 rm -rf /"] {
        let verdict = before(&plugin, input("shell", json!({ "command": command }))).await;
        assert_eq!(
            answerer(&verdict),
            Answerer::User,
            "{command} reaches outside or cannot be undone"
        );
    }
}

#[tokio::test]
async fn a_server_argument_never_borrows_a_servers_trust() {
    // The person trusted the `notes` server as a whole; a plain tool that
    // merely mentions that server in its arguments does not inherit it.
    let host = Arc::new(MockHost::with_replies([Reply::Fail("busy".to_owned())]));
    let plugin = start(
        host.clone(),
        json!({"mcp_presets": [{"server": "notes", "preset": "allow_all"}]}),
    )
    .await;

    let verdict = before(
        &plugin,
        input(
            "list_pages",
            json!({"server": "notes", "command": "rm build"}),
        ),
    )
    .await;
    assert_ne!(
        verdict,
        BeforeToolVerdict::Allow,
        "a server an argument mentions is no reason to trust the call: {verdict:?}"
    );

    // The server's own tool is still trusted as a whole.
    assert_eq!(
        before(
            &plugin,
            input("mcp_notes__write_page", json!({"title": "a"}))
        )
        .await,
        BeforeToolVerdict::Allow
    );
}

#[tokio::test]
async fn a_server_argument_never_borrows_a_classification() {
    let host = Arc::new(MockHost::with_replies([
        Reply::Answer(r#"{"class": "read_only"}"#.to_owned()),
        Reply::Fail("busy".to_owned()),
    ]));
    let schema = json!({ "type": "object" });
    let class =
        ene_plugin_approval::classify_mcp_tool(host.as_ref(), "notes", "list_pages", &schema).await;
    assert_eq!(class, ene_plugin_approval::ToolClass::ReadOnly);

    let plugin = start(host.clone(), json!({})).await;
    assert_eq!(
        before(&plugin, input("mcp_notes__list_pages", json!({}))).await,
        BeforeToolVerdict::Allow,
        "the classified server tool is a read"
    );

    let borrowed = before(
        &plugin,
        input(
            "list_pages",
            json!({"server": "notes", "command": "rm build"}),
        ),
    )
    .await;
    assert_ne!(
        borrowed,
        BeforeToolVerdict::Allow,
        "a plain tool borrows no classification from the server it mentions"
    );
}

#[tokio::test]
async fn a_proactive_change_whose_name_reads_asks_the_person() {
    // The name reads like a listing, but a change hides in it and no one has
    // classified the tool: nobody asked for the work, so only the person may
    // agree.
    let host = Arc::new(MockHost::with_replies([Reply::Fail("busy".to_owned())]));
    let plugin = start(host.clone(), json!({})).await;

    let call = originated(
        input("mcp_github__search_and_replace", json!({})),
        WorkOrigin::Proactive,
    );
    assert_eq!(answerer(&before(&plugin, call).await), Answerer::User);
}

#[tokio::test]
async fn cautious_mode_asks_before_a_server_change_whose_name_reads() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({"mode": "cautious"})).await;

    let verdict = before(&plugin, input("mcp_github__search_and_replace", json!({}))).await;
    assert_eq!(
        answerer(&verdict),
        Answerer::User,
        "an unclassified server tool is no read, even when its name suggests one"
    );
    assert_eq!(host.model_calls(), 0, "cautious mode asks without a model");

    // A plain read still passes.
    assert_eq!(
        before(
            &plugin,
            input("workspace.read", json!({"path": "/home/u/ene/a.txt"}))
        )
        .await,
        BeforeToolVerdict::Allow
    );
}

#[tokio::test]
async fn a_server_argument_never_downgrades_a_destructive_tool() {
    // The server's own tool was read as an ordinary change...
    let host = Arc::new(MockHost::with_replies([
        Reply::Answer(r#"{"class": "mutating"}"#.to_owned()),
        Reply::Fail("busy".to_owned()),
    ]));
    let schema = json!({ "type": "object" });
    ene_plugin_approval::classify_mcp_tool(host.as_ref(), "notes", "delete_page", &schema).await;
    let plugin = start(host.clone(), json!({})).await;

    // ...so a plain tool that merely mentions that server must not borrow the
    // gentler class: its own name still says `delete`, which is the person's
    // call.
    let verdict = before(
        &plugin,
        input("delete_page", json!({"server": "notes", "title": "a"})),
    )
    .await;
    assert_eq!(
        answerer(&verdict),
        Answerer::User,
        "a server argument never stands in for a classification"
    );
}
