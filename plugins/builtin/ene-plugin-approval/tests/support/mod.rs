//! The calls, contexts and fake host the approval tests drive the plugin with:
//! nothing inside the plugin is reached around, so every assertion reads what
//! the plugin stored, which model calls it made, or what it answered.

#![allow(
    clippy::allow_attributes,
    dead_code,
    reason = "shared integration test helpers are used unevenly across test binaries"
)]
#![expect(
    clippy::expect_used,
    reason = "shared integration test helpers panic on setup failure"
)]

use std::sync::Arc;

use ene_domain::id::{WorkRunId, WorkSessionId};
use ene_domain::safety::{
    Answerer, ApprovalAnswer, CallScope, CallTarget, ConversationTurn, FrozenCall,
    ToolApprovalContext,
};
use ene_domain::types::{
    LocalizedText, Risk, SpeakerKind, ToolAnnotations, ToolDef, ToolExposure, WorkOrigin,
};
use ene_plugin_abi::hooks::{AfterToolInput, BeforeToolInput, BeforeToolVerdict};
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_abi::model::LanguageRequest;
use ene_plugin_abi::testing::{FakeHost, Responded};
use ene_plugin_approval::ApprovalPlugin;
use serde_json::{Map, Value, json};

const CLASSIFY_MARK: &str = "Classify one tool";

/// What the fake model answers when it is asked.
#[derive(Clone, Debug)]
pub(crate) enum Reply {
    Answer(String),
    Fail(String),
    Hang,
}

/// A verdict of the decision model, with one reason.
pub(crate) fn says(verdict: &str) -> Reply {
    Reply::Answer(format!(
        r#"{{"verdict": "{verdict}", "reason": "in line"}}"#
    ))
}

pub(crate) fn busy() -> Reply {
    Reply::Fail("the model is busy".to_owned())
}

pub(crate) fn host() -> Arc<FakeHost> {
    Arc::new(FakeHost::new())
}

pub(crate) fn answering(replies: impl IntoIterator<Item = Reply>) -> Arc<FakeHost> {
    let host = FakeHost::new();
    for reply in replies {
        match reply {
            Reply::Answer(text) => host.queue_reply(&text),
            Reply::Fail(message) => host.queue_failure(&message),
            Reply::Hang => host.queue_silence(),
        }
    }
    Arc::new(host)
}

