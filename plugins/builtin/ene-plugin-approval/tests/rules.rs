//! The fast static stage through the `before_tool` hook: the modes, the person's
//! rules, the answers a card can settle, and what an answer grants.

mod support;

use ene_domain::safety::Answerer;
use ene_domain::types::{Risk, WorkOrigin};
use ene_plugin_abi::descriptor::{DataClass, HookEvent};
use ene_plugin_abi::hooks::{BeforeToolVerdict, EraseScope, OnHistoryErasedInput};
use ene_plugin_abi::host::{Extension, HostPlugin};
use ene_plugin_approval::ApprovalPlugin;
use serde_json::{Map, Value, json};
use support::*;

fn rule(effect: &str, pattern: &str) -> Value {
    json!({ "effect": effect, "tool": "shell", "pattern": pattern })
}

fn denied(verdict: &BeforeToolVerdict) -> bool {
    matches!(verdict, BeforeToolVerdict::Deny { .. })
}

#[tokio::test]
async fn an_allow_rule_that_names_the_call_passes_it_and_no_broader_one_does() {
    let host = host();
    let rules = json!({ "rules": [rule("allow", "git *"), rule("allow", "git push *")] });
    let named = start(host.clone(), rules).await;
    assert!(allowed(&named, shell("git push origin main")).await);
    assert_eq!(host.model_calls(), 0);

    let broad = json!({ "rules": [rule("allow", "git *")] });
    let broad = start(host.clone(), broad).await;
    let push = shell("git push origin main");
    assert_eq!(asks(&broad, push).await, Answerer::User);
    assert_eq!(host.model_calls(), 1); // `git *` names no send, however broad

    // A rule names one tool exactly, never a family of them, so a wildcard over
    // an MCP server's tools still leaves its send to the person.
    let family = json!({ "rules": [{ "effect": "allow", "tool": "mcp_mail__*" }] });
    let family = start(host.clone(), family).await;
    let send = input("mcp_mail__send_message", json!({}));
    assert_eq!(asks(&family, send).await, Answerer::User);
}

#[tokio::test]
async fn a_refusal_is_final_in_every_mode_and_against_any_answer() {
    let host = host();
    let main = shell("git push origin main");
    for mode in ["auto", "allow_all"] {
        let settings = json!({ "mode": mode, "rules": [rule("deny", "git push *")] });
        let plugin = start(host.clone(), settings).await;
        let call = answered(main.clone(), Answerer::User, Some("allow_once"));
        assert!(denied(&before(&plugin, call).await), "{mode}");
    }
    assert_eq!(host.model_calls(), 0, "no model is asked about a veto");

    let plugin = start(host.clone(), json!({})).await;
    let refused = answered(write("/home/u/ene/a.txt"), Answerer::User, Some("deny"));
    assert!(denied(&before(&plugin, refused).await));
    assert_eq!(host.count("grants/"), 0, "a refusal grants nothing");
}

#[tokio::test]
async fn a_deny_rule_beats_an_ask_rule_and_an_ask_rule_beats_an_allow_rule() {
    let host = host();
    let rules = [
        rule("allow", "make *"),
        rule("ask", "make *"),
        rule("deny", "make install"),
    ];
    let plugin = start(host.clone(), json!({ "rules": rules })).await;
    assert!(denied(&before(&plugin, shell("make install")).await));
    assert_eq!(asks(&plugin, shell("make test")).await, Answerer::User);

    // An unreadable item beside it costs only itself.
    let only_deny = json!({ "rules": [{ "effect": "nah" }, 7, rule("deny", "scp *")] });
    let only_deny = start(host.clone(), only_deny).await;
    assert!(denied(&before(&only_deny, shell("scp a h:b")).await));
    assert!(!allowed(&only_deny, shell("npm run build")).await); // no rule names it
}

