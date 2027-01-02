//! The work folder's tools: the same table the desktop offers, approved here.
//!
//! Every call is bound to the exact folder, the arguments, and the path or
//! command it acts on before a person is asked for it. A call the tool cannot
//! parse is refused before a card is raised, and an edit is bound to the
//! version it names by the `revision` argument the approval covers.

use crate::{
    actor::Host,
    agent::ToolOutput,
    approval::Operation,
    error::{denied, invalid},
};
use anyhow::Result;
use ene_core::policy::{PermissionIntent, Subject};
use ene_rpc as w;
use ene_workspace::{
    Workspace as Files,
    tools::{self, Tool as Spec},
};
use serde_json::{Map, Value};
use std::{path::Path, sync::Arc};

/// The label a person reads for this receiver, which is a folder on the host.
const RECEIVER_LABEL: &str = "ホストの作業フォルダー";

#[derive(Clone)]
pub(crate) struct Workspace {
    files: Arc<Files>,
}

impl Workspace {
    pub(crate) fn open(root: &Path) -> Result<Self> {
        Ok(Self {
            files: Arc::new(Files::open(root)?),
        })
    }

    /// The folder's tools, one per entry of the same table the desktop offers.
    /// Each holds the spec it runs, so nothing joins a definition to an
    /// implementation by what the model called.
    pub(crate) fn tools(&self) -> Result<Vec<crate::tools::Tool>> {
        let offer = |spec: &'static Spec| {
            let workspace = self.clone();
            crate::tools::Tool::external(
                spec.name,
                spec.description,
                (spec.schema)(),
                move |host, caller, arguments| {
                    let workspace = workspace.clone();
                    async move {
                        let operation = caller.operation();
                        workspace.invoke(&host, &operation, spec, arguments).await
                    }
                },
            )
        };
        tools::tools().iter().map(offer).collect()
    }

    /// Approves one call and runs it. The arguments are validated first, so an
    /// invalid call never raises a card.
    async fn invoke(
        &self,
        host: &Host,
        operation: &Operation,
        tool: &'static Spec,
        arguments: Map<String, Value>,
    ) -> Result<ToolOutput> {
        tool.validate(&arguments)
            .map_err(|error| invalid(error.to_string()))?;
        let mut intent = PermissionIntent::new(
            format!("workspace/{}", self.files.path().display()),
            format!("work.{}", tool.name),
            arguments.clone(),
        )?
        .read_only(tool.read_only)
        .titled(tool.title)
        .known_as(RECEIVER_LABEL);
        if let Some(named) = tool.subject_of(&arguments)? {
            intent = intent.subject(subject(tool, named));
        }
        let (files, cancel) = (self.files.clone(), operation.cancel.clone());
        let arguments = Value::Object(arguments);
        crate::approval::guarded(
            host,
            operation,
            intent,
            // The file capability is the receiver the approval was verified
            // against, so the call changes nothing on the actor before it runs.
            async |_actor, _intent| Ok(()),
            move |()| async move {
                // A cancelled run drops the future, which kills a command and its
                // whole group or job.
                let run = tools::run(&files, tool, arguments);
                let output = match cancel.run_until_cancelled(run).await {
                    None => return Err(denied("work stopped")),
                    // What is wrong with the call is for the model to put right.
                    Some(Err(error)) => return Ok(ToolOutput::failed(error.to_string())),
                    Some(Ok(output)) => output,
                };
                Ok(ToolOutput {
                    text: output.metadata.to_string(),
                    frame: output.picture.map(w::ScreenFrame::new),
                    failed: false,
                })
            },
        )
        .await
    }
}

