//! MCP servers a desktop plugin starts. Each tool the plugin lists in
//! `plugin.json` becomes one of its capabilities; nothing else is offered.
//!
//! A server is one child process. When it exits unexpectedly, the call in
//! flight has an unknown result and is never retried; the next call starts it
//! again, waiting longer after each failure until the plugin gives up on it and
//! stops offering its tools.
use super::{
    Processes,
    download::{self, Installs},
    manifest::{self, Manifest, McpServer},
};
use anyhow::{Context as _, Result, bail, ensure};
use ene_rpc as w;
use rmcp::{
    RoleClient, ServiceExt as _,
    model::{CallToolRequestParams, ContentBlock},
    service::RunningService,
    transport::TokioChildProcess,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const START_TIMEOUT: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Text past this is cut, so the result fits what the host accepts.
const TEXT_LIMIT: usize = 60 * 1024;

/// How often a broken server is started again, and when the plugin gives up.
struct Retry {
    /// The wait before the second start; it doubles per failure.
    base: Duration,
    /// The longest wait between starts.
    max: Duration,
    /// Failures within `window` after which the plugin is unusable.
    limit: usize,
    window: Duration,
}

#[cfg(not(test))]
const RETRY: Retry = Retry {
    base: Duration::from_secs(1),
    max: Duration::from_secs(8),
    limit: 5,
    window: Duration::from_secs(300),
};
#[cfg(test)]
const RETRY: Retry = Retry {
    base: Duration::from_millis(20),
    max: Duration::from_millis(80),
    limit: 3,
    window: Duration::from_secs(60),
};

/// A tool a server offers.
pub(crate) struct Tool {
    server: Arc<Server>,
    name: String,
}

impl Tool {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The MCP server this tool belongs to, as `plugin.json` names it.
    pub(crate) fn server(&self) -> &str {
        &self.server.name
    }

    /// What the server declares now; a tool that vanished after a restart is
    /// no longer offered.
    pub(crate) fn spec(&self) -> Option<rmcp::model::Tool> {
        self.server.spec(&self.name)
    }

    /// Whether the server says the tool changes nothing.
    pub(crate) fn read_only(&self) -> bool {
        self.spec()
            .as_ref()
            .and_then(|spec| {
                spec.annotations
                    .as_ref()
                    .and_then(|annotations| annotations.read_only_hint)
            })
            .unwrap_or(false)
    }

    /// Calls the tool. Its text comes back as `{"text": …}`, with the first
    /// picture as a frame when it fits what the host accepts.
    pub(crate) async fn call(
        &self,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<(Value, Option<w::ScreenFrame>)> {
        self.server.call(&self.name, arguments, cancel).await
    }
}

/// One server's process, its tool listing and how often it broke.
struct Server {
    /// The name `plugin.json` gives it.
    name: String,
    dir: PathBuf,
    command: Vec<String>,
    env: BTreeMap<String, String>,
    /// Runs its calls one at a time, in the order they arrive.
    exclusive: bool,
    /// The tools the plugin offers; anything else the server lists is ignored.
    offered: Vec<String>,
    processes: Processes,
    /// Read without holding anything across an await.
    live: Mutex<Live>,
    /// Held while a call runs on an exclusive server, and in order.
    gate: tokio::sync::Mutex<()>,
    /// Held while the process is looked at or started.
    state: tokio::sync::Mutex<Running>,
}

#[derive(Default)]
struct Live {
    /// What the running process declares, limited to `offered`.
    specs: BTreeMap<String, rmcp::model::Tool>,
    /// Why this plugin can no longer be used.
    failure: Option<String>,
}

#[derive(Default)]
struct Running {
    service: Option<Arc<RunningService<RoleClient, ()>>>,
    /// When the next start may happen, after a failure.
    retry_at: Option<Instant>,
    /// Failures inside the window, oldest first.
    strikes: Vec<Instant>,
}

/// The MCP servers a plugin started, and the tools they offer.
///
/// A server's process lives as long as this does, even one that offers none of
/// the tools the plugin lists: it is then the only thing that can still say
/// why, and killing it silently is how a plugin ends up declaring nothing.
pub(super) struct Mcp {
    tools: Vec<Tool>,
    servers: Vec<Arc<Server>>,
}

impl std::ops::Deref for Mcp {
    type Target = [Tool];

    fn deref(&self) -> &[Tool] {
        &self.tools
    }
}

impl Mcp {
    /// Why this plugin cannot be used, when one of its servers gave up or lists
    /// nothing it offers.
    pub(super) fn failure(&self) -> Option<String> {
        self.servers.iter().find_map(|server| server.failure())
    }
}

/// Starts the servers meant for this desktop and returns their listed tools.
pub(super) async fn start(
    dir: &Path,
    data: &Path,
    manifest: &Manifest,
    installs: &Installs,
    processes: &Processes,
) -> Result<Mcp> {
    let mut started = Mcp {
        tools: Vec::new(),
        servers: Vec::new(),
    };
    for (name, config) in manifest.servers() {
        let server = Arc::new(Server::new(dir, data, name, config, installs, processes)?);
        server
            .begin()
            .await
            .with_context(|| format!("MCP server {name}"))?;
        let tools = server.offered();
        if tools.is_empty() {
            server.disown(format!(
                "MCP server {name} offers none of the tools plugin.json lists ({})",
                config.tools.join(", ")
            ));
        }
        for tool in tools {
            ensure!(
                started.tools.iter().all(|known: &Tool| known.name != tool),
                "two MCP servers offer the tool {tool}"
            );
            started.tools.push(Tool {
                server: server.clone(),
                name: tool,
            });
        }
        started.servers.push(server);
    }
    Ok(started)
}

impl Server {
    fn new(
        dir: &Path,
        data: &Path,
        name: &str,
        config: &McpServer,
        installs: &Installs,
        processes: &Processes,
    ) -> Result<Self> {
        let command = config
            .command
            .iter()
            .map(|part| download::expand(part, installs, data))
            .collect::<Result<Vec<_>>>()?;
        let env = config
            .env
            .iter()
            .map(|(key, value)| Ok((key.clone(), download::expand(value, installs, data)?)))
            .collect::<Result<_>>()?;
        Ok(Self {
            name: name.to_owned(),
            dir: dir.to_owned(),
            command,
            env,
            exclusive: config.exclusive,
            offered: config.tools.clone(),
            processes: processes.clone(),
            live: Mutex::default(),
            gate: tokio::sync::Mutex::new(()),
            state: tokio::sync::Mutex::default(),
        })
    }

    /// The tools the running process declares, as the plugin offers them.
    fn offered(&self) -> Vec<String> {
        self.live
            .lock()
            .map_or_else(|_| Vec::new(), |live| live.specs.keys().cloned().collect())
    }

    fn spec(&self, tool: &str) -> Option<rmcp::model::Tool> {
        self.live.lock().ok()?.specs.get(tool).cloned()
    }

    /// Why this plugin can no longer be used, if it cannot.
    pub(super) fn failure(&self) -> Option<String> {
        self.live.lock().ok().and_then(|live| live.failure.clone())
    }

    /// Records that this server cannot serve the plugin at all, so the plugin
    /// says why it does nothing instead of declaring nothing in silence.
    fn disown(&self, reason: String) {
        if let Ok(mut live) = self.live.lock() {
            live.failure = Some(reason);
        }
    }

    /// Starts the process once, so a plugin that cannot run is known at start.
    async fn begin(&self) -> Result<()> {
        self.process().await.map(|_| ())
    }

    /// The running process, starting it when it is not running.
    async fn process(&self) -> Result<Arc<RunningService<RoleClient, ()>>> {
        let mut state = self.state.lock().await;
        if let Some(failure) = self.failure() {
            bail!("{failure}");
        }
        if let Some(service) = state.service.clone() {
            if !service.is_transport_closed() {
                return Ok(service);
            }
            // It exited on its own: only the next call starts it again.
            state.service = None;
            self.forget();
            self.strike(&mut state);
            if let Some(failure) = self.failure() {
                bail!("{failure}");
            }
        }
        if let Some(at) = state.retry_at
            && at > Instant::now()
        {
            tokio::time::sleep_until(at.into()).await;
        }
        match self.open().await {
            Ok(service) => {
                state.retry_at = None;
                // It runs again, so earlier failures no longer count.
                state.strikes.clear();
                state.service = Some(service.clone());
                Ok(service)
            }
            Err(error) => {
                self.strike(&mut state);
                Err(error)
            }
        }
    }

    /// Records a failure and, once there were too many too close together,
    /// stops offering this plugin.
    fn strike(&self, state: &mut Running) {
        let now = Instant::now();
        state.strikes.push(now);
        state
            .strikes
            .retain(|at| now.duration_since(*at) <= RETRY.window);
        let count = state.strikes.len();
        let wait = RETRY
            .base
            .saturating_mul(1 << count.saturating_sub(1).min(16) as u32)
            .min(RETRY.max);
        state.retry_at = Some(now + wait);
        if count >= RETRY.limit
            && let Ok(mut live) = self.live.lock()
        {
            live.failure = Some(format!(
                "MCP server {} stopped {} times, so this plugin is no longer used",
                self.name, count
            ));
        }
    }

    /// Forgets the tool listing of a process that is gone.
    fn forget(&self) {
        if let Ok(mut live) = self.live.lock() {
            live.specs.clear();
        }
    }

    /// Marks `dead` as gone, unless another process replaced it already, and
    /// waits longer before the next call starts it again.
    async fn died(&self, dead: &Arc<RunningService<RoleClient, ()>>) {
        let mut state = self.state.lock().await;
        if state
            .service
            .as_ref()
            .is_some_and(|service| Arc::ptr_eq(service, dead))
        {
            state.service = None;
            self.forget();
            self.strike(&mut state);
        }
    }

    /// Starts the process and lists its tools.
    async fn open(&self) -> Result<Arc<RunningService<RoleClient, ()>>> {
        let service = tokio::time::timeout(START_TIMEOUT, self.spawn())
            .await
            .context("the server did not start in time")??;
        let service = Arc::new(service);
        let listed = tokio::time::timeout(START_TIMEOUT, service.list_all_tools())
            .await
            .context("the server did not list its tools")??;
        let specs = listed
            .into_iter()
            .filter(|spec| self.offered.contains(&spec.name.to_string()))
            .map(|spec| (spec.name.to_string(), spec))
            .collect();
        if let Ok(mut live) = self.live.lock() {
            live.specs = specs;
        }
        Ok(service)
    }

    async fn spawn(&self) -> Result<RunningService<RoleClient, ()>> {
        let program = self
            .command
            .first()
            .context("an MCP server needs a command")?;
        let mut command = if program.starts_with("./") {
            tokio::process::Command::new(manifest::inside(&self.dir, program)?)
        } else if Path::new(program).is_absolute() {
            tokio::process::Command::new(program)
        } else {
            rmcp::transport::which_command(program)?
        };
        command
            .args(&self.command[1..])
            .envs(&self.env)
            .current_dir(&self.dir)
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let (transport, _) = TokioChildProcess::builder(command)
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(pid) = transport.id() {
            self.processes.add(pid);
        }
        Ok(().serve(transport).await?)
    }

    /// Calls one of the server's tools.
    async fn call(
        &self,
        tool: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<(Value, Option<w::ScreenFrame>)> {
        let arguments = match arguments {
            Value::Object(arguments) => arguments,
            Value::Null => serde_json::Map::new(),
            _ => bail!("tool arguments must be an object"),
        };
        // An exclusive server runs its calls one at a time, in order.
        let _gate = if self.exclusive {
            Some(self.gate.lock().await)
        } else {
            None
        };
        let service = self.process().await?;
        // A tool that vanished in a restart is not offered any more.
        ensure!(
            self.spec(tool).is_some(),
            "the server no longer offers {tool}"
        );
        let params = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
        let result = tokio::select! {
            () = cancel.cancelled() => None,
            result = tokio::time::timeout(CALL_TIMEOUT, service.call_tool(params)) => {
                result.ok().and_then(Result::ok)
            }
        };
        if service.is_transport_closed() {
            self.died(&service).await;
        }
        // A call that went out but never answered may still have acted.
        let result = result
            .ok_or(crate::computer::UncertainInput)
            .context("the tool did not finish")?;
        reply(result)
    }
}

/// Turns a tool result into the text and picture a companion gets.
fn reply(result: rmcp::model::CallToolResult) -> Result<(Value, Option<w::ScreenFrame>)> {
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
