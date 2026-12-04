use crate::{
    actor::Host,
    approval::Operation,
    error::{conflict, denied, missing},
    model::truncate,
    plugins::runtime::{
        Package,
        instance::{DenyServices, Instance},
    },
    store,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client,
    schema::ProtocolVersion,
    v1::{ConnectionTo, schema::*},
};
use anyhow::{Context, Result, ensure};
use ene_core::policy::{Action, Effect, Target};
use ene_plugin::{Event, Extension, HarnessEvent, HarnessInput};
use ene_rpc::{Connection, Plugin};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, LazyLock},
};
use tokio::sync::mpsc;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

struct Slot(String);

impl Slot {
    fn acquire(id: String) -> Result<Self> {
        if !RUNNING.lock().insert(id.clone()) {
            return Err(conflict(
                "the external harness already has an active session",
            ));
        }
        Ok(Self(id))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        RUNNING.lock().remove(&self.0);
    }
}

pub(crate) async fn try_run(
    host: &Host,
    operation: &Operation,
    connection: &Connection,
    history: &str,
    session_id: &str,
) -> Result<Option<String>> {
    let plugin_id = connection.plugin_id.clone();
    let (plugin, db, cwd) = host
        .call(move |actor| {
            Box::pin(async move {
                let mut db = actor.db.acquire().await?;
                let plugin = store::get::<Plugin>(&mut db, "plugin", &plugin_id)
                    .await?
                    .filter(|plugin| plugin.enabled)
                    .ok_or_else(|| missing("harness plugin not enabled"))?;
                Ok((plugin, actor.db.clone(), actor.state.join("work")))
            })
        })
        .await?;
    let package = crate::plugins::load_registered(&db, &plugin)
        .await?
        .context("harness package unavailable or changed")?;
    let entry = package.entry(&connection.entrypoint)?.clone();
    if !entry.provides.contains(&Extension::Harness) {
        return Ok(None);
    }
    let binding = store::fingerprint(&(&plugin.id, plugin.revision, &package.revision, &entry.id))?;
    let _slot = Slot::acquire(binding.clone())?;
    let session_key =
        store::fingerprint(&(session_id, &binding, &connection.id, connection.revision))?;
    // The approval names the exact connection revision whose cwd and env the
    // harness will run with, not just the plugin entry.
    let permission = HarnessPermission {
        host: host.clone(),
        operation: operation.clone(),
        receiver: format!("plugin/{}/{}", plugin.id, entry.id),
        revision: store::fingerprint(&(&binding, &connection.id, connection.revision))?,
    };
    let receiver = Receiver {
        connection: connection.clone(),
        plugin_id: plugin.id.clone(),
        plugin_revision: plugin.revision,
    };
    let action = permission.action(
        "harness.prompt",
        serde_json::from_value(json!({"instruction":operation.brief,"session":session_id}))?,
    )?;
    let authorization = host.authorize(operation, action.clone()).await?;
    let cwd = if connection.cwd.trim().is_empty() {
        tokio::fs::create_dir_all(&cwd).await?;
        cwd
    } else if entry.target == ene_plugin::Target::Acp {
        PathBuf::from(connection.cwd.trim())
    } else {
        cwd
    };
    let cwd = tokio::fs::canonicalize(cwd).await?;
    let env: Vec<_> = connection
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let prompt = if history.is_empty() {
        operation.brief.clone()
    } else {
        format!(
            "Previous work in this session:\n{history}\nNew instruction:\n{}",
            operation.brief
        )
    };
    let result = tokio::select! {
        biased;
        () = operation.cancel.cancelled() => return Err(denied("harness cancelled")),
        result = async {
            match entry.target {
                ene_plugin::Target::Acp => {
                    let saved = host.call({
                        let key = session_key.clone();
                        move |actor| Box::pin(async move {
                            let mut db = actor.db.acquire().await?;
                            store::get::<String>(&mut db, "acp_session", &key).await
                        })
                    }).await?;
                    receiver.verify(host, operation.clone(), action, authorization).await?;
                    let (report, resumable) = acp(permission, cwd, &entry.command, &env, prompt, saved.clone()).await?;
                    if saved.is_none() && let Some(resumable) = resumable {
                        host.call(move |actor| Box::pin(async move {
                            let mut db = actor.db.acquire().await?;
                            store::put(&mut db, "acp_session", &session_key, 0, &resumable).await
                        })).await?;
                    }
                    Ok(report)
                },
                ene_plugin::Target::Host => {
                    receiver.verify(host, operation.clone(), action, authorization).await?;
                    wasm(permission, package, entry.id, cwd, prompt).await
                },
                ene_plugin::Target::Client => Err(denied("harness is declared for a different target")),
            }
        } => result?,
    };
    Ok(Some(result))
}

