use super::*;
use axum::{extract::State, http::HeaderMap};
use rig_core::message::ToolName;

async fn messages(
    State(requests): State<Arc<parking_lot::Mutex<Vec<Value>>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ([(String, String); 1], String) {
    assert!(headers.contains_key("anthropic-version"));
    assert!(!headers.contains_key("x-api-key"));
    assert_eq!(body["stream"], true);
    let mut requests = requests.lock();
    let (block, deltas, stop) = if requests.is_empty() {
        (
            json!({"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}),
            vec![
                json!({"type":"input_json_delta","partial_json":"{\"n\":"}),
                json!({"type":"input_json_delta","partial_json":"5}"}),
            ],
            "tool_use",
        )
    } else {
        (
            json!({"type":"text","text":""}),
            vec![json!({"type":"text_delta","text":"native answer"})],
            "end_turn",
        )
    };
    requests.push(body);
    let frames = [
        json!({"type":"message_start","message":{
            "id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-6",
            "content":[], "stop_reason":null, "stop_sequence":null,
            "usage":{"input_tokens":17,"output_tokens":1}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
    ]
    .into_iter()
    .chain(deltas.into_iter().map(|delta| json!({"type":"content_block_delta","index":0,"delta":delta})))
    .chain([
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ])
    .map(|frame| format!("event: {}\ndata: {frame}\n\n", frame["type"].as_str().unwrap()))
    .collect();
    (
        [(
            String::from("content-type"),
            String::from("text/event-stream"),
        )],
        frames,
    )
}

#[tokio::test]
async fn declared_anthropic_uses_native_messages_stream_and_replays_tool_results() -> Result<()> {
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let router = Router::new()
        .route("/v1/messages", post(messages))
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, router).await
    }));

    let root = tempfile::tempdir()?;
    let path = root.path().join("plugin");
    fs::create_dir(&path)?;
    let mut manifest: Value = serde_json::from_str(include_str!(
        "../../../../../plugins/bundled/anthropic/manifest.json"
    ))?;
    let provider = &mut manifest["entrypoints"][0]["provider"];
    provider["destinations"] = json!([endpoint]);
    provider["operations"]["llm"]["preset"]["endpoint"] = json!(endpoint);
    fs::write(path.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    let (models, connection) = fixture_models(root.path(), &path, "models", endpoint).await?;
    let model = models
        .model(
            ModelSelection {
                model: "claude-sonnet-4-6".into(),
                ..Default::default()
            },
            connection,
        )
        .await?;
    let prompt = Prompt {
        system: "Use the tool",
        summary: "",
        history: &[],
        dynamic: "",
        input: "lookup",
    };
    let tool = ToolDefinition::new(
        ToolName::new("lookup")?,
        "Look up a number",
        json!({"type":"object","properties":{"n":{"type":"integer"}}}),
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let reply = model
        .respond(
            prompt,
            vec![tool],
            &CancellationToken::new(),
            Some(tx),
            |call| async move {
                assert_eq!(call.function.name, "lookup");
                assert_eq!(call.function.arguments["n"], 5);
                Ok(String::from("five"))
            },
        )
        .await?;
    assert_eq!(reply.text, "native answer");
    assert_eq!(rx.recv().await, Some(None));
    assert_eq!(rx.recv().await, Some(Some("native answer".into())));
    let requests = requests.lock();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["tools"][0]["input_schema"]["properties"]["n"]["type"],
        "integer"
    );
    let history = requests[1]["messages"].as_array().unwrap();
    let parts: Vec<_> = history
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .collect();
    assert!(
        parts
            .iter()
            .any(|p| p["type"] == "tool_use" && p["id"] == "toolu_1" && p["input"]["n"] == 5)
    );
    let result = parts
        .iter()
        .find(|p| p["type"] == "tool_result" && p["tool_use_id"] == "toolu_1")
        .unwrap();
    let text = &result["content"];
    assert!(text == "five" || text[0]["text"] == "five");
    Ok(())
}
