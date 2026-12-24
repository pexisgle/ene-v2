//! The MCP servers a desktop plugin starts. Each tool the plugin lists in
//! `plugin.json` becomes one of its capabilities, with only the arguments the
//! plugin offers of it; the rest answer only to the plugin's own script.
//!
//! A server is one child process. When it exits unexpectedly, the call in
//! flight has an unknown result and is never retried; the next call starts it
//! again, waiting longer after each failure until the plugin gives up on it. What
//! it listed last stands meanwhile, so a call it could not take is still refused.

mod offer;
mod reply;

use super::{
    Context, Unfinished, js,
    manifest::{self, Manifest, McpServer, Offer},
};
use crate::network::Output;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use ene_sidecar::{mcp::Session, process, template};
use futures_util::future::join_all;
use parking_lot::Mutex;
use rmcp::{
    ClientHandler, RoleClient, ServiceError,
    model::{CallToolRequestParams, CustomNotification},
    service::NotificationContext,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, mpsc::Sender},
    time::{Duration, Instant},
};
use tokio::{
    process::Command,
    sync::{Notify, mpsc::UnboundedReceiver},
    task::JoinSet,
};

const START_TIMEOUT: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How often a broken server is started again, and when the plugin gives up.
#[derive(Clone, Copy)]
pub(crate) struct Retry {
    /// The wait before the second start; it doubles per failure.
    pub base: Duration,
    /// The longest wait between starts.
    pub max: Duration,
    /// Failures within `window` after which the plugin is unusable.
    pub limit: usize,
    pub window: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(1),
            max: Duration::from_secs(8),
            limit: 5,
            window: Duration::from_secs(300),
        }
    }
}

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

    /// What the server declared last; a tool that vanished after a restart is
    /// no longer offered.
    pub(crate) fn spec(&self) -> Option<rmcp::model::Tool> {
        self.server.specs.lock().get(&self.name).cloned()
    }

    /// Refuses a tool the server no longer lists and an argument this plugin does
    /// not offer: a model can still invent one, and sending it would run something
    /// other than what the user approved.
    pub(crate) fn check(&self, arguments: &Value) -> Result<()> {
        let spec = self.spec();
        let spec = spec.with_context(|| format!("the server no longer offers {}", self.name))?;
        offer::refuse_unoffered(&spec, arguments)
    }

    /// Whether the server says the tool changes nothing.
    pub(crate) fn read_only(&self) -> bool {
        let hint = || self.spec()?.annotations?.read_only_hint;
        hint().unwrap_or(false)
    }

    /// Calls the tool. Its text comes back as `{"text": …}`, with the first
    /// picture as a frame when it fits what the host accepts.
    pub(crate) async fn call(&self, arguments: Value) -> Result<Output> {
        let _turn = self.server.turn().await;
        let session = self.server.session().await?;
        // It may have started again just now, and listed something else.
        self.check(&arguments)?;
        let server = &self.server;
        server.call(&session, &self.name, arguments).await
    }
}

/// One server: its process, what that listed and how often it broke.
struct Server {
    /// The name `plugin.json` gives it.
    name: String,
    dir: PathBuf,
    command: Vec<String>,
    env: BTreeMap<String, String>,
    listener: Listener,
    /// Runs its calls one at a time, in the order they arrive.
    exclusive: bool,
    /// The most characters of one line of a result that reach the host, when
    /// the plugin declares a cap.
    max_line_chars: Option<usize>,
    /// The tools the plugin offers, and what of each one; anything else the
    /// server lists is ignored.
    offered: BTreeMap<String, Offer>,
    retry: Retry,
    /// What the process listed last, as this plugin offers it.
    specs: Mutex<BTreeMap<String, rmcp::model::Tool>>,
    /// Why nobody can use this server any more.
    failure: OnceLock<String>,
    /// Told when the plugin gives up on it.
    gave_up: Arc<Notify>,
    /// Held while a call runs on an exclusive server, and in order.
    gate: tokio::sync::Mutex<()>,
    /// Held while the process is looked at, started or stopped.
    state: tokio::sync::Mutex<Running>,
}

#[derive(Default)]
struct Running {
    session: Option<Arc<Session<Listener>>>,
    /// When the process was found dead or did not start, oldest first.
    strikes: Vec<Instant>,
}

/// Shows the plugin's script the notifications a server sends of its own kind.
#[derive(Clone)]
struct Listener {
    server: String,
    script: Sender<js::Message>,
}