/// The connection and plugin revision a harness approval was granted for.
struct Receiver {
    connection: Connection,
    plugin_id: String,
    plugin_revision: i64,
}

impl Receiver {
    /// Verify the approval and that neither the connection nor the plugin was
    /// disabled or changed since, in one actor turn so nothing can change
    /// between the two checks.
    async fn verify(
        &self,
        host: &Host,
        operation: Operation,
        action: Action,
        authorization: crate::approval::Authorization,
    ) -> Result<()> {
        let expected = self.connection.clone();
        let plugin_id = self.plugin_id.clone();
        let plugin_revision = self.plugin_revision;
        host.call(move |actor| {
            Box::pin(async move {
                authorization.verify(actor, &operation, &action)?;
                check_receiver(actor, &expected, &plugin_id, plugin_revision).await
            })
        })
        .await
    }
}

async fn check_receiver(
    actor: &crate::actor::Actor,
    expected: &Connection,
    plugin_id: &str,
    plugin_revision: i64,
) -> Result<()> {
    let connection = actor.connection(&expected.id).await?;
    let mut db = actor.db.acquire().await?;
    let plugin = store::get::<Plugin>(&mut db, "plugin", plugin_id).await?;
    let unchanged = connection == *expected
        && connection.enabled
        && plugin.is_some_and(|plugin| plugin.enabled && plugin.revision == plugin_revision);
    if !unchanged {
        return Err(conflict("harness receiver changed"));
    }
    Ok(())
}

#[derive(Clone)]
struct HarnessPermission {
    host: Host,
    operation: Operation,
    receiver: String,
    revision: String,
}

impl HarnessPermission {
    fn action(&self, name: &str, arguments: Map<String, Value>) -> Result<Action> {
        Action::new(
            Target {
                receiver: self.receiver.clone(),
                revision: self.revision.clone(),
                operation: name.into(),
                effect: Effect::Execute,
                device: None,
            },
            arguments,
        )
    }

    /// Keeps the stall timer of the running work fresh while the harness streams updates.
    async fn touch(&self) {
        let run = self.operation.run.clone();
        let _touched = self
            .host
            .call(move |actor| Box::pin(async move { Ok(actor.touch_work(&run)) }))
            .await;
    }

    async fn answer(
        &self,
        call: ToolCallUpdate,
        options: &[PermissionOption],
    ) -> RequestPermissionOutcome {
        let decision = async {
            let name = call
                .fields
                .name
                .as_deref()
                .or(call.fields.title.as_deref())
                .context("tool name missing")?
                .to_owned();
            let action = self.action(&name, arguments_of(&call))?;
            let authorization = self.host.authorize(&self.operation, action.clone()).await?;
            Ok::<_, anyhow::Error>((name, action, authorization))
        }
        .await;
        let tool = decision
            .as_ref()
            .map_or("harness.tool", |(name, _, _)| name);
        if decision.is_ok() {
            crate::plugins::observe_tool(&self.host, &self.operation, tool, None).await;
        }
        crate::plugins::observe_tool(&self.host, &self.operation, tool, Some(decision.is_err()))
            .await;
        let allowed = match decision {
            Ok((_, action, authorization)) => self
                .host
                .verify_authorization(self.operation.clone(), action, authorization)
                .await
                .is_ok(),
            Err(_) => false,
        };
        let kind = if allowed {
            PermissionOptionKind::AllowOnce
        } else {
            PermissionOptionKind::RejectOnce
        };
        options.iter().find(|option| option.kind == kind).map_or(
            RequestPermissionOutcome::Cancelled,
            |option| {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    option.option_id.clone(),
                ))
            },
        )
    }
}

