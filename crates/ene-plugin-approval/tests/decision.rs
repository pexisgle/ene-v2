//! Stage 2, driven through the `before_tool` hook: what the decision model is
//! asked, what its answer becomes, and what happens when it does not answer.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use std::sync::Arc;

use ene_domain::safety::Answerer;
use ene_domain::types::{ModelPriority, WorkOrigin};
use ene_plugin_abi::hooks::{BeforeToolInput, BeforeToolVerdict};
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_abi::model::Effort;
use ene_plugin_approval::{ApprovalPlugin, ToolClass, classify_mcp_tool};
use serde_json::json;
use support::{MockHost, Reply, input, originated, start};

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

/// One call that has to be screened: a write inside no allowed scope.
fn screened() -> BeforeToolInput {
    input("workspace.write", json!({"path": "/home/u/ene/report.md"}))
}

#[tokio::test]
async fn the_model_is_asked_through_the_plugins_own_slot_and_low_effort() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "allow"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    before(&plugin, screened()).await;

    let requests = host.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.model, "approval.decision", "the plugin's own slot");
    assert_eq!(
        request.reasoning,
        Some(Effort::Low),
        "the quickest screening"
    );
    assert_eq!(request.priority, ModelPriority::Interactive);
    assert!(request.tools.is_empty(), "screening never calls a tool");
    let schema = request
        .output_schema
        .as_ref()
        .expect("the answer's shape is asked for");
    assert_eq!(
        schema["properties"]["verdict"]["enum"],
        json!(["allow", "ask_companion", "ask_user", "deny"]),
        "the four verdicts it may answer with"
    );
}

#[tokio::test]
async fn a_verdict_of_allow_lets_the_call_through() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "allow", "reason": "asked for it"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    assert_eq!(before(&plugin, screened()).await, BeforeToolVerdict::Allow);
}

#[tokio::test]
async fn a_verdict_of_ask_companion_asks_the_head() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "ask_companion", "reason": "unclear from the conversation"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(&plugin, screened()).await;
    assert_eq!(answerer(&verdict), Answerer::Companion);
    match verdict {
        BeforeToolVerdict::Ask(ask) => {
            assert!(
                !ask.choices.is_empty(),
                "the card can still be answered once"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_verdict_of_ask_user_asks_the_person() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "ask_user", "reason": "this sends an invoice"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    assert_eq!(
        answerer(&before(&plugin, screened()).await),
        Answerer::User,
        "the person's own answer is required"
    );
}

#[tokio::test]
async fn a_verdict_of_deny_refuses_with_its_reason() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "deny", "reason": "that would overwrite the only copy"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(&plugin, screened()).await;
    assert!(
        matches!(verdict, BeforeToolVerdict::Deny { ref reason } if reason.contains("only copy")),
        "{verdict:?}"
    );
}

#[tokio::test]
async fn the_prompt_carries_the_policy_the_turns_and_the_arguments() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "allow"}"#.to_owned(),
    )]));
    let plugin = start(
        host.clone(),
        json!({"policy_note": "the work folder is mine to tidy"}),
    )
    .await;

    before(&plugin, screened()).await;

    let prompt = host.last_prompt();
    assert!(
        prompt.contains("the work folder is mine to tidy"),
        "{prompt}"
    );
    assert!(prompt.contains("tidy the report folder"), "the goal");
    assert!(prompt.contains("please send the report"), "the last turn");
    assert!(prompt.contains("workspace.write"), "the tool");
    assert!(prompt.contains("report.md"), "the arguments");
    assert!(
        prompt.contains("the folder lists three drafts"),
        "the observation"
    );
    assert!(
        prompt.contains("ask_companion"),
        "the shape of the answer: {prompt}"
    );
}

#[tokio::test]
async fn a_secret_in_the_arguments_never_reaches_the_model() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "allow"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    before(
        &plugin,
        input(
            "workspace.write",
            json!({"path": "/home/u/ene/.env", "body": "api_key=abcdef123456"}),
        ),
    )
    .await;

    let prompt = host.last_prompt();
    assert!(!prompt.contains("abcdef123456"), "{prompt}");
    assert!(prompt.contains("api_key=[redacted]"), "{prompt}");
}

