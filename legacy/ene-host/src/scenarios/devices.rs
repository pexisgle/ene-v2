//! What the host asks a device for, and what it makes of the answer.
//!
//! A device declares what it can do, the host offers those to the turn that may
//! use them, and what comes back travels into the next request. These tests read
//! the device's side of that: what it was offered, what it answered, and what the
//! model then read.

use crate::testing::{Reply, Scripted, TestHost, choose};
use anyhow::{Context as _, Result};
use ene_rpc::{self as w, model_selection::Role};
use image::{ExtendedColorType, Rgb, RgbImage, codecs::jpeg::JpegEncoder};
use rig_core::{
    catalog::{Catalog, ModelSpec},
    providers::registry::ProviderId,
};
use serde_json::json;

/// The model the gateway serves, which the catalog files under other vendors.
const MODEL: &str = "acme/gateway-vision-1017";

/// The built-in catalog with [`MODEL`] under each vendor, and whether it reads
/// pictures there.
fn catalog(vendors: &[(&str, bool)]) -> Result<Catalog> {
    let mut catalog = Catalog::builtin().clone();
    for &(vendor, pictures) in vendors {
        let provider = ProviderId::catalog(vendor).context("an unknown vendor")?;
        let mut spec = ModelSpec::new(provider, MODEL).with_context_window(200_000);
        spec.input.image = pictures;
        catalog.insert(spec);
    }
    Ok(catalog)
}

/// A four-pixel screen the host accepts as a device picture.
fn screen() -> Result<w::ScreenFrame> {
    let pixels = RgbImage::from_pixel(4, 4, Rgb([32, 64, 96]));
    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, 80);
    encoder.encode(pixels.as_raw(), 4, 4, ExtendedColorType::Rgb8)?;
    Ok(w::ScreenFrame::new(jpeg))
}

/// A work model on a gateway that the catalog knows reads pictures, by its id
/// alone, is sent the screen the device returned with the tool message.
#[tokio::test]
async fn a_gateway_model_known_to_read_pictures_is_sent_the_screens_picture() -> Result<()> {
    let models = Scripted::start().await?;
    let look = Reply::call_offered("device_", json!({}));
    models.answer(Role::Work, [look, Reply::say("The screen is a fixture.")]);
    let host = TestHost::with(&models, &[Role::Work]).await?;
    // Reading the screen changes nothing, so it needs no approval.
    let capability = w::Capability {
        name: "eye.screen".into(),
        schema_json: r#"{"type":"object"}"#.into(),
        read_only: true,
        ..Default::default()
    };
    let mut device = host.device(vec![capability]).await?;
    // Two vendors say that it reads pictures; the third is a reseller that strips
    // them, which must not decide for the model.
    let known = catalog(&[("openrouter", true), ("together", true), ("groq", false)])?;
    host.call(async |actor| {
        choose(actor, Role::Work, |work| work.model = MODEL.into()).await?;
        actor.host.models.hold(known);
        Ok(())
    })
    .await?;
    host.work("Read the screen and say what it shows.").await?;
    let operation = device.offered().await?;
    device
        .answer(w::OperationResult {
            id: operation.id,
            outcome: w::Outcome::Completed.into(),
            result_json: r#"{"text":"a 4 by 4 fixture screen"}"#.into(),
            frame: screen()?.into(),
            ..Default::default()
        })
        .await?;

    let asked = models.until_asked(Role::Work, 2).await?;
    // A Chat Completions provider carries no picture inside a tool result, so the
    // result names the one attached and the picture follows it.
    let messages = asked[1].messages();
    let answer = messages
        .iter()
        .position(|message| message["role"] == "tool");
    let (answer, after) = messages[answer.context("no tool result")?..]
        .split_first()
        .context("no tool result")?;
    assert!(
        answer.to_string().contains("see attached image"),
        "{answer}"
    );
    let attached = json!(after).to_string();
    assert!(attached.contains("image_url"), "{attached}");
    assert!(attached.contains("data:image/jpeg;base64,"), "{attached}");
    Ok(())
}
