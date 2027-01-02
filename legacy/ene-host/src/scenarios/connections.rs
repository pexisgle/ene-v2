//! What a connection is, what it is reached with, and what a call on one keeps.
//!
//! A connection is how the host reaches a provider, a tool server or an agent. A
//! test configures one the way a person does, so what it reads is what the person
//! would see.

use crate::testing::{Reply, Scripted, TestHost, child, command, connection_to, mcp};
use anyhow::Result;
use ene_rpc::{self as w, RuleEffect, approval_answer::Choice, model_selection::Role};
use rmcp::{ServiceExt as _, handler::server::wrapper::Parameters, tool, tool_router};
use serde_json::json;

/// An MCP server with one tool.
struct Echo;

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Said {
    text: String,
}

#[tool_router(server_handler)]
impl Echo {
    #[tool(description = "Echo the text back.")]
    fn echo(&self, Parameters(said): Parameters<Said>) -> String {
        format!("ECHO: {}", said.text)
    }
}

#[tokio::test]
#[ignore = "the MCP server of another test"]
async fn echo() -> Result<()> {
    if child::told().is_some() {
        let server = Echo.serve(rmcp::transport::stdio()).await?;
        server.waiting().await?;
    }
    Ok(())
}

/// The work model calls the tool the server offers and reports what it answered;
/// the turn that reports the run says what it read.
#[tokio::test]
async fn what_an_approved_mcp_tool_answers_reaches_the_person() -> Result<()> {
    const ECHOED: &str = "ECHO: hello";
    let models = Scripted::start().await?;
    let call = Reply::call_offered("mcp_", json!({"text": "hello"}));
    models.answer(Role::Work, [call, Reply::say("The server echoed.")]);
    models.answer(Role::Dialogue, [Reply::say("It works.")]);
    let mut host = TestHost::with(&models, &[Role::Work, Role::Dialogue]).await?;
    let line = child::command(concat!(module_path!(), "::echo"));
    let line: Vec<&str> = line.iter().map(String::as_str).collect();
    let server = w::McpServer {
        tools: vec!["echo".into()],
        ..mcp(command(line[0], &line[1..]))
    };
    host.call(async |actor| actor.put_connection(connection_to("echo", server)).await)
        .await?;
    host.rule(RuleEffect::Ask, "echo").await?;
    let submitted = host.work("Echo hello.").await?;
    let card = host.next_card().await?;
    let scope = w::approval::Scope::RunId(submitted.run);
    assert_eq!(
        card.scope,
        Some(scope),
        "the call is the run's that made it"
    );
    host.answer(&card, Choice::Allow).await?;
    let watched = host.watch().await?;
    assert_eq!(watched.kept(), ["It works."]);
    let read = models.last(Role::Work)?;
    assert!(read.input().contains(ECHOED), "{}", read.body);
    let told = models.last(Role::Dialogue)?;
    assert!(told.input().contains("The server echoed."), "{}", told.body);
    Ok(())
}

/// A turn signs its call with the key as it is, not as it was when the host
/// started.
#[tokio::test]
async fn a_rewritten_credential_authenticates_the_next_request() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [Reply::say("こんにちは。")]);
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    for key in ["first-key", "second-key"] {
        let connection = host.call(async |actor| actor.connection("fixture").await);
        let change = w::ConnectionChange {
            connection: connection.await?.into(),
            secret: Some(key.into()),
            ..Default::default()
        };
        crate::connection::save(host.host.clone(), change).await?;
        host.say("Hello").await?;
        host.watch().await?;
        assert_eq!(models.last(Role::Dialogue)?.auth, format!("Bearer {key}"));
    }
    Ok(())
}
