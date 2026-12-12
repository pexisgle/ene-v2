//! MCP servers a desktop plugin starts. Each tool the plugin lists in
//! `plugin.json` becomes one of its capabilities; nothing else is offered.
use super::manifest::{self, McpServer};
use anyhow::{Context as _, Result, ensure};
use ene_rpc as w;
use rmcp::{
    RoleClient, ServiceExt as _,
    model::{CallToolRequestParams, ContentBlock},
    service::RunningService,
    transport::TokioChildProcess,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

const START_TIMEOUT: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Text past this is cut, so the result fits what the host accepts.
const TEXT_LIMIT: usize = 60 * 1024;

/// A tool a running server offers.
pub(crate) struct Tool {
    pub spec: rmcp::model::Tool,
    server: Arc<RunningService<RoleClient, ()>>,
}

/// The names this desktop matches in `when`: the OS, and on Linux the
/// display server.
fn environment() -> Vec<&'static str> {
    let mut names = vec![std::env::consts::OS];
    if cfg!(target_os = "linux") {
        names.push(if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            "linux-wayland"
        } else {
            "linux-x11"
        });
    }
    names
}

/// Starts the servers meant for this desktop and returns their listed tools.
pub(super) async fn start(dir: &Path, servers: &BTreeMap<String, McpServer>) -> Result<Vec<Tool>> {
    let here = environment();
    let mut tools = Vec::new();
    for (name, server) in servers {
        if !server.when.is_empty() && !server.when.iter().any(|when| here.contains(&&**when)) {
            continue;
        }
        let service = tokio::time::timeout(START_TIMEOUT, open(dir, server))
            .await
            .context("the server did not start in time")
            .and_then(|service| service)
            .with_context(|| format!("MCP server {name}"))?;
        let service = Arc::new(service);
        let listed = tokio::time::timeout(START_TIMEOUT, service.list_all_tools())
            .await
            .with_context(|| format!("MCP server {name} did not list its tools"))??;
        for spec in listed {
            ensure!(
                tools.iter().all(|tool: &Tool| tool.spec.name != spec.name),
                "two MCP servers offer the tool {}",
                spec.name
            );
            if server.tools.contains(&spec.name.to_string()) {
                tools.push(Tool {
                    spec,
                    server: service.clone(),
                });
            }
        }
    }
    Ok(tools)
}

async fn open(dir: &Path, server: &McpServer) -> Result<RunningService<RoleClient, ()>> {
    let program = &server.command[0];
    let mut command = if program.starts_with("./") {
        tokio::process::Command::new(manifest::inside(dir, program)?)
    } else {
        rmcp::transport::which_command(program)?
    };
    command
        .args(&server.command[1..])
        .envs(&server.env)
        .current_dir(dir)
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let (transport, _) = TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .spawn()?;
    Ok(().serve(transport).await?)
}

impl Tool {
    /// Whether the server says the tool changes nothing.
    pub(crate) fn read_only(&self) -> bool {
        self.spec
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.read_only_hint)
            .unwrap_or(false)
    }

    pub(crate) fn schema(&self) -> Value {
        Value::Object((*self.spec.input_schema).clone())
    }

    /// Calls the tool. Its text comes back as `{"text": …}`, with the first
    /// picture as a frame when it fits what the host accepts.
    pub(crate) async fn call(
        &self,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<(Value, Option<w::ScreenFrame>)> {
        let arguments = match arguments {
            Value::Object(arguments) => arguments,
            Value::Null => serde_json::Map::new(),
            _ => anyhow::bail!("tool arguments must be an object"),
        };
        let params = CallToolRequestParams::new(self.spec.name.clone()).with_arguments(arguments);
        let result = tokio::select! {
            () = cancel.cancelled() => None,
            result = tokio::time::timeout(CALL_TIMEOUT, self.server.call_tool(params)) => {
                result.ok().and_then(Result::ok)
            }
        };
        // A call that went out but never answered may still have acted.
        let result = result
            .ok_or(crate::computer::UncertainInput)
            .context("the tool did not finish")?;
        let mut text = Vec::new();
        let mut frame = None;
        for content in result.content {
            match content {
                ContentBlock::Text(part) => text.push(part.text),
                ContentBlock::Image(image) if frame.is_none() => match picture(&image.data) {
                    Ok(picture) => frame = Some(picture),
                    Err(error) => text.push(format!("(picture left out: {error})")),
                },
                _ => {}
            }
        }
        let mut text = text.join("\n");
        if text.len() > TEXT_LIMIT {
            text.truncate(text.floor_char_boundary(TEXT_LIMIT));
            text.push_str("\n(the rest was left out)");
        }
        ensure!(result.is_error != Some(true), "the tool failed: {text}");
        Ok((json!({ "text": text }), frame))
    }
}

/// A server's picture as the JPEG frame the host takes, kept at its own size
/// so positions read from it stay right.
fn picture(data: &str) -> Result<w::ScreenFrame> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
    let pixels = image::load_from_memory(&bytes)?.to_rgb8();
    let (width, height) = pixels.dimensions();
    ensure!(
        width.max(height) <= FRAME_EDGE,
        "it is larger than {FRAME_EDGE} pixels"
    );
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode(
        pixels.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgb8,
    )?;
    ensure!(jpeg.len() <= FRAME_BYTES, "it is too large to send");
    Ok(w::ScreenFrame {
        id: crate::network::id(),
        width,
        height,
        jpeg,
        ..Default::default()
    })
}

/// What the host accepts for a picture.
const FRAME_EDGE: u32 = 1568;
const FRAME_BYTES: usize = 512 * 1024;

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    fn png(width: u32, height: u32) -> Result<String> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(width, height).write_to(&mut bytes, image::ImageFormat::Png)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes.into_inner()))
    }

    #[test]
    fn a_picture_keeps_its_size_or_is_left_out() -> Result<()> {
        let frame = picture(&png(1568, 900)?)?;
        assert_eq!((frame.width, frame.height), (1568, 900));
        assert!(frame.jpeg.starts_with(&[0xff, 0xd8]));
        assert!(picture(&png(1569, 10)?).is_err());
        assert!(picture("not a picture").is_err());
        Ok(())
    }
}