#[tokio::test]
async fn a_scope_rule_covers_its_folder_but_never_a_send() {
    let host = answering([says("ask_user")]);
    let scope = json!({ "rules": [{ "effect": "allow", "scope": "/home/u/ene" }] });
    let plugin = start(host.clone(), scope).await;
    assert!(allowed(&plugin, write("/home/u/ene/a.txt")).await);
    assert_eq!(host.model_calls(), 0);

    let send = json!({ "command": "git push", "path": "/home/u/ene/a.txt" });
    let send = asks(&plugin, input("shell", send)).await;
    assert_eq!(send, Answerer::User); // a folder scope is no ground for a send
    assert_eq!(host.model_calls(), 1, "the send is still screened");
}

#[tokio::test]
async fn a_declared_read_costs_no_model_call_and_a_name_alone_is_no_read() {
    let (host, plugin) = started_with(answering([says("allow")])).await;
    let read = || declaring("workspace.write", Risk::ReadOnly);
    let path = write("/home/u/ene/a.txt");

    assert!(allowed(&plugin, declares(path.clone(), read())).await);
    assert_eq!(host.model_calls(), 0, "a read costs no model call");
    assert!(allowed(&plugin, path).await);
    assert_eq!(host.model_calls(), 1, "a name alike is no declaration");

    let broken = json!({ "mode": "sometimes", "rules": ["not a rule"], "mcp_presets": [1] });
    let plugin = start(host.clone(), broken).await;
    assert!(allowed(&plugin, declares(write("/x.txt"), read())).await); // it falls back
}

#[tokio::test]
async fn the_allow_all_mode_lets_everything_but_an_explicit_rule_through() {
    let host = host();
    let settings = json!({ "mode": "allow_all", "rules": [rule("ask", "curl *")] });
    let plugin = start(host.clone(), settings).await;

    let click = json!({ "app": "Mail", "label": "Pay now" });
    let calls = [
        originated(shell("git push origin main"), WorkOrigin::Proactive),
        shell("rm -rf build"),
        input("computer.click", click),
        write("/etc/hosts"),
    ];
    for call in calls {
        assert!(allowed(&plugin, call).await);
    }
    assert_eq!(host.model_calls(), 0);
    assert_eq!(asks(&plugin, shell("curl https://x")).await, Answerer::User);
}

#[tokio::test]
async fn the_cautious_mode_asks_the_person_for_a_change_and_passes_a_read() {
    let host = classifying(host(), "mutating");
    let plugin = start(host.clone(), json!({ "mode": "cautious" })).await;
    let read = declaring("workspace.write", Risk::ReadOnly);
    assert!(allowed(&plugin, declares(write("/home/u/ene/a.txt"), read)).await);

    let tool = "mcp_github__search_and_replace";
    for call in [write("/home/u/ene/a.txt"), input(tool, json!({}))] {
        let verdict = before(&plugin, call).await;
        assert!(matches!(verdict, BeforeToolVerdict::Ask(_))); // a change asks
        assert_eq!(choice_ids(&verdict), vec!["allow_once", "deny"]); // cautious reads no scope
    }
    assert_eq!(host.model_calls(), 1, "only the class was asked for");
}

#[tokio::test]
async fn a_trusted_mcp_server_passes_and_a_careful_one_asks_the_person() {
    let host = classifying(host(), "mutating");
    let trusted = json!({ "mcp_presets": [{ "server": "github", "preset": "allow_all" }] });
    let plugin = start(host.clone(), trusted).await;
    let message = input("mcp_github__send_message", json!({}));
    assert!(allowed(&plugin, message).await); // a trusted server is not screened

    let careful = json!({ "mcp_presets": [{ "server": "github", "preset": "cautious" }] });
    let plugin = start(host.clone(), careful).await;
    let change = input("mcp_github__create_issue", json!({}));
    assert_eq!(asks(&plugin, change).await, Answerer::User);
    assert_eq!(classifications(&host), 1, "the class says it is no read");
}

