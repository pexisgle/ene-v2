//! Work done by an external agent, reached over the Agent Client Protocol.

use crate::{
    actor::{Actor, Host},
    agent::ToolOutput,
    approval::Operation,
    error::{conflict, denied},
};
use agent_client_protocol::{
    Agent, ByteStreams, Client,
    schema::ProtocolVersion,
    v1::{ConnectionTo, schema::*},
};
use anyhow::{Context, Result, ensure};
use ene_core::{
    policy::{PermissionIntent, Subject},
    text::truncate,
};
use ene_rpc::Connection;
use ene_sidecar::process;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tokio::process::Command;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

/// Runs the work instruction on the connection's ACP agent and returns its report.
/// `history` is what the agent was already told in the session.
pub(crate) async fn run(
    host: &Host,
    operation: &Operation,
    connection: &Connection,
    command: &ene_rpc::Command,
    session: &str,
    history: &str,
) -> Result<String> {
    let permission = HarnessPermission {
        host: host.clone(),
        operation: operation.clone(),
        connection: connection.clone(),
    };
    let action = permission
        .action(
            "harness.prompt",
            serde_json::from_value(json!({"instruction": operation.brief, "session": session}))?,
        )?
        .titled("作業を依頼");
    let cwd = match command.cwd.trim() {
        "" => {
            let work = host
                .call(async |actor| Ok(actor.state.join("work")))
                .await?;
            tokio::fs::create_dir_all(&work).await?;
            work
        }
        cwd => PathBuf::from(cwd),
    };
    let cwd = tokio::fs::canonicalize(cwd).await?;
    // An agent's key arrives in the variable it names, like that of any other
    // program the host starts.
    let env = host.credentials.environment(connection, command).await?;
    let mut program = crate::connection::program(command, env);
    program.current_dir(&cwd);
    let prompt = if history.is_empty() {
        operation.brief.clone()
    } else {
        format!(
            "Previous work in this session:\n{history}\nNew instruction:\n{}",
            operation.brief
        )
    };
    let session = session.to_owned();
    let saved = {
        let (session, connection) = (session.clone(), connection.clone());
        host.call(async move |actor| {
            super::runs::agent(&mut *actor.db.acquire().await?, &session, &connection).await
        })
        .await?
    };
    // The approval covers this connection as it was: a disabled or changed
    // connection is a different receiver, checked in the same turn.
    let binding = permission.clone();
    let finish = move |()| async move {
        let connection = permission.connection.clone();
        let (report, resumable) = acp(permission, cwd, program, prompt, saved.clone()).await?;
        if saved.is_none()
            && let Some(resumable) = resumable
        {
            host.call(async move |actor| {
                let mut db = actor.db.acquire().await?;
                super::runs::keep_agent(&mut db, &session, &connection, &resumable).await
            })
            .await?;
        }
        Ok(ToolOutput::from(report))
    };
    let bound = async move |actor: &mut Actor, _: &PermissionIntent| binding.unchanged(actor).await;
    let work = Box::pin(crate::approval::guarded(
        host, operation, action, bound, finish,
    ));
    match operation.cancel.run_until_cancelled(work).await {
        Some(answered) => Ok(answered?.text),
        None => Err(denied("harness cancelled")),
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
                .known_as(self.connection.name.clone()),
        )
    }

    /// Whether the connection is still the one the approval was bound to: a
    /// disabled or changed one is another receiver.
    async fn unchanged(&self, actor: &mut Actor) -> Result<()> {
        let current = actor.connection(&self.connection.id).await?;
        if current != self.connection || !current.enabled {
            return Err(conflict("harness receiver changed"));
        }
        Ok(())
    }

    fn call_intent(&self, name: &str, call: &ToolCallUpdate) -> Result<PermissionIntent> {
        let mut intent = self.action(name, arguments_of(call)?)?;
        if let Some(title) = &call.fields.title {
            intent = intent.titled(title.clone());
        }
        for subject in subjects_of(call) {
            intent = intent.subject(subject);
        }
        Ok(intent)
    }

    /// Keeps the stall timer of the running work fresh while the harness streams updates.
    async fn touch(&self) {
        let scope = self.operation.scope.clone();
        let _touched = self
            .host
            .call(async move |actor| Ok(actor.touch_work(&scope)))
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
                async move |actor, _| binding.unchanged(actor).await,
                |()| async { Ok(ToolOutput::from(String::new())) },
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

/// Gives the agent `program` starts one prompt, and answers with its report and
/// the conversation it can go on with, when it can. It goes on with `saved` where
/// one is kept, which has heard everything but the new instruction.
async fn acp(
    permission: HarnessPermission,
    cwd: PathBuf,
    program: Command,
    prompt: String,
    saved: Option<String>,
) -> Result<(String, Option<String>)> {
    let (_child, input, output) = process::spawn(program)?;
    let transport = ByteStreams::new(input.compat_write(), output.compat());
    let collected = Arc::new(Mutex::new(Progress::default()));
    let target = collected.clone();
    let current_report = collected.clone();
    let announced = collected.clone();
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
                let call = announced.lock().whole(request.tool_call);
                let result = permission.answer(call, &request.options).await;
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
                // Forget replayed output; keep the tool calls the session already reported.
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

/// How long a work report may grow.
const REPORT_CHARS: usize = 24_000;

/// Streams ACP session updates into the work report and remembers the tool call
/// each later update or permission request belongs to.
#[derive(Default)]
struct Progress {
    report: String,
    calls: HashMap<ToolCallId, ToolCall>,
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
                self.calls.insert(call.tool_call_id.clone(), call.clone());
                let name = self.name_of(&call.tool_call_id);
                self.push(&format!("\n[作業報告] ツール {name}: {}\n", call.title));
            }
            SessionUpdate::ToolCallUpdate(update) => {
                if let Some(call) = self.calls.get_mut(&update.tool_call_id) {
                    call.update(update.fields.clone());
                }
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

    /// The call a permission request is about: a request carries only what
    /// changed since the agent announced the call, so its kind, its name or its
    /// input may have been said before.
    fn whole(&self, request: ToolCallUpdate) -> ToolCallUpdate {
        let Some(mut call) = self.calls.get(&request.tool_call_id).cloned() else {
            return request;
        };
        call.update(request.fields);
        call.into()
    }

    fn name_of(&self, id: &ToolCallId) -> String {
        self.calls
            .get(id)
            .and_then(|call| call.name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    fn push(&mut self, text: &str) {
        let room = REPORT_CHARS.saturating_sub(self.report.chars().count());
        if room > 0 {
            self.report.push_str(truncate(text, room));
        }
    }
}

/// What an approval of an ACP tool call is bound to: all the agent said of the
/// call, but not how far it has come, nor its id, which is new each time and would
/// keep a standing allow from ever matching.
fn arguments_of(call: &ToolCallUpdate) -> Result<Map<String, Value>> {
    let mut said = call.fields.clone();
    said.status = None;
    said.raw_output = None;
    Ok(serde_json::from_value(serde_json::to_value(said)?)?)
}

/// What an ACP tool call acts on: the paths it names, and the command it runs as
/// its raw input, else its title or name. A call whose kind the agent never said
/// may run one, so it is held to the same.
fn subjects_of(call: &ToolCallUpdate) -> Vec<Subject> {
    let mut subjects = Vec::new();
    if matches!(call.fields.kind, None | Some(ToolKind::Execute)) {
        let command = call
            .fields
            .raw_input
            .as_ref()
            .and_then(|raw| serde_json::to_string(raw).ok())
            .or_else(|| call.fields.title.clone())
            .or_else(|| call.fields.name.clone());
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
mod tests {
    use super::*;
    use crate::testing::{TestHost, child, run, running};
    use ene_rpc::{self as w, approval_answer::Choice};
    use std::time::Duration;

    /// The connection to the agent these tests start, saved.
    async fn agent_connection(host: &TestHost) -> Result<w::Connection> {
        let connection = crate::testing::agent("agent", "agent", &[]);
        host.call(async move |actor| actor.put_connection(connection).await)
            .await
    }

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

    /// The agent says what a call is once, when it announces it, and asks about
    /// it with only what is new.
    #[test]
    fn a_permission_request_is_read_with_what_the_call_already_said() {
        let mut progress = Progress::default();
        let announced = |id: &'static str, kind| {
            SessionUpdate::ToolCall(ToolCall::new(id, "Terminal").name("bash").kind(kind))
        };
        let request = |id: &'static str| {
            let fields = ToolCallUpdateFields::new()
                .title("cargo test")
                .raw_input(json!({"command": "cargo test"}));
            ToolCallUpdate::new(id, fields)
        };
        progress.apply(&announced("tc-7", ToolKind::Execute));
        let call = progress.whole(request("tc-7"));
        assert_eq!(call.fields.name.as_deref(), Some("bash"));
        assert_eq!(call.fields.title.as_deref(), Some("cargo test"));
        let command = Subject::Command(vec![r#"{"command":"cargo test"}"#.into()]);
        assert_eq!(subjects_of(&call), std::slice::from_ref(&command));

        // A call announced as something else is approved as that tool.
        progress.apply(&announced("tc-8", ToolKind::Fetch));
        assert_eq!(subjects_of(&progress.whole(request("tc-8"))), []);

        // One the agent never described is held to its exact arguments.
        assert_eq!(subjects_of(&progress.whole(request("tc-9"))), [command]);
    }

    #[test]
    fn a_long_message_stays_inside_the_character_budget() {
        let mut progress = Progress::default();
        progress.apply(&SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("あ".repeat(30_000))),
        )));
        assert_eq!(progress.report.chars().count(), 24_000);
    }

    /// Everything the agent said of a call is on the card and in the approval, a
    /// change to a file included, and nothing that only tells one call from the
    /// next.
    #[test]
    fn an_approval_is_bound_to_all_the_agent_said_of_the_call() -> Result<()> {
        let fields = ToolCallUpdateFields::new()
            .title("Write the report")
            .name("fs.write")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .content(vec![ToolCallContent::Diff(
                Diff::new("/tmp/out.txt", "after").old_text("before".to_owned()),
            )])
            .locations(vec![ToolCallLocation::new("/tmp/out.txt")]);
        assert_eq!(
            Value::Object(arguments_of(&ToolCallUpdate::new("tc-2", fields))?),
            json!({
                "title": "Write the report",
                "name": "fs.write",
                "kind": "edit",
                "content": [{
                    "type": "diff",
                    "path": "/tmp/out.txt",
                    "oldText": "before",
                    "newText": "after",
                }],
                "locations": [{"path": "/tmp/out.txt"}],
            })
        );
        Ok(())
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

        // With neither, its name still keeps it a command.
        let fields = ToolCallUpdateFields::new().name("bash");
        assert_eq!(
            subjects_of(&ToolCallUpdate::new("tc-10", fields)),
            [Subject::Command(vec!["bash".into()])]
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

    /// A person at the card of one agent's connection.
    struct Asked {
        host: TestHost,
        permission: HarnessPermission,
    }

    impl Asked {
        async fn start() -> Result<Self> {
            let host = TestHost::new().await?;
            let permission = HarnessPermission {
                host: host.host.clone(),
                operation: run(&host).await?,
                connection: agent_connection(&host).await?,
            };
            Ok(Self { host, permission })
        }

        /// What the agent is told when a person answers the card with `choice`.
        async fn answered(&mut self, call: ToolCallUpdate, choice: Choice) -> Result<bool> {
            let asked = tokio::spawn(outcome(self.permission.clone(), call));
            let card = self.host.next_card().await?;
            self.host.answer(&card, choice).await?;
            Ok(asked.await?)
        }

        /// What the agent is told when no person is there to answer a card.
        async fn unasked(&self, call: ToolCallUpdate) -> Result<bool> {
            let asked = outcome(self.permission.clone(), call);
            tokio::time::timeout(Duration::from_secs(5), asked)
                .await
                .context("the call waits on a card")
        }
    }

    /// Whether the agent is told it may make `call`.
    async fn outcome(permission: HarnessPermission, call: ToolCallUpdate) -> bool {
        let options = [
            PermissionOption::new("yes", "Allow", PermissionOptionKind::AllowOnce),
            PermissionOption::new("no", "Reject", PermissionOptionKind::RejectOnce),
        ];
        match permission.answer(call, &options).await {
            RequestPermissionOutcome::Selected(chosen) => chosen.option_id.to_string() == "yes",
            _ => false,
        }
    }

    /// A shell call as an agent asks about it, which says no kind of its own.
    fn shell(id: &'static str, command: &str) -> ToolCallUpdate {
        let fields = ToolCallUpdateFields::new()
            .name("bash")
            .title("Run a command")
            .raw_input(json!({"command": command}));
        ToolCallUpdate::new(id, fields)
    }

    /// The agent numbers every call anew, so the number is no part of what a
    /// standing allow is bound to: the same command runs unasked the next time,
    /// and any other command still asks.
    #[tokio::test]
    async fn always_allowing_a_command_covers_its_next_call() -> Result<()> {
        let mut agent = Asked::start().await?;
        let command = |id, command| {
            let mut call = shell(id, command);
            call.fields.kind = Some(ToolKind::Execute);
            call
        };
        let first = command("call-1", "cargo test");
        assert!(agent.answered(first, Choice::AlwaysAllow).await?);
        assert!(agent.unasked(command("call-2", "cargo test")).await?);
        let other = command("call-3", "cargo clean");
        assert!(!agent.answered(other, Choice::Deny).await?);
        Ok(())
    }

    /// An agent may leave the kind out of its request. Allowing that call always
    /// must not allow every command of the tool.
    #[tokio::test]
    async fn a_request_without_a_kind_is_allowed_for_its_exact_arguments() -> Result<()> {
        let mut agent = Asked::start().await?;
        let first = shell("call-1", "cargo test");
        assert!(agent.answered(first, Choice::AlwaysAllow).await?);
        assert!(agent.unasked(shell("call-2", "cargo test")).await?);
        let other = shell("call-3", "cargo clean");
        assert!(!agent.answered(other, Choice::Deny).await?);
        Ok(())
    }

    /// Two runs of one external agent may be in flight: every run starts its own
    /// process, so each run's call reaches the card of its own run and is
    /// answered on its own.
    #[tokio::test]
    async fn two_runs_of_one_agent_may_be_in_flight() -> Result<()> {
        let mut host = TestHost::new().await?;
        let connection = agent_connection(&host).await?;
        let (first, second) = host
            .call(async move |actor| {
                Ok::<_, anyhow::Error>((
                    running(actor, "first", "ene").await?,
                    running(actor, "second", "ene").await?,
                ))
            })
            .await?;
        let permission = |operation| HarnessPermission {
            host: host.host.clone(),
            operation,
            connection: connection.clone(),
        };
        let asking = [
            tokio::spawn(outcome(
                permission(first.clone()),
                shell("call-1", "cargo test"),
            )),
            tokio::spawn(outcome(
                permission(second.clone()),
                shell("call-2", "cargo build"),
            )),
        ];
        // Each run asks its own card, and a person answers both.
        let expected = [
            w::approval::Scope::RunId(first.scope.id().to_owned()),
            w::approval::Scope::RunId(second.scope.id().to_owned()),
        ];
        let mut raised = Vec::new();
        for _ in 0..2 {
            let card = host.next_card().await?;
            raised.push(card.scope.clone().expect("a card of a run or a turn"));
            host.answer(&card, Choice::Allow).await?;
        }
        let counted = |scope: &w::approval::Scope| raised.iter().filter(|it| *it == scope).count();
        assert!(
            expected.iter().all(|scope| counted(scope) == 1),
            "one card of its own for each run: {raised:?}"
        );
        for asked in asking {
            assert!(asked.await?, "both runs were told they may");
        }
        Ok(())
    }

    /// An agent that keeps one session, and says what it is told.
    #[tokio::test]
    #[ignore = "the agent of another test"]
    async fn agent() -> Result<()> {
        const KEPT: &str = "retained-session";
        fn say(
            client: &ConnectionTo<Client>,
            text: ContentBlock,
        ) -> agent_client_protocol::Result<()> {
            let text = SessionUpdate::AgentMessageChunk(ContentChunk::new(text));
            client.send_notification(SessionNotification::new(KEPT, text))
        }
        if child::told().is_none() {
            return Ok(());
        }
        let agent = Agent
            .v1()
            .on_receive_request(
                async |_: InitializeRequest, responder, _| {
                    let able = AgentCapabilities::new().load_session(true);
                    let ready = InitializeResponse::new(ProtocolVersion::V1);
                    responder.respond(ready.agent_capabilities(able))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |_: NewSessionRequest, responder, _| {
                    responder.respond(NewSessionResponse::new(KEPT))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |asked: LoadSessionRequest, responder, client| {
                    assert_eq!(asked.session_id, KEPT.into());
                    say(&client, "old reply, not this run".into())?;
                    responder.respond(LoadSessionResponse::new())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |asked: PromptRequest, responder, client| {
                    assert_eq!(asked.session_id, KEPT.into());
                    for told in asked.prompt {
                        say(&client, told)?;
                    }
                    responder.respond(PromptResponse::new(StopReason::EndTurn))
                },
                agent_client_protocol::on_receive_request!(),
            );
        Ok(agent
            .connect_to(agent_client_protocol::Stdio::new())
            .await?)
    }

    #[tokio::test]
    async fn an_agent_resumes_its_session_and_its_old_replies_are_no_report() -> Result<()> {
        let host = TestHost::new().await?;
        let mut operation = run(&host).await?;
        operation.brief = "new instruction only".into();
        let permission = HarnessPermission {
            host: host.host.clone(),
            operation,
            connection: Connection::default(),
        };
        let folder = tempfile::tempdir()?;
        let line = child::command(concat!(module_path!(), "::agent"));
        let ask = |prompt: &str, saved| {
            let mut program = process::prepare(&line[0], None);
            program.args(&line[1..]);
            let folder = folder.path().to_owned();
            acp(permission.clone(), folder, program, prompt.into(), saved)
        };
        let (first, saved) = ask("first prompt", None).await?;
        assert_eq!(first, "first prompt");
        assert_eq!(saved.as_deref(), Some("retained-session"));
        let (second, _) = ask("previous context plus new instructions", saved).await?;
        assert_eq!(second, "new instruction only");
        Ok(())
    }
}
