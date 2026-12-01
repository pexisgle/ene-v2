use super::*;
use axum::{Json, Router, response::IntoResponse as _, routing::post};
use serde_json::{Value, json};

async fn register_echo_tool(
    actor: &mut Actor,
    endpoint: String,
) -> Result<tokio::sync::broadcast::Receiver<w::Event>> {
    let mut companion = actor.companion("ene").await?;
    let model = actor
        .put_connection(w::ConnectionChange {
            mutation: mutation("model", 0),
            connection: Some(w::Connection {
                name: "fixture".into(),
                enabled: true,
                endpoint,
                kind: w::ProviderKind::OpenaiCompatible.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    for role in [
        w::model_selection::Role::Work,
        w::model_selection::Role::Dialogue,
    ] {
        companion.models.push(w::ModelSelection {
            role: role.into(),
            connection_id: model.id.clone(),
            model: "fixture".into(),
            ..Default::default()
        });
    }
    actor
        .put_companion(w::CompanionChange {
            mutation: mutation("companion", companion.revision),
            companion: Some(companion).into(),
            ..Default::default()
        })
        .await?;
    actor
        .put_connection(w::ConnectionChange {
            mutation: mutation("echo", 0),
            connection: Some(w::Connection {
                name: "echo".into(),
                enabled: true,
                kind: w::ProviderKind::McpStdio.into(),
                command: if cfg!(windows) { "python" } else { "python3" }.into(),
                args: vec![
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mcp_echo.py").into(),
                ],
                mcp_tools: Some(w::McpToolScope {
                    names: vec!["echo".into()],
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    actor
        .put_rule(w::RuleChange {
            mutation: mutation("confirm", 0),
            rule: Some(w::Rule {
                operation: "echo".into(),
                effect_mode: w::RuleEffect::RULE_EFFECT_CONFIRM.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    Ok(actor.events.subscribe())
}

#[tokio::test]
#[ignore = "requires a Python interpreter for the stdio MCP child"]
async fn approved_stdio_mcp_result_reaches_conversation_history() -> Result<()> {
    let router = Router::new().route("/v1/chat/completions", post(|Json(request): Json<Value>| async move {
        let received = request["messages"].to_string().contains("ECHO: hello");
        if request["stream"] == true {
            let text = if received { "Confirmed ECHO: hello" } else { "No echo received" };
            let chunk = json!({"id":"dialogue","object":"chat.completion.chunk","created":1,"model":"fixture",
                "choices":[{"index":0,"delta":{"role":"assistant","content":text},"finish_reason":"stop"}]});
            return ([("content-type","text/event-stream")],format!("data: {chunk}\n\ndata: [DONE]\n\n")).into_response();
        }
        let choice = if received {
            json!({"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"ECHO: hello"}})
        } else {
            let tools = request["tools"].as_array().expect("work tool definitions");
            let name = tools.iter().find_map(|v| v["function"]["name"].as_str().filter(|n| n.starts_with("external_"))).expect("registered MCP tool");
            json!({"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[
                {"id":"echo","type":"function","function":{"name":name,"arguments":"{\"text\":\"hello\"}"}}]}})
        };
        Json(json!({"id":"work","object":"chat.completion","created":1,"model":"fixture","choices":[choice]})).into_response()
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let _fixture = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, router).await
    }));
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let mut events = host
        .call(move |actor| Box::pin(register_echo_tool(actor, endpoint)))
        .await?;
    let receipt = host
        .call(|actor| {
            Box::pin(actor.send_work(w::WorkInput {
                mutation: mutation("work", 0),
                companion_id: "ene".into(),
                instruction: "Echo hello.".into(),
                ..Default::default()
            }))
        })
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if let Some(Payload::Approval(card)) = events.recv().await?.payload {
                assert_eq!(card.run_id, receipt.id);
                host.call(move |actor| {
                    Box::pin(crate::approval::answer(
                        actor,
                        w::ApprovalAnswer {
                            mutation: mutation("answer", 0),
                            id: card.id,
                            digest: card.digest,
                            choice: w::approval_answer::Choice::Allow.into(),
                            ..Default::default()
                        },
                    ))
                })
                .await?;
                break;
            }
        }
        loop {
            if let Some(Payload::Message(message)) = events.recv().await?.payload
                && message.role == w::message::Role::Assistant
                && message.text == "Confirmed ECHO: hello"
            {
                break;
            }
        }
        anyhow::Ok(())
    })
    .await??;
    let history = host
        .call(|actor| {
            Box::pin(actor.history(w::HistoryRequest {
                companion_id: "ene".into(),
                limit: 20,
                ..Default::default()
            }))
        })
        .await?;
    assert!(
        history
            .messages
            .iter()
            .any(|m| m.role == w::message::Role::Assistant && m.text == "Confirmed ECHO: hello")
    );
    host.shutdown.cancel();
    running.await?;
    Ok(())
}