#[tokio::test]
async fn a_server_argument_never_borrows_the_servers_trust_or_class() {
    let host = classifying(answering([says("ask_companion")]), "read_only");
    let trusted = json!({ "mcp_presets": [{ "server": "notes", "preset": "allow_all" }] });
    let plugin = start(host.clone(), trusted).await;
    let borrowed = || json!({ "server": "notes", "command": "npm run build" });

    assert!(!allowed(&plugin, input("read_page", borrowed())).await); // no trust
    assert!(allowed(&plugin, input("mcp_notes__write_page", json!({}))).await);

    let unnamed = start(host, json!({})).await;
    assert!(!allowed(&unnamed, input("read_page", borrowed())).await); // no class
    let delete = json!({ "server": "notes", "title": "a" });
    let who = asks(&unnamed, input("delete_page", delete)).await;
    assert_eq!(who, Answerer::User);
}

#[tokio::test]
async fn only_a_button_the_card_offered_settles_anything() {
    let host = host();
    let factory = ApprovalPlugin::new();
    let plugin = factory.start_session(host.context(), Map::new());
    let path = write("/home/u/ene/a.txt");
    for choice in [None, Some("allow_forever"), Some("ALLOW_ONCE"), Some("")] {
        let call = answered(path.clone(), Answerer::User, choice);
        assert_eq!(asks(&plugin, call).await, Answerer::User); // no button of that name
    }
    // A send offers no app-wide grant, so an answer with one asks again.
    let press = json!({ "app": "Mail", "label": "Send" });
    let send = answered(
        input("computer.click", press),
        Answerer::User,
        Some("allow_scope"),
    );
    assert_eq!(asks(&plugin, send).await, Answerer::User);
    assert_eq!(host.count("grants/"), 0, "a forged answer grants nothing");
    assert_eq!(host.model_calls(), 0, "asking again needs no model");

    // A rule that asks reads no grant, and the companion may not settle it.
    let asking = start(host.clone(), json!({ "rules": [rule("ask", "*")] })).await;
    let asked = before(&asking, shell("make install")).await;
    assert_eq!(choice_ids(&asked), vec!["allow_once", "deny"]);
    let install = shell("make install");
    let by_companion = answered(install, Answerer::Companion, Some("allow_once"));
    assert_eq!(asks(&asking, by_companion).await, Answerer::User); // the person asked
    let by_person = answered(shell("make install"), Answerer::User, Some("allow_once"));
    assert!(allowed(&asking, by_person).await);

    // A rule added after the card was shown still asks the person: a settings
    // reload starts a new session from the same factory, grants included.
    let late = answered(
        shell("make install"),
        Answerer::Companion,
        Some("allow_scope"),
    );
    let settings = settings_of(&json!({ "rules": [rule("ask", "*")] }));
    let reloaded = factory.start_session(host.context(), settings);
    assert_eq!(asks(&reloaded, late).await, Answerer::User); // the rule now speaks
}

#[tokio::test]
async fn answering_a_scope_grants_the_folder_and_never_the_paths_that_leave_it() {
    let session = session();
    let (host, plugin) =
        started_with(answering([says("ask_companion"), says("ask_companion")])).await;
    let call = |path: &str| input_of(&session, "workspace.write", json!({ "path": path }));

    let asked = before(&plugin, call("/home/u/ene/reports/q3.md")).await;
    let offered = vec!["allow_once", "allow_scope", "always_allow", "deny"];
    assert_eq!(choice_ids(&asked), offered);
    let first = call("/home/u/ene/reports/q3.md");
    let scoped = answered(first, Answerer::Companion, Some("allow_scope"));
    assert!(allowed(&plugin, scoped).await);
    assert!(allowed(&plugin, call("/home/u/ene/reports/notes/today.md")).await);
    assert_eq!(host.model_calls(), 1, "the grant costs no model call");

    let who = asks(&plugin, call("/home/u/other/a.md")).await;
    assert_eq!(who, Answerer::Companion);
    let climbing = [
        "/home/u/ene/reports/../.ssh/id_rsa",
        "/home/u/ene/reports/../r2/a",
    ];
    for path in climbing {
        assert!(!allowed(&plugin, call(path)).await); // every climbing path leaves it
    }
    for path in ["/", "/a.txt", "C:\\", "C:\\a.txt"] {
        let root = before(&plugin, call(path)).await;
        let offered = choice_ids(&root).contains(&"allow_scope".to_owned());
        assert!(!offered, "{path} is a root");
    }
}