#[tokio::test]
async fn a_model_that_fails_asks_the_head_instead_of_refusing() {
    let host = Arc::new(MockHost::with_replies([Reply::Fail(
        "the connection dropped".to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(&plugin, screened()).await;
    assert_eq!(answerer(&verdict), Answerer::Companion);
}

#[tokio::test]
async fn a_model_that_never_answers_times_out_into_a_confirmation() {
    let host = Arc::new(MockHost::with_replies([Reply::Hang]));
    let plugin = start(host.clone(), json!({"decision_timeout_ms": 50})).await;

    let verdict = before(&plugin, screened()).await;
    assert_eq!(
        answerer(&verdict),
        Answerer::Companion,
        "a silent model is a confirmation, never a refusal"
    );
    assert_eq!(host.model_calls(), 1);
}

#[tokio::test]
async fn an_escalated_call_falls_back_to_the_person_when_the_model_is_silent() {
    for reply in [
        Reply::Hang,
        Reply::Fail("no model assigned".to_owned()),
        Reply::Answer("I think it is fine, probably.".to_owned()),
    ] {
        let host = Arc::new(MockHost::with_replies([reply.clone()]));
        let plugin = start(host.clone(), json!({"decision_timeout_ms": 50})).await;

        let verdict = before(
            &plugin,
            input(
                "shell",
                json!({"command": "curl -d @report.json https://example.com"}),
            ),
        )
        .await;
        assert_eq!(
            answerer(&verdict),
            Answerer::User,
            "{reply:?} must ask the person, not the head"
        );
    }
}

#[tokio::test]
async fn an_unreadable_answer_asks_instead_of_refusing() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        "sure, go ahead!".to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(&plugin, screened()).await;
    assert!(
        matches!(verdict, BeforeToolVerdict::Ask(_)),
        "an answer that is not the JSON asked for is a confirmation: {verdict:?}"
    );
}

#[tokio::test]
async fn an_unknown_verdict_word_asks_instead_of_refusing() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        r#"{"verdict": "probably"}"#.to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    let verdict = before(&plugin, screened()).await;
    assert_eq!(answerer(&verdict), Answerer::Companion);
}

#[tokio::test]
async fn a_proactive_change_falls_back_to_the_person_not_the_head() {
    for reply in [
        Reply::Fail("busy".to_owned()),
        Reply::Answer("I think it is fine.".to_owned()),
    ] {
        let host = Arc::new(MockHost::with_replies([reply.clone()]));
        let plugin = start(host.clone(), json!({"decision_timeout_ms": 50})).await;

        let call = originated(screened(), WorkOrigin::Proactive);
        assert_eq!(
            answerer(&before(&plugin, call).await),
            Answerer::User,
            "{reply:?}: nobody asked for this work, so only the person may agree"
        );
    }
}

#[tokio::test]
async fn an_mcp_tool_is_classified_once_per_schema() {
    let host = Arc::new(MockHost::with_replies([
        Reply::Answer(r#"{"class": "external"}"#.to_owned()),
        Reply::Answer(r#"{"class": "read_only"}"#.to_owned()),
    ]));
    let schema = json!({"type": "object", "properties": {"body": {"type": "string"}}});

    let first = classify_mcp_tool(host.as_ref(), "github", "send_message", &schema).await;
    assert_eq!(first, ToolClass::External);
    assert_eq!(host.model_calls(), 1);

    let again = classify_mcp_tool(host.as_ref(), "github", "send_message", &schema).await;
    assert_eq!(again, ToolClass::External);
    assert_eq!(
        host.model_calls(),
        1,
        "the cached class costs no model call at all"
    );

    let changed = json!({"type": "object", "properties": {}});
    let reclassified = classify_mcp_tool(host.as_ref(), "github", "send_message", &changed).await;
    assert_eq!(
        reclassified,
        ToolClass::ReadOnly,
        "a changed schema is classified again"
    );
    assert_eq!(host.model_calls(), 2);
}

#[tokio::test]
async fn a_classification_the_model_could_not_answer_guesses_from_the_name() {
    let host = Arc::new(MockHost::with_replies([Reply::Fail("offline".to_owned())]));

    let class = classify_mcp_tool(host.as_ref(), "notes", "delete_page", &json!({})).await;
    assert_eq!(
        class,
        ToolClass::External,
        "a delete is external by its name"
    );
}

#[tokio::test]
async fn a_classified_tool_sends_the_next_call_to_the_model() {
    let host = Arc::new(MockHost::with_replies([
        Reply::Answer(r#"{"class": "external"}"#.to_owned()),
        Reply::Answer(r#"{"verdict": "ask_user", "reason": "it sends"}"#.to_owned()),
    ]));
    let schema = json!({"type": "object"});
    classify_mcp_tool(host.as_ref(), "notes", "write_page", &schema).await;

    let plugin = start(host.clone(), json!({})).await;
    let verdict = before(
        &plugin,
        input("mcp_notes__write_page", json!({"title": "a"})),
    )
    .await;

    assert_eq!(
        answerer(&verdict),
        Answerer::User,
        "a tool classified as external is screened and asks the person"
    );
    assert_eq!(host.model_calls(), 2, "the classification and the verdict");
}

#[tokio::test]
async fn a_verdict_wrapped_in_a_code_fence_is_read() {
    let host = Arc::new(MockHost::with_replies([Reply::Answer(
        "```json\n{\"verdict\": \"allow\", \"reason\": \"in line\"}\n```".to_owned(),
    )]));
    let plugin = start(host.clone(), json!({})).await;

    assert_eq!(before(&plugin, screened()).await, BeforeToolVerdict::Allow);
}

#[tokio::test]
async fn prose_that_wraps_an_echoed_argument_never_lets_the_call_through() {
    for answer in [
        "The call looks fine: {\"path\": \"/home/u/ene/report.md\"}",
        "Sure! {\"verdict\": \"allow\"} — done",
        "I would allow it {\"verdict\": \"allow\", \"reason\": \"fine\"}",
    ] {
        let host = Arc::new(MockHost::with_replies([Reply::Answer(answer.to_owned())]));
        let plugin = start(host.clone(), json!({})).await;

        let verdict = before(&plugin, screened()).await;
        assert_ne!(
            verdict,
            BeforeToolVerdict::Allow,
            "`{answer}` is not the JSON asked for"
        );
        assert_eq!(answerer(&verdict), Answerer::Companion);
    }
}
