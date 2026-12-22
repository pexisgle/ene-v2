//! The work folder's tools: the same table the desktop offers, approved here.
//!
//! Every call is bound to the exact folder, the arguments, and the path or
//! command it acts on before a person is asked for it. A call the tool cannot
//! parse is refused before a card is raised, and an edit is bound to the
//! version it names by the `revision` argument the approval covers.

use crate::{
    actor::Host,
    approval::{Operation, Outcome},
    error::denied,
};
use anyhow::{Context, Result};
use ene_core::policy::{PermissionIntent, Risk, Subject};
use ene_rpc as w;
use ene_workspace::{
    Workspace as Files,
    tools::{self, Output, Tool as Spec},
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
    pub(crate) fn from_env() -> Result<Option<Self>> {
        let Some(root) = std::env::var_os("ENE_WORKSPACE") else {
            return Ok(None);
        };
        Ok(Some(Self::open(Path::new(&root))?))
    }

    fn open(root: &Path) -> Result<Self> {
        Ok(Self {
            files: Arc::new(Files::open(root)?),
        })
    }

    /// Approves one call and runs it. The arguments are validated first, so an
    /// invalid call never raises a card.
    pub(crate) async fn invoke(
        &self,
        host: &Host,
        operation: &Operation,
        tool: &'static Spec,
        arguments: Map<String, Value>,
    ) -> Result<Output> {
        tool.validate(&arguments)?;
        let mut intent = PermissionIntent::new(
            format!("workspace/{}", self.files.path().display()),
            format!("work.{}", tool.name),
            arguments.clone(),
        )?
        .risk(if tool.read_only {
            Risk::ReadOnly
        } else {
            Risk::Write
        })
        .title(tool.title)
        .receiver_label(RECEIVER_LABEL);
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
            |_actor, _intent| Box::pin(async { Ok(()) }),
            move |()| async move {
                // A cancelled run drops the future, which kills a command and its
                // whole group or job.
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(denied("work stopped")),
                    output = tools::run(&files, tool, arguments) => output,
                }
            },
        )
        .await
    }
}

/// The folder's tools, one per entry of the same table the desktop offers. Each
/// holds the spec it runs, so nothing joins a definition to an implementation by
/// what the model called.
pub(crate) fn tools() -> Result<Vec<crate::tools::Tool>> {
    tools::tools()
        .iter()
        .map(|spec| {
            crate::tools::Tool::new(
                spec.name,
                spec.description,
                (spec.schema)(),
                move |host, caller, arguments| {
                    Box::pin(async move {
                        let operation = caller.operation();
                        host.call(move |actor| {
                            Box::pin(async move { caller.check(actor, false).await })
                        })
                        .await?;
                        let workspace = host
                            .workspace
                            .as_ref()
                            .context("workspace tools unavailable")?;
                        let output = workspace.invoke(&host, &operation, spec, arguments).await?;
                        let frame = output.image.map(|image| w::ScreenFrame {
                            id: crate::actor::id(),
                            jpeg: image.jpeg,
                            width: image.width,
                            height: image.height,
                            ..Default::default()
                        });
                        Ok(crate::model::ToolOutput {
                            text: output.metadata.to_string(),
                            frame,
                        })
                    })
                },
            )
        })
        .collect()
}

/// The thing a call acts on, as its tool declares it: a path inside the folder,
/// or a command that is approved per command.
fn subject(tool: &Spec, named: String) -> Subject {
    match tool.subject {
        tools::Subject::Path => Subject::Path(named),
        tools::Subject::Command => Subject::Command(vec![named]),
    }
}

/// A tool result that returned is a call that ran.
impl Outcome for Output {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{actor::Actor, approval::answer};
    use ene_rpc::{self as w, approval_answer::Choice, event::Payload};
    use serde_json::json;
    use std::time::Duration;

    type Running = tokio::task::JoinHandle<()>;
    type Card = tokio::sync::broadcast::Receiver<w::Event>;