impl ClientHandler for Listener {
    async fn on_custom_notification(
        &self,
        notification: CustomNotification,
        _context: NotificationContext<RoleClient>,
    ) {
        let _stopped = self.script.send(js::Message::Event {
            name: js::mcp_event(&self.server, &notification.method),
            args: notification.params.into_iter().collect(),
        });
    }
}

/// Where a plugin's servers run, and the script they belong to.
pub(super) struct Site<'a> {
    /// The plugin folder.
    pub dir: &'a Path,
    /// What `plugin.json` names as `${…}`.
    pub values: &'a BTreeMap<String, String>,
    pub script: &'a Sender<js::Message>,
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
        let mut servers = self.servers.iter();
        servers.find_map(|server| server.failure.get().cloned())
    }

    /// Ends every server for good, whoever still calls one, and waits until they
    /// are gone, and with them their hold on the plugin's folder.
    pub(super) async fn stop(&self) {
        join_all(self.servers.iter().map(|server| server.stop())).await;
    }

    /// Answers what the `script` asks of its own servers, until it stops.
    pub(super) fn answer(
        &self,
        mut calls: UnboundedReceiver<js::ServerCall>,
        script: Sender<js::Message>,
    ) {
        let servers = self.servers.clone();
        tokio::spawn(async move {
            let mut answering = JoinSet::new();
            loop {
                let call = tokio::select! {
                    Some(_) = answering.join_next() => continue,
                    call = calls.recv() => call,
                };
                let Some(call) = call else {
                    return;
                };
                let server = servers.iter().find(|server| server.name == call.server);
                let (server, script) = (server.cloned(), script.clone());
                answering.spawn(async move {
                    let result = match server {
                        Some(server) => server.ask(&call.tool, call.arguments).await,
                        None => Err(anyhow!("no MCP server {} runs here", call.server)),
                    };
                    let id = call.id;
                    let _stopped = script.send(js::Message::Settled { id, result });
                });
            }
        });
    }
}

