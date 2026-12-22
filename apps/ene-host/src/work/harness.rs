use crate::{
    actor::{Actor, Host},
    approval::Operation,
    error::{conflict, denied},
    model::truncate,
    store,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client,
    schema::ProtocolVersion,
    v1::{ConnectionTo, schema::*},
};
use anyhow::{Context, Result, ensure};
use ene_core::policy::{PermissionIntent, Subject};
use ene_rpc::Connection;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, LazyLock},
};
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

/// Runs the work instruction on the connection's ACP agent and returns its report.
pub(crate) async fn run(
    host: &Host,
    operation: &Operation,
    connection: &Connection,
    history: &str,
    session_id: &str,
) -> Result<String> {
    let _slot = Slot::acquire(connection.id.clone())?;
    let session_key = store::fingerprint(&(session_id, &connection.id, connection.revision))?;
    let permission = HarnessPermission {
        host: host.clone(),
        operation: operation.clone(),
        connection: connection.clone(),
    };
    let action = permission
        .action(
            "harness.prompt",
            serde_json::from_value(json!({"instruction":operation.brief,"session":session_id}))?,
        )?
        .title("作業を依頼");
    let cwd = if connection.cwd.trim().is_empty() {
        let work = host
            .call(|actor| Box::pin(async { Ok(actor.state.join("work")) }))
            .await?;
        tokio::fs::create_dir_all(&work).await?;
        work
    } else {
        PathBuf::from(connection.cwd.trim())
    };
    let cwd = tokio::fs::canonicalize(cwd).await?;
    let env: Vec<_> = connection
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let command: Vec<String> = std::iter::once(connection.command.clone())
        .chain(connection.args.iter().cloned())
        .collect();
    let prompt = if history.is_empty() {
        operation.brief.clone()
    } else {
        format!(
            "Previous work in this session:\n{history}\nNew instruction:\n{}",
            operation.brief
        )
    };
    // The approval covers this connection as it was: a disabled or changed
    // connection is a different receiver, checked in the same turn.
    let binding = permission.clone();
    let finish = move |()| async move {
        let saved = host
            .call({
                let key = session_key.clone();
                move |actor| {
                    Box::pin(async move {
                        let mut db = actor.db.acquire().await?;
                        store::get::<String>(&mut db, "acp_session", &key).await
                    })
                }
            })
            .await?;
        let (report, resumable) =
            acp(permission, cwd, &command, &env, prompt, saved.clone()).await?;
        if saved.is_none()
            && let Some(resumable) = resumable
        {
            host.call(move |actor| {
                Box::pin(async move {
                    let mut db = actor.db.acquire().await?;
                    store::put(&mut db, "acp_session", &session_key, &resumable).await
                })
            })
            .await?;
        }
        Ok(report)
    };
    tokio::select! {
        biased;
        () = operation.cancel.cancelled() => Err(denied("harness cancelled")),
        result = crate::approval::guarded(
            host,
            operation,
            action,
            move |actor, _| Box::pin(async move { binding.unchanged(actor).await }),
            finish,
        ) => result,
    }
}

#[derive(Clone)]
struct HarnessPermission {
    host: Host,
    operation: Operation,
    /// The connection the approval is bound to, as it was when the run started.
    connection: Connection,
}

impl HarnessPermission {
    fn action(&self, name: &str, arguments: Map<String, Value>) -> Result<PermissionIntent> {
        Ok(
            PermissionIntent::new(format!("agent/{}", self.connection.id), name, arguments)?
                // Presentation only: the connection as a person named it.
                .receiver_label(self.connection.name.clone()),
        )
    }

    /// Whether the connection is still the one the approval was bound to, which
    /// the committing turn checks: a disabled or changed one is another receiver.
    async fn unchanged(&self, actor: &mut Actor) -> Result<()> {
        let current = actor.connection(&self.connection.id).await?;
        if current != self.connection || !current.enabled {
            return Err(conflict("harness receiver changed"));
        }
        Ok(())
    }

    /// The intent of one ACP tool call: an execute call is bound to the exact
    /// command it runs, and a call that names locations is bound to them. The
    /// card shows the call's own title when the agent gave one.
    fn call_intent(&self, name: &str, call: &ToolCallUpdate) -> Result<PermissionIntent> {
        let mut intent = self.action(name, arguments_of(call))?;
        if let Some(title) = &call.fields.title {
            intent = intent.title(title.clone());
        }
        for subject in subjects_of(call) {
            intent = intent.subject(subject);
        }
        Ok(intent)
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
            let action = self.call_intent(&name, &call)?;
            // Allowing here only lets the harness make the call; what the host
            // itself would run is guarded on its own.
            let binding = self.clone();
            crate::approval::guarded(
                &self.host,
                &self.operation,
                action,
                move |actor, _| Box::pin(async move { binding.unchanged(actor).await }),
                |()| async { Ok(()) },
            )
            .await
        }
        .await;
        let kind = if decision.is_ok() {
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
                // Forget replayed output; keep the tool names the session already reported.
                current_report.lock().report.clear();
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
///
/// The call id is left out: the agent numbers every call anew, so a standing
/// allow bound to it would never match again.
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
    object
}

/// What an ACP tool call declares it acts on: an execute call names the exact
/// command it runs, and a call that carries locations names those paths.
///
/// The command is the call's raw input as compact JSON, so the approval binds
/// exactly that call; a call whose input the agent did not send falls back to
/// its title.
fn subjects_of(call: &ToolCallUpdate) -> Vec<Subject> {
    let mut subjects = Vec::new();
    if call.fields.kind == Some(ToolKind::Execute) {
        let command = call
            .fields
            .raw_input
            .as_ref()
            .and_then(|raw| serde_json::to_string(raw).ok())
            .or_else(|| call.fields.title.clone());
        if let Some(command) = command {
            subjects.push(Subject::Command(vec![command]));
        }
    }
    if let Some(locations) = &call.fields.locations {
        subjects.extend(
            locations
                .iter()
                .map(|location| Subject::Path(location.path.display().to_string())),
        );
    }
    subjects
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
        progress.report.clear();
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
        assert!(
            !args.contains_key("tool_call_id"),
            "it names one call, not what runs"
        );
        assert!(!args.contains_key("raw_input"));

        let fields = ToolCallUpdateFields::new().raw_input(json!("plain text"));
        let args = arguments_of(&ToolCallUpdate::new("tc-3", fields));
        assert_eq!(args["raw_input"], "plain text");
    }