#[tokio::test]
async fn a_command_grant_passes_the_command_but_not_its_chained_or_sending_form() {
    let session = session();
    let (host, plugin) = started_with(answering([says("ask_companion"), says("ask_user")])).await;
    let call = |command: &str| input_of(&session, "shell", json!({ "command": command }));

    let first = call("npm run build");
    before(&plugin, first.clone()).await;
    let scoped = answered(first, Answerer::Companion, Some("allow_scope"));
    assert!(allowed(&plugin, scoped).await);
    assert!(allowed(&plugin, call("npm test")).await);
    assert_eq!(host.model_calls(), 1, "the same command program passes");
    let who = asks(&plugin, call("git push origin main")).await;
    assert_eq!(who, Answerer::User);
    assert_eq!(host.model_calls(), 2, "git push still reaches the model");

    let elsewhere = input_of(
        &support::session(),
        "shell",
        json!({ "command": "npm test" }),
    );
    before(&plugin, elsewhere).await;
    assert_eq!(host.model_calls(), 3); // another work session starts from no grant

    let git = call("git status");
    before(&plugin, git.clone()).await;
    let scoped = answered(git, Answerer::Companion, Some("allow_scope"));
    before(&plugin, scoped).await;
    let commands = [
        "git log",
        "git status && git push",
        "git status | tee out",
        "(git log)",
        "(git status)",
    ];
    for command in commands {
        let covered = allowed(&plugin, call(command)).await;
        assert_eq!(covered, command == "git log"); // only `git log`
    }
}

#[tokio::test]
async fn a_lasting_grant_is_only_saved_for_the_person_and_names_what_it_covers() {
    let session = session();
    let (host, plugin) = started().await;
    let call = |command: &str| input_of(&session, "shell", json!({ "command": command }));

    let lasting = answered(
        call("ffmpeg -i a.mp4 b.mp4"),
        Answerer::Companion,
        Some("always_allow"),
    );
    assert!(allowed(&plugin, lasting).await); // the answer passes this one call
    assert_eq!(host.count("grants/"), 0, "only the person saves a grant");

    let send = answered(
        call("git push origin main"),
        Answerer::User,
        Some("always_allow"),
    );
    assert!(allowed(&plugin, send).await);
    let class = host.class("grants/command/git push");
    assert_eq!(class, Some(DataClass::Settings));

    let restarted = start(host.clone(), json!({})).await;
    assert!(allowed(&restarted, call("git push origin other")).await);
    assert_eq!(host.model_calls(), 0, "the named send survives a restart");
    assert_eq!(asks(&restarted, call("rm -rf /")).await, Answerer::User); // no delete
}

#[tokio::test]
async fn a_send_on_a_screen_offers_once_and_nothing_broader() {
    let session = session();
    let (host, plugin) = started_with(answering([says("ask_user"), says("ask_companion")])).await;
    let click = |label: &str| input_of(&session, "computer.click", json!({ "label": label }));

    let asked = before(&plugin, click("Send")).await;
    assert_eq!(choice_ids(&asked), vec!["allow_once", "deny"]); // nothing wider
    let once = answered(click("Send"), Answerer::User, Some("allow_once"));
    assert!(allowed(&plugin, once).await);
    assert_eq!(host.count("grants/"), 0, "a send grants nothing");
    assert_eq!(asks(&plugin, click("Inbox")).await, Answerer::Companion); // screened again

    // A rule for the control's own tool names no press: only the label it
    // carries does, so the button that sends is still the person's call.
    let app_only =
        json!({ "rules": [{ "effect": "allow", "tool": "computer.click", "pattern": "Mail" }] });
    let ruled = start(host.clone(), app_only).await;
    assert_eq!(asks(&ruled, click("Send")).await, Answerer::User);
}

