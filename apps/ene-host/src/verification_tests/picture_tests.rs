//! What a work model that reads pictures is sent of a device's screen.
//!
//! The catalog files a model under a vendor, and a gateway serves ids under
//! none, so a model reached on one is known by its id alone. A screen the work
//! model can read must reach it whether or not any vendor maps the connection,
//! and the tool message is where it travels.

use super::*;

use axum::{Json, Router, response::IntoResponse as _, routing::post};
use rig_core::{
    catalog::{Catalog, ModelSpec},
    providers::registry::ProviderId,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc::UnboundedReceiver;

/// The model the gateway serves, which the catalog files under other vendors.
const MODEL: &str = "acme/gateway-vision-1017";

/// The device that offers the screen, and the capability it is asked through.
const DEVICE: &str = "fixture-desktop";
const CAPABILITY: &str = "eye.screen";

/// A catalog whose rows are the given `(vendor, id, pictures)` triples, each
/// sized with a window a prompt may fill.
fn catalog(rows: &[(&str, &str, bool)]) -> Catalog {
    let mut catalog = Catalog::builtin().clone();
    for (vendor, id, pictures) in rows {
        let provider = ProviderId::catalog(vendor).expect("a known vendor");
        let mut spec = ModelSpec::new(provider, *id).with_context_window(200_000);
        spec.input.image = *pictures;
        catalog.insert(spec);
    }
    catalog
}

/// A four-pixel screen the host accepts as a device picture.
fn screen() -> Result<w::ScreenFrame> {
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
    let pixels = image::RgbImage::from_pixel(4, 4, image::Rgb([32, 64, 96]));
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 80).encode(
        pixels.as_raw(),
        4,
        4,
        ExtendedColorType::Rgb8,
    )?;
    Ok(w::ScreenFrame {
        id: crate::actor::id(),
        width: 4,
        height: 4,
        jpeg,
        ..Default::default()
    })
}

/// The capability the device offers: reading the screen changes nothing, so it
/// needs no approval.
fn capability() -> w::Capability {
    w::Capability {
        name: CAPABILITY.into(),
        schema_json: r#"{"type":"object"}"#.into(),
        read_only: true,
        ..Default::default()
    }
}

/// Answers the work run's tool call with the device's screen, and the dialogue
/// turn that reports the work with words, recording every request it reads.
fn router(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<Value>| {
            let requests = requests.clone();
            async move {
                if request["stream"] == true {
                    let chunk = json!({"id":"dialogue","object":"chat.completion.chunk","created":1,
                        "model":"fixture","choices":[{"index":0,"delta":{"role":"assistant","content":"The screen is a fixture."},"finish_reason":"stop"}]});
                    return (
                        [("content-type", "text/event-stream")],
                        format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                    )
                        .into_response();
                }
                let round = {
                    let mut requests = requests.lock().expect("recorded model requests");
                    requests.push(request.clone());
                    requests.len()
                };
                let message = if round == 1 {
                    let tools = request["tools"].as_array().expect("work tool definitions");
                    let name = tools
                        .iter()
                        .find_map(|tool| {
                            tool["function"]["name"]
                                .as_str()
                                .filter(|name| name.starts_with("device_"))
                        })
                        .expect("the device capability is offered as a work tool");
                    json!({"role":"assistant","content":null,"tool_calls":[
                        {"id":"screen","type":"function","function":{"name":name,"arguments":"{}"}}]})
                } else {
                    json!({"role":"assistant","content":"The screen is a fixture."})
                };
                Json(json!({"id":"work","object":"chat.completion","created":1,"model":"fixture",
                    "choices":[{"index":0,"finish_reason":"stop","message":message}]}))
                    .into_response()
            }
        }),
    )
}

/// The gateway connection a person configures for the model, which maps no
/// vendor at all.
fn gateway(base: &str) -> w::Connection {
    w::Connection {
        name: "harbor".into(),
        endpoint: format!("{base}/v1"),
        enabled: true,
        kind: w::ProviderKind::Model.into(),
        adapter: "openai-compatible".into(),
        ..Default::default()
    }
}