async fn acp(
    permission: HarnessPermission,
    cwd: PathBuf,
    command: &[String],
    env: &[(String, String)],
    prompt: String,
    saved: Option<String>,
) -> Result<(String, Option<String>)> {
    let (executable, args) = command.split_first().context("harness command required")?;
    let (_child, input, output) = crate::process::spawn_with(executable, args, Some(&cwd), env)?;
    let transport = ByteStreams::new(input.compat_write(), output.compat());
    let collected = Arc::new(Mutex::new(Progress::default()));
    let target = collected.clone();
    let current_report = collected.clone();
    let activity = permission.clone();
    let next_instruction = permission.operation.brief.clone();
    Client
        .v1()
        .on_receive_notification(
            async move |event: SessionNotification, _| {
                target.lock().apply(&event.update);
                activity.touch().await;
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _| {
                let result = permission.answer(request.tool_call, &request.options).await;
                responder.respond(RequestPermissionResponse::new(result))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, move |client: ConnectionTo<Agent>| async move {
            let init = client
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let can_resume = init.agent_capabilities.load_session;
            let (session, prompt) = if let Some(saved) = saved.filter(|_| can_resume) {
                let session = SessionId::new(saved);
                client
                    .send_request(LoadSessionRequest::new(session.clone(), cwd))
                    .block_task()
                    .await?;
                current_report.lock().clear();
                (session, next_instruction)
            } else {
                let session = client
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await?
                    .session_id;
                (session, prompt)
            };
            let resume = can_resume.then(|| session.to_string());
            let reply = client
                .send_request(PromptRequest::new(
                    session,
                    vec![ContentBlock::Text(TextContent::new(prompt))],
                ))
                .block_task()
                .await?;
            Ok((reply.stop_reason, resume))
        })
        .await
        .map_err(|_| anyhow::anyhow!("ACP connection failed"))
        .and_then(|(reason, resume)| {
            ensure!(reason == StopReason::EndTurn, "ACP work did not complete");
            Ok((std::mem::take(&mut *collected.lock()).report, resume))
        })
}

async fn wasm(
    permission: HarnessPermission,
    package: Package,
    entry: String,
    cwd: PathBuf,
    prompt: String,
) -> Result<String> {
    let cancel = &permission.operation.cancel;
    let mut instance = Instance::load(package, entry, cancel).await?;
    let mut input = HarnessInput::Start {
        prompt: vec![ContentBlock::Text(TextContent::new(prompt))],
        cwd: cwd.to_string_lossy().into_owned(),
    };
    let mut progress = Progress::default();
    for _ in 0..16 {
        let (sender, mut events) = mpsc::channel(32);
        let work = instance.invoke(
            ene_plugin::Operation::Harness { input },
            Arc::new(DenyServices),
            sender,
            cancel,
        );
        let receive = async {
            let mut terminal = None;
            while let Some(event) = events.recv().await {
                if let Event::Harness { event } = event {
                    match event {
                        HarnessEvent::Update { update } => progress.apply(&update),
                        other => terminal = Some(other),
                    }
                }
            }
            terminal
        };
        let (result, terminal) = tokio::join!(work, receive);
        result?;
        match terminal {
            Some(HarnessEvent::Stop {
                stop_reason: StopReason::EndTurn,
            }) => return Ok(progress.report),
            Some(HarnessEvent::RequestPermission {
                request_id,
                tool_call,
                options,
            }) => {
                let outcome = permission.answer(tool_call, &options).await;
                input = HarnessInput::Respond {
                    request_id,
                    outcome,
                };
            }
            _ => anyhow::bail!("Wasm harness ended without a successful outcome"),
        }
    }
    anyhow::bail!("harness exceeded permission limit")
}

/// Streams ACP session updates into the work report and remembers the tool name
/// each later update belongs to.
#[derive(Default)]
struct Progress {
    report: String,
    names: HashMap<String, String>,
}

impl Progress {
    fn apply(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                let ContentBlock::Text(delta) = &chunk.content else {
                    return;
                };
                self.push(&delta.text);
            }
            SessionUpdate::ToolCall(call) => {
                self.remember(&call.tool_call_id, call.name.as_deref());
                let name = self.name_of(&call.tool_call_id);
                self.push(&format!("\n[作業報告] ツール {name}: {}\n", call.title));
            }
            SessionUpdate::ToolCallUpdate(update) => {
                self.remember(&update.tool_call_id, update.fields.name.as_deref());
                let name = self.name_of(&update.tool_call_id);
                let status = update.fields.status.map_or("更新", |status| match status {
                    ToolCallStatus::Pending => "準備中",
                    ToolCallStatus::InProgress => "実行中",
                    ToolCallStatus::Completed => "完了",
                    ToolCallStatus::Failed => "失敗",
                    _ => "更新",
                });
                self.push(&format!("\n[作業報告] ツール {name}: {status}\n"));
            }
            SessionUpdate::Plan(plan) => {
                let entries = plan
                    .entries
                    .iter()
                    .map(|entry| {
                        let status = match entry.status {
                            PlanEntryStatus::Pending => "未着手",
                            PlanEntryStatus::InProgress => "進行中",
                            PlanEntryStatus::Completed => "完了",
                            _ => "保留",
                        };
                        format!("- {}（{status}）", entry.content)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push(&format!("\n[作業報告] 計画:\n{entries}\n"));
            }
            _ => {}
        }
    }

    /// Forgets replayed output while keeping the tool names the session already reported.
    fn clear(&mut self) {
        self.report.clear();
    }

    fn remember(&mut self, id: &ToolCallId, name: Option<&str>) {
        if let Some(name) = name {
            self.names.insert(id.to_string(), name.to_owned());
        }
    }

    fn name_of(&self, id: &ToolCallId) -> String {
        self.names
            .get(&id.to_string())
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    fn push(&mut self, text: &str) {
        let room = 24_000usize.saturating_sub(self.report.chars().count());
        if room > 0 {
            self.report.push_str(truncate(text, room));
        }
    }
}

/// Canonical approval arguments for one ACP tool call.
///
/// ACP agents only sometimes send `raw_input`, so the approval boundary hashes
/// every field the client can see instead of refusing a call that carries no
/// structured input of its own.
fn arguments_of(call: &ToolCallUpdate) -> Map<String, Value> {
    let mut object = Map::new();
    if let Some(title) = &call.fields.title {
        object.insert("title".into(), json!(title));
    }
    if let Some(name) = &call.fields.name {
        object.insert("name".into(), json!(name));
    }
    if let Some(content) = &call.fields.content {
        let text = content
            .iter()
            .filter_map(|item| match item {
                ToolCallContent::Content(content) => match &content.content {
                    ContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        object.insert("content".into(), json!(text));
    }
    if let Some(locations) = &call.fields.locations {
        let paths = locations
            .iter()
            .map(|location| location.path.display().to_string())
            .collect::<Vec<_>>();
        object.insert("locations".into(), json!(paths));
    }
    if let Some(raw) = &call.fields.raw_input {
        object.insert("raw_input".into(), raw.clone());
    }
    if let Some(raw) = &call.fields.raw_output {
        object.insert("raw_output".into(), raw.clone());
    }
    object.insert("tool_call_id".into(), json!(call.tool_call_id.to_string()));
    object
}

#[cfg(test)]
mod progress_tests {
    use super::*;

    #[test]
    fn tool_calls_keep_their_name_across_updates_and_plans_are_reported() {
        let mut progress = Progress::default();
        progress.apply(&SessionUpdate::ToolCall(
            ToolCall::new("tc-1", "Inspect the source").name("fs.read"),
        ));
        assert_eq!(
            progress.report,
            "\n[作業報告] ツール fs.read: Inspect the source\n"
        );
        progress.apply(&SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "tc-1",
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
        )));
        assert_eq!(
            progress.report,
            "\n[作業報告] ツール fs.read: Inspect the source\n\n[作業報告] ツール fs.read: 完了\n"
        );
        progress.apply(&SessionUpdate::Plan(Plan::new(vec![PlanEntry::new(
            "調査",
            PlanEntryPriority::Medium,
            PlanEntryStatus::InProgress,
        )])));
        assert!(
            progress
                .report
                .ends_with("[作業報告] 計画:\n- 調査（進行中）\n")
        );
        progress.clear();
        assert_eq!(progress.report, "");
    }

    #[test]
    fn a_long_message_stays_inside_the_character_budget() {
        let mut progress = Progress::default();
        progress.apply(&SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("あ".repeat(30_000))),
        )));
        assert_eq!(progress.report.chars().count(), 24_000);
    }

    #[test]
    fn arguments_are_synthesized_when_the_agent_sends_no_raw_input() {
        let fields = ToolCallUpdateFields::new()
            .title("Write the report")
            .name("fs.write")
            .content(vec![ToolCallContent::from("hello")])
            .locations(vec![ToolCallLocation::new("/tmp/out.txt")]);
        let args = arguments_of(&ToolCallUpdate::new("tc-2", fields));
        assert_eq!(args["title"], "Write the report");
        assert_eq!(args["name"], "fs.write");
        assert_eq!(args["content"], "hello");
        assert_eq!(args["locations"], json!(["/tmp/out.txt"]));
        assert_eq!(args["tool_call_id"], "tc-2");
        assert!(!args.contains_key("raw_input"));

        let fields = ToolCallUpdateFields::new().raw_input(json!("plain text"));
        let args = arguments_of(&ToolCallUpdate::new("tc-3", fields));
        assert_eq!(args["raw_input"], "plain text");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    #[ignore = "runs a Python ACP fixture as an external process"]
    async fn acp_resumes_the_same_session_and_excludes_replayed_output() -> Result<()> {
        let home = tempfile::tempdir()?;
        let (host, actor) = crate::actor::Actor::start(home.path().to_owned()).await?;
        let command: Vec<String> = [
            "python3",
            "-u",
            "-c",
            r#"
import json, sys
def send(message):
    print(json.dumps(dict(jsonrpc='2.0', **message)), flush=True)
def delta(session, text):
    send(dict(method='session/update', params=dict(sessionId=session, update=dict(
        sessionUpdate='agent_message_chunk', content=dict(type='text', text=text)))))
session = None
for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    params = request.get('params', {})
    if method == 'initialize':
        result = dict(protocolVersion=1, agentCapabilities=dict(loadSession=True))
    elif method == 'session/new':
        session = 'retained-session'
        result = dict(sessionId=session)
    elif method == 'session/load':
        session = params['sessionId']
        assert session == 'retained-session'
        delta(session, 'old reply, not this run')
        result = {}
    elif method == 'session/prompt':
        assert session == params['sessionId']
        delta(session, params['prompt'][0]['text'])
        result = dict(stopReason='end_turn')
    else:
        raise RuntimeError(method)
    send(dict(id=request['id'], result=result))
"#,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let permission = HarnessPermission {
            host: host.clone(),
            operation: Operation {
                companion: "ene".into(),
                run: "second-run".into(),
                brief: "new instruction only".into(),
                cancel: CancellationToken::new(),
            },
            receiver: "fixture".into(),
            revision: "1".into(),
        };
        let cwd = home.path().canonicalize()?;
        let (first, saved) = acp(
            permission.clone(),
            cwd.clone(),
            &command,
            &[],
            "first prompt".into(),
            None,
        )
        .await?;
        assert_eq!(first, "first prompt");
        assert_eq!(saved.as_deref(), Some("retained-session"));
        let (second, _) = acp(
            permission,
            cwd,
            &command,
            &[],
            "previous context plus new instructions".into(),
            saved,
        )
        .await?;
        assert_eq!(second, "new instruction only");
        host.shutdown.cancel();
        actor.await?;
        Ok(())
    }
}