/// Starts the servers meant for this desktop and returns their listed tools.
pub(super) async fn start(context: &Context, manifest: &Manifest, site: Site<'_>) -> Result<Mcp> {
    let mut started = Mcp {
        tools: Vec::new(),
        servers: Vec::new(),
    };
    for (name, config) in manifest.servers() {
        let server = Arc::new(Server::new(context, name, config, &site));
        // Started now, so a plugin that cannot run is known at once.
        let started_now = server.session().await;
        started_now.with_context(|| format!("MCP server {name}"))?;
        let tools: Vec<String> = server.specs.lock().keys().cloned().collect();
        if tools.is_empty() && !config.tools.is_empty() {
            let listed: Vec<&str> = config.tools.keys().map(String::as_str).collect();
            server.give_up(format!(
                "MCP server {name} offers none of the tools plugin.json lists ({})",
                listed.join(", ")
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
    fn new(context: &Context, name: &str, config: &McpServer, site: &Site<'_>) -> Self {
        let fill = |text: &String| template::fill(text, site.values);
        let env = config.env.iter();
        Self {
            name: name.to_owned(),
            dir: site.dir.to_owned(),
            command: config.command.iter().map(fill).collect(),
            env: env.map(|(key, value)| (key.clone(), fill(value))).collect(),
            listener: Listener {
                server: name.to_owned(),
                script: site.script.clone(),
            },
            exclusive: config.exclusive,
            max_line_chars: config.max_line_chars,
            offered: config.tools.clone(),
            retry: context.retry,
            specs: Mutex::default(),
            failure: OnceLock::new(),
            gave_up: context.gave_up.clone(),
            gate: tokio::sync::Mutex::new(()),
            state: tokio::sync::Mutex::default(),
        }
    }

    /// The session with its process, which is started when it does not run.
    async fn session(&self) -> Result<Arc<Session<Listener>>> {
        let mut state = self.state.lock().await;
        if let Some(session) = state.session.take() {
            if session.running() {
                state.session = Some(session.clone());
                return Ok(session);
            }
            // It exited since the last call.
            self.strike(&mut state);
        }
        if let Some(at) = self.retry_at(&state) {
            tokio::time::sleep_until(at.into()).await;
        }
        self.usable()?;
        let opened = self.open().await.map(Arc::new);
        match &opened {
            Ok(session) => state.session = Some(session.clone()),
            Err(_) => self.strike(&mut state),
        }
        opened
    }

    /// When the next start may happen: later after every recent failure.
    fn retry_at(&self, state: &Running) -> Option<Instant> {
        let doublings = state.strikes.len().checked_sub(1)?;
        let wait = self.retry.base.saturating_mul(1 << doublings.min(16));
        Some(*state.strikes.last()? + wait.min(self.retry.max))
    }

    /// Records that the process died or did not start, and gives up on it after
    /// too many failures too close together.
    fn strike(&self, state: &mut Running) {
        let now = Instant::now();
        state
            .strikes
            .retain(|at| now.duration_since(*at) <= self.retry.window);
        state.strikes.push(now);
        if state.strikes.len() >= self.retry.limit {
            self.give_up(format!(
                "MCP server {} stopped {} times, so this plugin is no longer used",
                self.name,
                state.strikes.len()
            ));
        }
    }

    /// Refuses what came after somebody ended it for good.
    fn usable(&self) -> Result<()> {
        match self.failure.get() {
            Some(failure) => bail!("{failure}"),
            None => Ok(()),
        }
    }

    /// Never starts it again, for the first reason there was.
    fn give_up(&self, reason: String) {
        let _earlier = self.failure.set(reason);
        self.gave_up.notify_one();
    }

    /// Ends it for good, and waits until the process is gone.
    async fn stop(&self) {
        let _earlier = self.failure.set("the plugin has stopped".into());
        let session = self.state.lock().await.session.take();
        if let Some(session) = session {
            session.stop().await;
        }
    }

    /// Starts the process and lists its tools.
    async fn open(&self) -> Result<Session<Listener>> {
        let session = Session::start(self.listener.clone(), self.program()?);
        let session = tokio::time::timeout(START_TIMEOUT, session)
            .await
            .context("the server did not start in time")??;
        let listed = tokio::time::timeout(START_TIMEOUT, session.tools())
            .await
            .context("the server did not list its tools")??;
        *self.specs.lock() = listed
            .into_iter()
            .filter_map(|spec| self.as_offered(spec))
            .collect();
        Ok(session)
    }

    /// One tool the process lists, cut down to what the plugin offers of it, or
    /// nothing when the plugin offers a tool the server cannot answer: one that
    /// can only fail would cost a call and an approval.
    fn as_offered(&self, spec: rmcp::model::Tool) -> Option<(String, rmcp::model::Tool)> {
        let name = spec.name.to_string();
        let offer = self.offered.get(&name)?;
        match offer::derive(spec, offer) {
            Ok(spec) => Some((name, spec)),
            Err(error) => {
                tracing::warn!(
                    server = self.name,
                    tool = name,
                    %error,
                    "not offering an MCP tool the plugin and the server disagree about"
                );
                None
            }
        }
    }

    /// The program as it starts, in the plugin's folder.
    fn program(&self) -> Result<Command> {
        let (program, args) = self
            .command
            .split_first()
            .context("an MCP server needs a command")?;
        let mut command = if program.starts_with("./") {
            process::prepare(manifest::inside(&self.dir, program)?, Some(&self.dir))
        } else {
            process::prepare(program, Some(&self.dir))
        };
        command.args(args).envs(&self.env);
        Ok(command)
    }

    /// Waits for the calls before this one on a server that runs them one at a
    /// time, in order.
    async fn turn(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if self.exclusive {
            Some(self.gate.lock().await)
        } else {
            None
        }
    }

    /// Calls any of its tools for the plugin itself.
    async fn ask(&self, tool: &str, arguments: Value) -> Result<Value> {
        let _turn = self.turn().await;
        let session = self.session().await?;
        Ok(self.call(&session, tool, arguments).await?.value)
    }

    /// Calls one of the tools the process of `session` has, unless it was stopped
    /// while the call waited for that.
    async fn call(
        &self,
        session: &Session<Listener>,
        tool: &str,
        arguments: Value,
    ) -> Result<Output> {
        let arguments = match arguments {
            Value::Object(arguments) => arguments,
            Value::Null => serde_json::Map::new(),
            _ => bail!("tool arguments must be an object"),
        };
        let params = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
        self.usable()?;
        match tokio::time::timeout(CALL_TIMEOUT, session.call(params)).await {
            Ok(Ok(result)) => reply::reply(result, self.max_line_chars),
            Ok(Err(ServiceError::McpError(refusal))) => bail!("{}", refusal.message),
            Ok(Err(_)) | Err(_) => Err(Unfinished.into()),
        }
    }
}