    #[test]
    fn an_execute_call_declares_the_exact_command_and_the_paths_it_names() {
        let locations = vec![ToolCallLocation::new("/tmp/out.txt")];
        let fields = ToolCallUpdateFields::new()
            .kind(ToolKind::Execute)
            .title("Run the tests")
            .raw_input(json!({"command": "cargo test"}))
            .locations(locations.clone());
        assert_eq!(
            subjects_of(&ToolCallUpdate::new("tc-4", fields)),
            [
                Subject::Command(vec![r#"{"command":"cargo test"}"#.into()]),
                Subject::Path("/tmp/out.txt".into()),
            ],
            "the approval binds exactly this call and the paths it names"
        );

        // An agent that sends no raw input still binds the call by its title.
        let fields = ToolCallUpdateFields::new()
            .kind(ToolKind::Execute)
            .title("Run the tests");
        assert_eq!(
            subjects_of(&ToolCallUpdate::new("tc-5", fields)),
            [Subject::Command(vec!["Run the tests".into()])]
        );

        // A call that only reads declares the paths it names, never a command.
        let fields = ToolCallUpdateFields::new()
            .kind(ToolKind::Read)
            .title("Read the report")
            .locations(locations);
        assert_eq!(
            subjects_of(&ToolCallUpdate::new("tc-6", fields)),
            [Subject::Path("/tmp/out.txt".into())]
        );
    }

    /// The agent numbers every call anew, so the number is no part of what a
    /// standing allow is bound to: the same command runs unasked the next time,
    /// and any other command still asks.
    #[tokio::test]
    async fn always_allowing_a_command_covers_its_next_call() -> Result<()> {
        use ene_rpc::{self as w, approval_answer::Choice, event::Payload};
        use std::time::Duration;

        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        let (connection, mut events) = host
            .call(|actor| {
                Box::pin(async move {
                    let connection = w::Connection {
                        name: "agent".into(),
                        kind: w::ProviderKind::Agent.into(),
                        command: "agent".into(),
                        enabled: true,
                        ..Default::default()
                    };
                    let connection = actor.put_connection(connection).await?;
                    Ok((connection, actor.events.subscribe()))
                })
            })
            .await?;
        let permission = HarnessPermission {
            host: host.clone(),
            operation: Operation {
                companion: "ene".into(),
                run: String::new(),
                brief: String::new(),
                cancel: host.shutdown.child_token(),
            },
            connection,
        };
        // Each request comes under its own id, as an agent sends it.
        let request = |id: &'static str, command: &str| {
            let fields = ToolCallUpdateFields::new()
                .kind(ToolKind::Execute)
                .name("bash")
                .title(command)
                .raw_input(json!({"command": command}));
            let (permission, call) = (permission.clone(), ToolCallUpdate::new(id, fields));
            tokio::spawn(async move {
                let options = [
                    PermissionOption::new("yes", "Allow", PermissionOptionKind::AllowOnce),
                    PermissionOption::new("no", "Reject", PermissionOptionKind::RejectOnce),
                ];
                match permission.answer(call, &options).await {
                    RequestPermissionOutcome::Selected(chosen) => chosen.option_id.to_string(),
                    _ => "cancelled".to_owned(),
                }
            })
        };
        let mut answer_card = async |choice: Choice| -> Result<()> {
            let card = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(Payload::Approval(card)) = events.recv().await?.payload {
                        return Ok::<_, anyhow::Error>(card);
                    }
                }
            })
            .await??;
            let answer = w::ApprovalAnswer {
                id: card.id.clone(),
                choice: choice.into(),
                ..Default::default()
            };
            host.call(move |actor| Box::pin(crate::approval::answer(actor, answer)))
                .await?;
            Ok(())
        };

        let first = request("call-1", "cargo test");
        answer_card(Choice::AlwaysAllow).await?;
        assert_eq!(first.await?, "yes");

        let again = tokio::time::timeout(Duration::from_secs(5), request("call-2", "cargo test"))
            .await
            .context("the same command asked again")??;
        assert_eq!(again, "yes");

        let other = request("call-3", "cargo clean");
        answer_card(Choice::Deny).await?;
        assert_eq!(other.await?, "no", "another command is asked about");

        host.shutdown.cancel();
        running.await?;
        Ok(())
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
            connection: Connection {
                id: "fixture".into(),
                ..Default::default()
            },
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