    async fn boot() -> Result<(tempfile::TempDir, Host, Running)> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        Ok((state, host, running))
    }

    async fn stop(host: &Host, running: Running) -> Result<()> {
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    /// The work folder this test approves and runs calls against.
    fn workspace(state: &tempfile::TempDir) -> Result<Workspace> {
        std::fs::create_dir_all(state.path().join("work"))?;
        Workspace::open(&state.path().join("work"))
    }

    /// A call of a run that has not ended, which this test answers itself.
    fn operation(host: &Host) -> Operation {
        Operation {
            companion: "ene".into(),
            run: String::new(),
            brief: String::new(),
            cancel: host.shutdown.child_token(),
        }
    }

    fn arguments(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    async fn events(host: &Host) -> Result<Card> {
        host.call(|actor| Box::pin(async { Ok(actor.events.subscribe()) }))
            .await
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
    ) -> tokio::task::JoinHandle<Result<Output>> {
        let (host, workspace) = (host.clone(), workspace.clone());
        tokio::spawn(async move {
            workspace
                .invoke(&host, &operation(&host), spec, arguments(&value))
                .await
        })
    }

    async fn next_card(events: &mut Card) -> Result<w::Approval> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = events.recv().await?;
                if let Some(Payload::Approval(card)) = event.payload {
                    return Ok::<_, anyhow::Error>(*card);
                }
            }
        })
        .await?
    }

    /// The cards raised so far, which a read-only or refused call leaves empty.
    fn cards(events: &mut Card) -> Vec<w::Approval> {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event.payload? {
                Payload::Approval(card) => Some(*card),
                _ => None,
            })
            .collect()
    }

    async fn allow(host: &Host, card: &w::Approval, choice: Choice) -> Result<()> {
        let request = w::ApprovalAnswer {
            id: card.id.clone(),
            choice: choice.into(),
            ..Default::default()
        };
        host.call(move |actor| Box::pin(answer(actor, request)))
            .await?;
        Ok(())
    }

    async fn save(host: &Host, rule: w::Rule) -> Result<()> {
        host.call(move |actor| Box::pin(async move { actor.put_rule(rule).await.map(|_| ()) }))
            .await
    }

    /// A change waits for a person and is bound to the path it names; a
    /// read-only tool changes nothing, so it runs without a card.
    #[tokio::test]
    async fn a_change_is_approved_and_a_read_is_not() -> Result<()> {
        let (state, host, running) = boot().await?;
        let workspace = workspace(&state)?;
        let mut events = events(&host).await?;
        std::fs::write(state.path().join("work/notes.md"), "before")?;

        let read = workspace
            .invoke(
                &host,
                &operation(&host),
                spec("read"),
                arguments(&json!({"path": "notes.md"})),
            )
            .await?;
        assert_eq!(read.metadata["text"], "before");
        assert!(cards(&mut events).is_empty(), "a read raises no card");

        let write = spawn(
            &host,
            &workspace,
            spec("write"),
            json!({"path": "created.md", "content": "after"}),
        );
        let card = next_card(&mut events).await?;
        assert_eq!(card.operation, "work.write");
        assert_eq!(card.title, "ファイルを作成・上書きする");
        assert_eq!(card.receiver_label, RECEIVER_LABEL);
        assert_eq!(card.subjects, ["created.md"]);
        assert_eq!(card.risk.as_known(), Some(w::ApprovalRisk::Change));
        assert!(
            !state.path().join("work/created.md").exists(),
            "nothing is written before the answer"
        );
        allow(&host, &card, Choice::Allow).await?;
        write.await??;
        assert_eq!(
            std::fs::read_to_string(state.path().join("work/created.md"))?,
            "after"
        );
        stop(&host, running).await
    }

    /// An edit waits for a person too, and its deletion waits to be approved
    /// with the revision the card covers.
    #[tokio::test]
    async fn an_edit_is_approved_with_the_revision_it_names() -> Result<()> {
        let (state, host, running) = boot().await?;
        let workspace = workspace(&state)?;
        let mut events = events(&host).await?;
        std::fs::write(state.path().join("work/notes.md"), "one\ntwo\n")?;
        let read = workspace
            .invoke(
                &host,
                &operation(&host),
                spec("read"),
                arguments(&json!({"path": "notes.md"})),
            )
            .await?;
        let revision = read.metadata["revision"].as_str().expect("a revision");
        let edit = spawn(
            &host,
            &workspace,
            spec("edit"),
            json!({"path": "notes.md", "revision": revision, "edits": [{"oldText": "two", "newText": "three"}]}),
        );
        let card = next_card(&mut events).await?;
        assert_eq!(card.operation, "work.edit");
        assert_eq!(card.title, "ファイルの一部を書き換える");
        assert_eq!(card.subjects, ["notes.md"]);
        allow(&host, &card, Choice::Allow).await?;
        edit.await??;
        assert_eq!(
            std::fs::read_to_string(state.path().join("work/notes.md"))?,
            "one\nthree\n"
        );
        stop(&host, running).await
    }

    /// A rule pattern reads the path the call names, never the tool's name, and
    /// an argument set the tool cannot parse is refused before a card.
    #[tokio::test]
    async fn a_deny_rule_matches_the_path_and_an_invalid_call_never_asks() -> Result<()> {
        let (state, host, running) = boot().await?;
        let workspace = workspace(&state)?;
        let mut events = events(&host).await?;
        save(
            &host,
            w::Rule {
                operation: "work.*".into(),
                pattern: "secret*".into(),
                effect: w::RuleEffect::Deny.into(),
                ..Default::default()
            },
        )
        .await?;
        for (name, call) in [
            ("write", json!({"path": "secret.txt", "content": "x"})),
            (
                "edit",
                json!({"path": "secret.txt", "revision": "", "edits": []}),
            ),
        ] {
            let refused = workspace
                .invoke(&host, &operation(&host), spec(name), arguments(&call))
                .await;
            assert_eq!(
                refused.map(|_| ()).unwrap_err().to_string(),
                "operation prohibited",
                "{name} on the path the rule names"
            );
        }
        let invalid = workspace
            .invoke(&host, &operation(&host), spec("write"), Map::new())
            .await;
        assert!(
            invalid.is_err(),
            "the arguments a card would cover are required"
        );
        assert!(
            cards(&mut events).is_empty(),
            "neither a denied call nor an invalid one raises a card"
        );
        stop(&host, running).await
    }

    /// A command is approved for its exact command line: the standing rule
    /// covers that one command and no other, and no run grant applies at all.
    #[tokio::test]
    async fn a_command_is_approved_for_its_exact_command_only() -> Result<()> {
        let (state, host, running) = boot().await?;
        let workspace = workspace(&state)?;
        let mut events = events(&host).await?;
        let shell = spec(if cfg!(windows) { "powershell" } else { "bash" });
        let first = spawn(&host, &workspace, shell, json!({"command": "echo inside"}));
        let card = next_card(&mut events).await?;
        assert_eq!(card.subjects, ["echo inside"]);
        assert_eq!(card.risk.as_known(), Some(w::ApprovalRisk::Command));
        assert!(!card.for_run, "a command is never granted for the run");
        let rule = card.always.clone().into_option().expect("a standing rule");
        assert_eq!(
            rule.arguments_json,
            json!({"command": "echo inside"}).to_string()
        );
        allow(&host, &card, Choice::AlwaysAllow).await?;
        assert_eq!(first.await??.metadata["exit_code"], 0);

        // The same command is allowed without asking, and no other one is.
        let repeated = spawn(&host, &workspace, shell, json!({"command": "echo inside"}));
        assert_eq!(repeated.await??.metadata["exit_code"], 0);
        assert!(cards(&mut events).is_empty(), "the saved rule covers it");
        let other = spawn(
            &host,
            &workspace,
            shell,
            json!({"command": "echo elsewhere"}),
        );
        let card = next_card(&mut events).await?;
        assert_eq!(card.subjects, ["echo elsewhere"]);
        allow(&host, &card, Choice::Deny).await?;
        assert!(other.await?.is_err(), "a person refused this command");
        stop(&host, running).await
    }

    /// A run that ended before the call never runs it, and never asks.
    #[tokio::test]
    async fn a_cancelled_run_does_not_execute() -> Result<()> {
        let (state, host, running) = boot().await?;
        let workspace = workspace(&state)?;
        let mut events = events(&host).await?;
        let operation = operation(&host);
        operation.cancel.cancel();
        let refused = workspace
            .invoke(
                &host,
                &operation,
                spec("write"),
                arguments(&json!({"path": "created.md", "content": "after"})),
            )
            .await;
        assert!(refused.is_err(), "a stopped run runs nothing");
        assert!(
            !state.path().join("work/created.md").exists(),
            "it never ran"
        );
        assert_eq!(cards(&mut events), []);
        stop(&host, running).await
    }
}
