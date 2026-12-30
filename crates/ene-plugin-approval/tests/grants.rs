//! The grants a person allowed for good, through the plugin's own actions: what
//! is listed, what can be taken back, and what an answer saved earlier is still
//! worth.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use std::sync::Arc;

use ene_domain::safety::Answerer;
use ene_plugin_abi::hooks::{BeforeToolInput, BeforeToolVerdict};
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_approval::ApprovalPlugin;
use serde_json::{Value, json};
use support::{MockHost, Reply, answered, input, session, start};

/// Runs one call through the plugin's `before_tool` hook.
async fn before(plugin: &ApprovalPlugin, input: BeforeToolInput) -> BeforeToolVerdict {
    plugin
        .extension()
        .expect("the plugin offers its hooks")
        .before_tool(input)
        .await
        .expect("the hook never fails a call")
}

/// One action of the plugin.
async fn action(plugin: &ApprovalPlugin, name: &str, params: Value) -> anyhow::Result<Value> {
    plugin
        .extension()
        .expect("the plugin offers its actions")
        .invoke_action(name, params)
        .await
}

/// The grants the plugin lists.
async fn listed(plugin: &ApprovalPlugin) -> Vec<Value> {
    let response = action(plugin, "grants.list", json!({}))
        .await
        .expect("the grants are readable");
    response
        .get("grants")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Answers one send with "always allow", so a lasting grant is saved.
async fn lasting_grant(plugin: &ApprovalPlugin) {
    let call = input("shell", json!({"command": "git push origin main"}));
    before(plugin, answered(call, Answerer::User, Some("always_allow"))).await;
}

#[tokio::test]
async fn a_last_send_grant_is_listed_with_the_operation_it_names() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;
    lasting_grant(&plugin).await;

    let grants = listed(&plugin).await;
    assert_eq!(grants.len(), 1, "{grants:?}");
    assert_eq!(grants[0]["kind"], json!("command"));
    assert_eq!(grants[0]["value"], json!("git push"));
    assert_eq!(grants[0]["id"], json!("command/git push"));
    assert!(
        grants[0]["created_at"].as_str().is_some(),
        "the list says when it was allowed: {grants:?}"
    );
}

#[tokio::test]
async fn a_grant_the_person_takes_back_is_forgotten_at_once() {
    let host = Arc::new(MockHost::with_replies([Reply::Fail("busy".to_owned())]));
    let plugin = start(host.clone(), json!({})).await;
    lasting_grant(&plugin).await;

    // The named send passes while the grant is there.
    assert_eq!(
        before(
            &plugin,
            input("shell", json!({"command": "git push origin main"}))
        )
        .await,
        BeforeToolVerdict::Allow
    );
    assert_eq!(host.model_calls(), 0);

    let removed = action(&plugin, "grants.delete", json!({"id": "command/git push"}))
        .await
        .expect("the grant is removable");
    assert_eq!(removed["removed"], json!(true));
    assert!(
        host.get("grants/command/git push").is_none(),
        "the stored grant is gone: {:?}",
        host.keys()
    );
    assert!(listed(&plugin).await.is_empty());

    // The same send is screened again straight away.
    let verdict = before(
        &plugin,
        input("shell", json!({"command": "git push origin main"})),
    )
    .await;
    assert!(
        matches!(verdict, BeforeToolVerdict::Ask(_)),
        "the removed grant is forgotten in memory too: {verdict:?}"
    );
    assert_eq!(host.model_calls(), 1);
}

#[tokio::test]
async fn an_unknown_grant_id_is_refused() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    for id in ["", "command", "sometimes/x"] {
        let error = action(&plugin, "grants.delete", json!({ "id": id }))
            .await
            .expect_err("a bad grant id is refused");
        assert!(error.to_string().contains(id), "{error}");
    }
}