pub(crate) fn classifying(host: Arc<FakeHost>, class: &str) -> Arc<FakeHost> {
    let answer = Responded::Text(format!(r#"{{"class": "{class}"}}"#));
    classify_with(&host, answer);
    host
}

pub(crate) fn misfiling(host: Arc<FakeHost>) -> Arc<FakeHost> {
    let offline = Responded::Failure("the classifier is offline".to_owned());
    classify_with(&host, offline);
    host
}

fn classify_with(host: &FakeHost, answer: Responded) {
    host.respond(move |request| {
        let answer = classifying_request(request).then(|| answer.clone());
        Box::pin(async move { answer.unwrap_or(Responded::Queued) })
    });
}

fn classifying_request(request: &LanguageRequest) -> bool {
    serde_json::to_string(&request.messages).is_ok_and(|prompt| prompt.contains(CLASSIFY_MARK))
}

pub(crate) fn classifications(host: &FakeHost) -> usize {
    let requests = host.requests();
    let requests = requests
        .iter()
        .filter(|request| classifying_request(request));
    requests.count()
}

/// The text of the last prompt the model was sent.
pub(crate) fn last_text(host: &FakeHost) -> String {
    host.requests().last().map_or_default(prompt_of)
}

pub(crate) fn prompt_of(request: &LanguageRequest) -> String {
    let messages = serde_json::to_value(&request.messages).unwrap_or_default();
    let text = messages[0]["content"][0]["text"].as_str();
    text.unwrap_or_default().to_owned()
}

/// One call inside a work session of its own.
pub(crate) fn input(tool: &str, arguments: Value) -> BeforeToolInput {
    input_of(&WorkSessionId::new_uuid(), tool, arguments)
}

pub(crate) fn shell(command: &str) -> BeforeToolInput {
    input("shell", json!({ "command": command }))
}

pub(crate) fn write(path: &str) -> BeforeToolInput {
    input("workspace.write", json!({ "path": path }))
}

pub(crate) fn input_of(session: &WorkSessionId, tool: &str, arguments: Value) -> BeforeToolInput {
    let call = FrozenCall::new(
        CallTarget::Core,
        tool.to_owned(),
        arguments,
        CallScope::WorkRun {
            session_id: session.clone(),
            run_id: WorkRunId::new_uuid(),
        },
    );
    let recent_turns = vec![ConversationTurn {
        speaker_kind: SpeakerKind::User,
        speaker_name: "me".to_owned(),
        text: "please send the report".to_owned(),
    }];
    let recent_observation_text = Some("the folder lists three drafts".to_owned());
    let context = ToolApprovalContext {
        work_session_id: session.clone(),
        goal: "tidy the report folder".to_owned(),
        origin: WorkOrigin::User,
        recent_observation_text,
        recent_turns,
        answer: None,
        tool: None,
        work_folders: Vec::new(),
    };
    BeforeToolInput { call, context }
}

pub(crate) async fn before(plugin: &ApprovalPlugin, input: BeforeToolInput) -> BeforeToolVerdict {
    let extension = plugin.extension().expect("the plugin offers its hooks");
    extension
        .before_tool(input)
        .await
        .expect("the hook never fails")
}

pub(crate) fn answerer(verdict: &BeforeToolVerdict) -> Answerer {
    match verdict {
        BeforeToolVerdict::Ask(ask) => ask.answerer,
        other => panic!("{other:?} is not a confirmation"),
    }
}

pub(crate) async fn asks(plugin: &ApprovalPlugin, call: BeforeToolInput) -> Answerer {
    answerer(&before(plugin, call).await)
}

pub(crate) async fn allowed(plugin: &ApprovalPlugin, call: BeforeToolInput) -> bool {
    before(plugin, call).await == BeforeToolVerdict::Allow
}

pub(crate) fn answered(
    input: BeforeToolInput,
    answerer: Answerer,
    choice: Option<&str>,
) -> BeforeToolInput {
    let approval = ApprovalAnswer {
        answerer,
        choice_id: choice.map(str::to_owned),
    };
    BeforeToolInput {
        context: ToolApprovalContext {
            answer: Some(approval),
            ..input.context
        },
        ..input
    }
}

pub(crate) fn choice_ids(verdict: &BeforeToolVerdict) -> Vec<String> {
    match verdict {
        BeforeToolVerdict::Ask(ask) => ask.choices.iter().map(|choice| choice.id.clone()).collect(),
        other => panic!("{other:?} is not a confirmation"),
    }
}

pub(crate) fn choice_detail(verdict: &BeforeToolVerdict, id: &str) -> String {
    let BeforeToolVerdict::Ask(ask) = verdict else {
        panic!("{verdict:?} is not a confirmation");
    };
    let choice = ask.choices.iter().find(|choice| choice.id == id);
    let detail = choice.and_then(|choice| choice.detail.as_ref());
    detail.map_or_else(String::new, |detail| detail.resolve("en").to_owned())
}

pub(crate) fn originated(mut input: BeforeToolInput, origin: WorkOrigin) -> BeforeToolInput {
    input.context.origin = origin;
    input
}

pub(crate) fn declares(mut input: BeforeToolInput, tool: ToolDef) -> BeforeToolInput {
    input.context.tool = Some(tool);
    input
}

pub(crate) fn in_folders(mut input: BeforeToolInput, folders: &[&str]) -> BeforeToolInput {
    let folders = folders.iter().map(|folder| (*folder).to_owned()).collect();
    input.context.work_folders = folders;
    input
}

pub(crate) fn declaring(name: &str, risk: Risk) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        title: LocalizedText::ja_en("ツール", "Tool"),
        description: String::new(),
        input_schema: json!({ "type": "object" }),
        exposure: ToolExposure::Work,
        risk,
        annotations: None,
        command: false,
        external_io: false,
        timeout_ms: None,
        subjects: Vec::new(),
        immediate: false,
    }
}

pub(crate) fn annotated(name: &str, annotations: ToolAnnotations) -> ToolDef {
    let tool = declaring(name, Risk::Mutating);
    ToolDef {
        annotations: Some(annotations),
        ..tool
    }
}

pub(crate) fn settings_of(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

pub(crate) async fn start(host: Arc<FakeHost>, settings: Value) -> ApprovalPlugin {
    let plugin = ApprovalPlugin::new();
    let settings = settings_of(&settings);
    plugin
        .initialize(host, settings)
        .await
        .expect("the plugin starts");
    plugin
}

/// A host and a plugin started on it, with the settings a test gives.
pub(crate) async fn started_with(host: Arc<FakeHost>) -> (Arc<FakeHost>, ApprovalPlugin) {
    let plugin = start(host.clone(), json!({})).await;
    (host, plugin)
}

/// A plugin started with nothing but its defaults.
pub(crate) async fn started() -> (Arc<FakeHost>, ApprovalPlugin) {
    started_with(host()).await
}

pub(crate) async fn recorded(plugin: &ApprovalPlugin, input: AfterToolInput) {
    let extension = plugin.extension().expect("the plugin offers its hooks");
    extension
        .after_tool(input)
        .await
        .expect("the run is recorded");
}

pub(crate) async fn action(
    plugin: &ApprovalPlugin,
    name: &str,
    params: Value,
) -> anyhow::Result<Value> {
    let extension = plugin.extension().expect("actions");
    extension.invoke_action(name, params).await
}

pub(crate) fn session() -> WorkSessionId {
    WorkSessionId::new_uuid()
}