/// Points the companion's work and dialogue models at `connection`, holds the
/// catalog rows given, and connects a device that offers a screen.
async fn seed(
    actor: &mut Actor,
    connection: w::Connection,
    rows: &[(&str, &str, bool)],
) -> Result<UnboundedReceiver<w::HostMessage>> {
    let connection = actor.put_connection(connection).await?;
    let mut companion = actor.companion("ene").await?;
    companion
        .models
        .retain(|selection| selection.role != Role::Work && selection.role != Role::Dialogue);
    companion
        .models
        .extend([Role::Work, Role::Dialogue].map(|role| w::ModelSelection {
            role: role.into(),
            connection_id: connection.id.clone(),
            model: MODEL.into(),
            ..Default::default()
        }));
    actor.put_companion(companion).await?;
    actor.models.catalog.hold(catalog(rows));
    let (_, inbox) = crate::device::connect(actor, DEVICE, vec![capability()]).await?;
    crate::device::activate(
        actor,
        w::ActivationRequest {
            companion_id: "ene".into(),
            device_id: DEVICE.into(),
            ..Default::default()
        },
    )
    .await?;
    Ok(inbox)
}

/// Plays the device: answers the capability the work model calls with a screen,
/// and stops once the work model has its answer.
async fn play(host: &Host, inbox: &mut UnboundedReceiver<w::HostMessage>) -> Result<()> {
    while let Some(message) = inbox.recv().await {
        let Some(w::host_message::Payload::Operation(operation)) = message.payload else {
            continue;
        };
        let result = w::OperationResult {
            id: operation.id,
            outcome: w::Outcome::Completed.into(),
            result_json: r#"{"text":"a 4 by 4 fixture screen"}"#.into(),
            frame: Some(screen()?).into(),
            ..Default::default()
        };
        let id = result.id.clone();
        return host
            .call(move |actor| {
                Box::pin(async move {
                    crate::device::claim(actor, DEVICE, &id)?;
                    crate::device::result(actor, DEVICE, result)
                })
            })
            .await;
    }
    anyhow::bail!("the device was never asked for its screen")
}

/// A work model on a gateway that the catalog knows reads pictures, by its id
/// alone, is sent the screen the device returned inside the tool message.
#[tokio::test]
async fn a_gateway_model_known_to_read_pictures_is_sent_the_screens_picture() -> Result<()> {
    let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (fixture, base) = serve(router(requests.clone())).await?;
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let (mut events, mut inbox) = host
        .call(move |actor| {
            Box::pin(async move {
                let events = actor.events.subscribe();
                // Two of the three rows read pictures; the third is a reseller
                // that strips them, which must not decide for the model.
                let inbox = seed(
                    actor,
                    gateway(&base),
                    &[
                        ("openrouter", MODEL, true),
                        ("together", MODEL, true),
                        ("groq", MODEL, false),
                    ],
                )
                .await?;
                Ok((events, inbox))
            })
        })
        .await?;
    // The device plays the capability the work model calls.
    host.call(|actor| {
        Box::pin(actor.submit_work(
            w::WorkInput {
                companion_id: "ene".into(),
                instruction: "Read the screen and say what it shows.".into(),
                ..Default::default()
            },
            None,
        ))
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(30), play(&host, &mut inbox)).await??;
    // The turn that reports the work still answers, so the run ends as it does
    // with any other model.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(Payload::Message(message)) = events.recv().await?.payload
                && message.role == w::message::Role::Assistant
            {
                break anyhow::Ok(());
            }
        }
    })
    .await??;
    let recorded = requests.lock().expect("recorded model requests").clone();
    assert!(
        recorded.len() >= 2,
        "the work model was never given the tool result"
    );
    let messages = recorded[1]["messages"]
        .as_array()
        .expect("the tool result reaches the model");
    let answer = messages
        .iter()
        .position(|message| message["role"] == "tool")
        .expect("a tool result in the second request");
    // A Chat Completions provider carries no picture inside a tool result, so
    // the result names the one attached and the picture follows it; the model
    // reads both, which is what a model that reads pictures is given.
    let sent = messages[answer].to_string();
    assert!(sent.contains("see attached image"), "{sent}");
    let attached = messages[answer + 1..]
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        attached.contains("image_url") && attached.contains("data:image/jpeg;base64,"),
        "the picture was not sent with the text: {attached}"
    );
    stop(&host, running).await?;
    fixture.abort();
    Ok(())
}