#[tokio::test]
async fn a_grant_an_earlier_run_saved_is_listed_and_honoured() {
    let host = Arc::new(MockHost::new());
    host.seed(
        "grants/dir//home/u/ene",
        json!({"kind": "dir", "value": "/home/u/ene", "created_at": "2024-01-01T00:00:00Z"}),
    );
    host.seed(
        "grants/server/notes",
        json!({"kind": "server", "value": "notes", "created_at": "2024-01-01T00:00:00Z"}),
    );
    let plugin = start(host.clone(), json!({})).await;

    let grants = listed(&plugin).await;
    assert_eq!(grants.len(), 2, "{grants:?}");
    assert_eq!(
        before(
            &plugin,
            input("workspace.write", json!({"path": "/home/u/ene/a.txt"}))
        )
        .await,
        BeforeToolVerdict::Allow,
        "a folder grant from the present format still covers its folder"
    );
    assert_eq!(host.model_calls(), 0);
}

#[tokio::test]
async fn an_unknown_action_still_says_so() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let error = action(&plugin, "grants.erase", json!({}))
        .await
        .expect_err("an unknown action is refused");
    assert!(error.to_string().contains("grants.erase"), "{error}");
}

#[tokio::test]
async fn a_session_grant_is_not_listed_because_it_is_not_saved() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "ask_companion"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;
    let session = session();

    let call = support::input_of(
        &session,
        "workspace.write",
        json!({"path": "/home/u/ene/a.txt"}),
    );
    before(&plugin, call.clone()).await;
    before(
        &plugin,
        answered(call, Answerer::Companion, Some("allow_scope")),
    )
    .await;

    assert!(
        listed(&plugin).await.is_empty(),
        "a scope for this work is memory only"
    );
}

#[tokio::test]
async fn a_lasting_grant_covers_no_more_than_the_command_the_card_showed() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    // Each pair is the command the person allowed and a command that would be
    // wider than what they saw on the card.
    for (allowed, wider) in [
        ("rm -r build", "rm -r build /home/u/Documents"),
        ("rm build -r", "rm build /home/u/Documents -r"),
        ("scp a.txt me@h:", "scp a.txt evil@h:"),
        ("rm -r 'my build'", "rm -r my build"),
        ("gh pr create --fill", "gh pr merge 3"),
    ] {
        let call = input("shell", json!({ "command": allowed }));
        before(
            &plugin,
            answered(call, Answerer::User, Some("always_allow")),
        )
        .await;

        assert_eq!(
            before(&plugin, input("shell", json!({ "command": allowed }))).await,
            BeforeToolVerdict::Allow,
            "`{allowed}` is what the person allowed"
        );
        assert_ne!(
            before(&plugin, input("shell", json!({ "command": wider }))).await,
            BeforeToolVerdict::Allow,
            "`{wider}` is wider than the card showed"
        );
    }
    assert_eq!(host.model_calls(), 5, "each wider command is screened");
}

#[tokio::test]
async fn the_card_says_whether_it_allows_a_prefix_or_one_command() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let group = before(&plugin, input("shell", json!({"command": "git push"}))).await;
    assert!(
        support::choice_detail(&group, "always_allow").contains("Commands starting with"),
        "a group names the commands that start with it: {:?}",
        support::choice_detail(&group, "always_allow")
    );

    let exact = before(&plugin, input("shell", json!({"command": "rm -r build"}))).await;
    assert!(
        support::choice_detail(&exact, "always_allow").contains("Only this exact command"),
        "a whole command says so, so nobody allows more than they read: {:?}",
        support::choice_detail(&exact, "always_allow")
    );
}

#[tokio::test]
async fn a_grant_that_never_existed_is_never_reported_as_removed() {
    let host = Arc::new(MockHost::new());
    let plugin = start(host.clone(), json!({})).await;

    let error = action(&plugin, "grants.delete", json!({"id": "command/git push"}))
        .await
        .expect_err("there is no such grant");
    assert!(error.to_string().contains("not found"), "{error}");
    assert!(
        !error.to_string().contains("removed"),
        "nothing was removed: {error}"
    );
}