#[tokio::test]
async fn a_server_grant_passes_its_ordinary_tools_only() {
    let session = session();
    let (_, plugin) = started_with(classifying(
        answering([says("ask_companion"), says("ask_user")]),
        "mutating",
    ))
    .await;
    let call = |tool: &str| input_of(&session, tool, json!({ "title": "a" }));

    let first = call("mcp_notes__create_page");
    before(&plugin, first.clone()).await;
    let scoped = answered(first, Answerer::Companion, Some("allow_scope"));
    before(&plugin, scoped).await;
    assert!(allowed(&plugin, call("mcp_notes__create_page")).await);
    let who = asks(&plugin, call("mcp_notes__delete_page")).await;
    assert_eq!(who, Answerer::User);
}

#[tokio::test]
async fn a_companion_never_settles_an_escalated_call() {
    let (_, plugin) = started_with(answering([busy()])).await;
    let send = answered(shell("git push"), Answerer::Companion, Some("allow_once"));
    assert_eq!(asks(&plugin, send).await, Answerer::User); // a send asks the person
    for command in ["FOO=1 git push", "A=1 rm -rf /"] {
        assert_eq!(asks(&plugin, shell(command)).await, Answerer::User);
    }
}

#[tokio::test]
async fn a_data_reset_drops_the_scopes_held_in_memory() {
    let session = session();
    let (_, plugin) = started_with(answering([says("ask_companion")])).await;
    let later = || {
        input_of(
            &session,
            "shell",
            json!({ "command": "ffmpeg -i c.mp4 d.mp4" }),
        )
    };

    let first = input_of(
        &session,
        "shell",
        json!({ "command": "ffmpeg -i a.mp4 b.mp4" }),
    );
    before(&plugin, first.clone()).await;
    let scoped = answered(first, Answerer::Companion, Some("allow_scope"));
    before(&plugin, scoped).await;
    assert!(allowed(&plugin, later()).await); // the scope covers the next call

    let erase = |scope| OnHistoryErasedInput {
        scope,
        companion_id: None,
    };
    plugin
        .on_history_erased(erase(EraseScope::Conversation))
        .await
        .expect("erased");
    assert!(allowed(&plugin, later()).await); // a conversation erase keeps them
    plugin
        .on_history_erased(erase(EraseScope::All))
        .await
        .expect("reset");
    assert_eq!(asks(&plugin, later()).await, Answerer::Companion); // nothing outlives a reset
}

#[tokio::test]
async fn a_proactive_change_of_a_name_that_reads_asks_the_person() {
    let (_, plugin) = started_with(classifying(answering([busy()]), "mutating")).await;
    let call = input("mcp_github__search_and_replace", json!({}));
    let call = originated(call, WorkOrigin::Proactive);
    assert_eq!(asks(&plugin, call).await, Answerer::User); // nobody asked for this work
}

#[tokio::test]
async fn a_denied_tool_is_never_classified() {
    let host = classifying(host(), "read_only");
    let rules = json!({ "rules": [{ "effect": "deny", "tool": "mcp_notes__delete_page" }] });
    let plugin = start(host.clone(), rules).await;
    let denied = before(&plugin, input("mcp_notes__delete_page", json!({}))).await;
    assert!(matches!(denied, BeforeToolVerdict::Deny { .. }));
    assert_eq!(classifications(&host), 0, "a refusal asks no model");
}

#[test]
fn the_kernel_fails_closed_without_the_tool_hook() {
    let hooks = ApprovalPlugin::new().descriptor().hooks;
    let screening = hooks
        .iter()
        .find(|hook| hook.event == HookEvent::BeforeTool);
    assert!(screening.is_some_and(|hook| hook.critical));
}

#[tokio::test]
async fn the_session_used_longest_ago_is_the_one_whose_grants_are_forgotten() {
    let (host, plugin) = started().await;
    host.take_language_down();
    let sessions: Vec<_> = (0..65).map(|_| session()).collect();
    let make = |at: usize| input_of(&sessions[at], "shell", json!({ "command": "make x" }));
    for at in 0..65 {
        if at == 64 {
            assert!(allowed(&plugin, make(0)).await); // used again, so it stays
        }
        let scoped = answered(make(at), Answerer::User, Some("allow_scope"));
        assert!(allowed(&plugin, scoped).await);
    }
    assert!(allowed(&plugin, make(0)).await);
    assert!(!allowed(&plugin, make(1)).await);
}