/// The thing a call acts on, as its tool declares it: a path inside the folder,
/// or a command that is approved per command.
fn subject(tool: &Spec, named: String) -> Subject {
    match tool.subject {
        tools::Subject::Path => Subject::Path(named),
        tools::Subject::Command => Subject::Command(vec![named]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestActor, TestHost, refusal, run as live_run};
    use ene_rpc::{self as w, approval_answer::Choice};
    use serde_json::json;

    /// The work folder of the host under test.
    fn workspace(host: &TestHost) -> Result<Workspace> {
        let root = host.state().join("work");
        std::fs::create_dir_all(&root)?;
        Workspace::open(&root)
    }

    fn arguments(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    /// What a call answered, as the JSON it wrote.
    fn answered(output: &ToolOutput) -> Result<Value> {
        Ok(serde_json::from_str(&output.text)?)
    }

    /// The workspace tool `name`, as the table this host offers declares it.
    fn spec(name: &str) -> &'static Spec {
        tools::tool(name).expect("a workspace tool")
    }

    /// Runs one call in the background, so the card it raises can be answered.
    fn spawn(
        host: &Host,
        workspace: &Workspace,
        spec: &'static Spec,
        value: Value,
    ) -> tokio::task::JoinHandle<Result<ToolOutput>> {
        let (host, workspace) = (host.clone(), workspace.clone());
        tokio::spawn(async move {
            let operation = live_run(&host).await?;
            workspace
                .invoke(&host, &operation, spec, arguments(&value))
                .await
        })
    }

    /// A change waits for a person and is bound to the path it names; a
    /// read-only tool changes nothing, so it runs without a card.
    #[tokio::test]
    async fn a_change_is_approved_and_a_read_is_not() -> Result<()> {
        let mut host = TestHost::new().await?;
        let workspace = workspace(&host)?;
        std::fs::write(host.state().join("work/notes.md"), "before")?;
        let read = workspace
            .invoke(
                &host,
                &live_run(&host).await?,
                spec("read"),
                arguments(&json!({"path": "notes.md"})),
            )
            .await?;
        assert_eq!(answered(&read)?["text"], "before");
        assert!(host.cards().is_empty(), "a read raises no card");

        let write = spawn(
            &host,
            &workspace,
            spec("write"),
            json!({"path": "created.md", "content": "after"}),
        );
        let card = host.next_card().await?;
        assert_eq!(card.operation, "work.write");
        assert_eq!(card.title, "ファイルを作成・上書きする");
        assert_eq!(card.receiver_label, RECEIVER_LABEL);
        assert_eq!(card.subjects, ["created.md"]);
        assert_eq!(card.risk.as_known(), Some(w::ApprovalRisk::Change));
        assert!(
            !host.state().join("work/created.md").exists(),
            "nothing is written before the answer"
        );
        host.answer(&card, Choice::Allow).await?;
        write.await??;
        assert_eq!(
            std::fs::read_to_string(host.state().join("work/created.md"))?,
            "after"
        );
        Ok(())
    }

    /// An edit waits for a person too, and is bound to the revision the read
    /// named, which the card covers. One that no longer fits the file changes
    /// nothing, and says so to the model that asked.
    #[tokio::test]
    async fn an_edit_is_approved_with_the_revision_it_names() -> Result<()> {
        let mut host = TestHost::new().await?;
        let workspace = workspace(&host)?;
        std::fs::write(host.state().join("work/notes.md"), "one\ntwo\n")?;
        let read = workspace
            .invoke(
                &host,
                &live_run(&host).await?,
                spec("read"),
                arguments(&json!({"path": "notes.md"})),
            )
            .await?;
        let revision = answered(&read)?["revision"]
            .as_str()
            .expect("a revision")
            .to_owned();
        let call = json!({"path": "notes.md", "revision": revision, "edits": [{"oldText": "two", "newText": "three"}]});
        let edit = spawn(&host, &workspace, spec("edit"), call.clone());
        let card = host.next_card().await?;
        assert_eq!(card.operation, "work.edit");
        assert_eq!(card.title, "ファイルの一部を書き換える");
        assert_eq!(card.subjects, ["notes.md"]);
        host.answer(&card, Choice::Allow).await?;
        edit.await??;
        assert_eq!(
            std::fs::read_to_string(host.state().join("work/notes.md"))?,
            "one\nthree\n"
        );
        let stale = spawn(&host, &workspace, spec("edit"), call);
        let card = host.next_card().await?;
        host.answer(&card, Choice::Allow).await?;
        let refused = stale.await??;
        assert!(
            refused.failed && refused.text.contains("changed"),
            "{}",
            refused.text
        );
        Ok(())
    }

    /// A rule pattern reads the path the call names, never the tool's name, and
    /// an argument set the tool cannot parse is refused before a card.
    #[tokio::test]
    async fn a_deny_rule_matches_the_path_and_an_invalid_call_never_asks() -> Result<()> {
        let mut host = TestHost::new().await?;
        let workspace = workspace(&host)?;
        host.call(async move |actor| {
            let deny = w::Rule {
                operation: "work.*".into(),
                pattern: "secret*".into(),
                effect: w::RuleEffect::Deny.into(),
                ..Default::default()
            };
            actor.put_rule(deny).await.map(|_| ())
        })
        .await?;
        let operation = live_run(&host).await?;
        for (name, call) in [
            ("write", json!({"path": "secret.txt", "content": "x"})),
            (
                "edit",
                json!({"path": "secret.txt", "revision": "", "edits": []}),
            ),
        ] {
            let invoked = workspace.invoke(&host, &operation, spec(name), arguments(&call));
            assert_eq!(
                refusal(invoked.await),
                "operation prohibited",
                "{name} on the path the rule names"
            );
        }
        let invalid = workspace
            .invoke(&host, &operation, spec("write"), Map::new())
            .await;
        assert!(
            invalid.is_err(),
            "the arguments a card would cover are required"
        );
        assert!(
            host.cards().is_empty(),
            "neither a denied call nor an invalid one raises a card"
        );
        Ok(())
    }

    /// A command is approved for its exact command line: the standing rule
    /// covers that one command and no other, and no grant applies at all.
    #[tokio::test]
    async fn a_command_is_approved_for_its_exact_command_only() -> Result<()> {
        let mut host = TestHost::new().await?;
        let workspace = workspace(&host)?;
        let shell = spec(if cfg!(windows) { "powershell" } else { "bash" });
        let first = spawn(&host, &workspace, shell, json!({"command": "echo inside"}));
        let card = host.next_card().await?;
        assert_eq!(card.subjects, ["echo inside"]);
        assert_eq!(card.risk.as_known(), Some(w::ApprovalRisk::Command));
        assert!(!card.for_scope, "a command is never granted for its scope");
        let rule = card.always.clone().into_option().expect("a standing rule");
        assert_eq!(
            rule.arguments_json,
            json!({"command": "echo inside"}).to_string()
        );
        host.answer(&card, Choice::AlwaysAllow).await?;
        assert_eq!(answered(&first.await??)?["exit_code"], 0);

        // The same command is allowed without asking, and no other one is.
        let repeated = spawn(&host, &workspace, shell, json!({"command": "echo inside"}));
        assert_eq!(answered(&repeated.await??)?["exit_code"], 0);
        assert!(host.cards().is_empty(), "the saved rule covers it");
        let other = spawn(
            &host,
            &workspace,
            shell,
            json!({"command": "echo elsewhere"}),
        );
        let card = host.next_card().await?;
        assert_eq!(card.subjects, ["echo elsewhere"]);
        host.answer(&card, Choice::Deny).await?;
        assert!(other.await?.is_err(), "a person refused this command");
        Ok(())
    }

    /// A run that ended before the call never runs it, and never asks.
    #[tokio::test]
    async fn a_cancelled_run_does_not_execute() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        std::fs::create_dir_all(actor.state.join("work"))?;
        let workspace = Workspace::open(&actor.state.join("work"))?;
        let operation = actor.test_run("ene");
        operation.cancel.cancel();
        let call = json!({"path": "created.md", "content": "after"});
        let refused = workspace
            .invoke(&actor.host, &operation, spec("write"), arguments(&call))
            .await;
        assert!(refused.is_err(), "a stopped run runs nothing");
        assert!(
            !actor.state.join("work/created.md").exists(),
            "it never ran"
        );
        assert!(actor.approvals.cards().next().is_none());
        Ok(())
    }
}
