//! Desktop plugins: a folder with `plugin.json` and JavaScript that the
//! desktop runs in QuickJS. A plugin moves the avatar, registers tools the
//! companion can call as device capabilities, and interprets what the eyes
//! see before it leaves this computer.
mod catalog;
pub(crate) mod download;
mod js;
mod manifest;
mod mcp;
pub(crate) mod native;
pub(crate) use catalog::{Catalog, Change, Preferences, Row};

use crate::overlay::{core::avatar::Command, renderer::Renderer};
use anyhow::{Context as _, Result, bail, ensure};
use ene_rpc::Capability;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
const OBSERVE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a plugin's MCP guard has to allow or refuse a call.
const GUARD_TIMEOUT: Duration = Duration::from_secs(5);

/// The processes this desktop started, which a plugin may not operate on.
#[derive(Clone, Default)]
pub(crate) struct Processes(Arc<Mutex<BTreeSet<u32>>>);

impl Processes {
    fn add(&self, pid: u32) {
        if let Ok(mut pids) = self.0.lock() {
            pids.insert(pid);
        }
    }

    /// Whether `pid` is this desktop or a process it started, so `guard` can
    /// keep a plugin from clicking ene's own approval cards.
    pub(crate) fn owns(&self, pid: u32) -> bool {
        let me = std::process::id();
        if pid == me || self.0.lock().is_ok_and(|pids| pids.contains(&pid)) {
            return true;
        }
        descendant(pid, me)
    }
}

/// Whether `pid` runs under `ancestor`, by walking Linux's parent links. Other
/// systems cannot tell, so only the processes this desktop started are known.
#[cfg(target_os = "linux")]
fn descendant(pid: u32, ancestor: u32) -> bool {
    let mut current = pid;
    for _ in 0..32 {
        let Some(parent) = parent_of(current) else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        if parent == 0 || parent == current {
            return false;
        }
        current = parent;
    }
    false
}

#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|line| line.starts_with("PPid:"))?;
    line["PPid:".len()..].trim().parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn descendant(_pid: u32, _ancestor: u32) -> bool {
    false
}

/// Whether an approval card or the settings window waits for the user. A guard
/// refuses to change anything while it does, so the AI cannot answer itself.
#[derive(Clone, Default)]
pub(crate) struct Awaited(Arc<AtomicBool>);

impl Awaited {
    pub(crate) fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Called by the window whenever what it shows changes, so the flag follows
    /// an approval card, the settings or the setup as they come and go.
    pub(crate) fn set(&self, waiting: bool) {
        self.0.store(waiting, Ordering::Relaxed);
    }
}

/// What starting a plugin needs from this desktop.
#[derive(Clone)]
pub(crate) struct Context {
    /// The desktop's data folder. Downloads go under it, never into the plugin
    /// folder, which may be read-only.
    pub data: PathBuf,
    pub effects: Effects,
    pub processes: Processes,
    pub awaiting: Awaited,
    pub progress: download::Progress,
    /// Stops the downloads this start is waiting for.
    pub cancel: CancellationToken,
}

impl Context {
    /// A context with nothing but a data folder and a place for effects, which
    /// is all a test needs.
    #[cfg(test)]
    pub(crate) fn new(data: impl Into<PathBuf>, effects: Effects) -> Self {
        Self {
            data: data.into(),
            effects,
            processes: Processes::default(),
            awaiting: Awaited::default(),
            progress: download::Progress::default(),
            cancel: CancellationToken::new(),
        }
    }
}

/// Something a plugin asked the desktop to show.
#[derive(Debug)]
pub(crate) struct Effect {
    pub plugin: String,
    /// `None` moves every character on this desktop.
    pub character: Option<String>,
    pub action: Action,
}

#[derive(Debug)]
pub(crate) enum Action {
    Expression(Option<String>),
    Motion(Motion, bool),
    LookAt {
        yaw: Option<f32>,
        pitch: Option<f32>,
    },
    /// Shows, moves over `duration` seconds or (with `None`) removes the
    /// scene object `id`.
    Prop {
        id: String,
        prop: Option<ene_vrm_wgpu::PropConfig>,
        duration: f32,
    },
    /// Starts, changes or (with `None`) stops the particle emitter `id`.
    Emitter {
        id: String,
        emitter: Option<ene_vrm_wgpu::EmitterConfig>,
    },
    /// Has the host read this aloud without adding it to the conversation.
    Speak(String),
}

#[derive(Debug)]
pub(crate) enum Motion {
    /// A motion the plugin ships.
    File(PathBuf),
    /// One of the desktop's bundled motions, by name.
    Preset(String),
}

pub(crate) type Effects = mpsc::UnboundedSender<Effect>;

/// Carries out plugin effects until every plugin has stopped: speech goes to
/// the host, everything else to the renderer.
pub(crate) async fn show(
    mut effects: mpsc::UnboundedReceiver<Effect>,
    renderer: Option<Renderer>,
    assets: PathBuf,
    speech: mpsc::Sender<crate::network::Action>,
) {
    while let Some(effect) = effects.recv().await {
        let shown: Vec<String> = renderer.as_ref().map_or_else(Vec::new, |renderer| {
            renderer
                .status()
                .borrow()
                .expressions
                .keys()
                .cloned()
                .collect()
        });
        match (effect.action, &renderer) {
            (Action::Speak(text), _) => {
                // Characters on this desktop are keyed by their companion.
                let companion = effect
                    .character
                    .or_else(|| (shown.len() == 1).then(|| shown[0].clone()));
                let Some(companion) = companion else {
                    tracing::warn!(plugin = effect.plugin, "plugin speech names no character");
                    continue;
                };
                let _closed = speech
                    .send(crate::network::Action::Speak(companion, text))
                    .await;
            }
            (action, Some(renderer)) => {
                let characters = effect.character.map_or(shown, |character| vec![character]);
                display(renderer, &effect.plugin, &action, characters, &assets).await;
            }
            (_, None) => {}
        }
    }
}

async fn display(
    renderer: &Renderer,
    plugin: &str,
    action: &Action,
    characters: Vec<String>,
    assets: &std::path::Path,
) {
    for character in characters {
        let Some(command) = command(action, character, assets) else {
            tracing::warn!(plugin, "plugin asked for a missing motion");
            return;
        };
        if let Err(error) = renderer.command(command).await {
            tracing::warn!(plugin, %error, "plugin effect failed");
        }
    }
}

fn command(action: &Action, character: String, assets: &std::path::Path) -> Option<Command> {
    use crate::overlay::renderer::normalize_path;
    Some(match action {
        Action::Expression(name) => Command::Expression {
            character,
            name: name.clone().filter(|name| name != "neutral"),
        },
        Action::Motion(motion, looping) => {
            // A plugin's own file is a gesture; a preset rests if the catalog says so.
            let (path, resting) = match motion {
                Motion::File(path) => (normalize_path(path)?, false),
                Motion::Preset(name) => {
                    let clip = crate::motions::Catalog::load(assets).clip(name)?;
                    (clip.path, clip.resting)
                }
            };
            Command::Motion {
                character,
                motion: Some(path),
                looping: *looping,
                resting,
            }
        }
        Action::LookAt { yaw, pitch } => Command::LookAt {
            character,
            yaw_deg: *yaw,
            pitch_deg: *pitch,
        },
        Action::Prop { id, prop, duration } => Command::Prop {
            character,
            id: id.clone(),
            prop: prop.clone(),
            duration: *duration,
        },
        Action::Emitter { id, emitter } => Command::Emitter {
            character,
            id: id.clone(),
            emitter: emitter.clone(),
        },
        Action::Speak(_) => return None,
    })
}

/// What plugins see of this desktop.
pub(crate) struct Desktop {
    pub renderer: Option<Renderer>,
    pub touches: tokio::sync::broadcast::Receiver<crate::overlay::renderer::AvatarTouch>,
    #[cfg(target_os = "linux")]
    pub lock: crate::screen_lock::LockState,
    /// Where `ene.speak` sends speech for the host.
    pub speech: mpsc::Sender<crate::network::Action>,
}

/// Starts this launch's plugins: the catalog, what it started, and whether
/// a `--plugin` folder could not be read.
pub(crate) fn launch(
    runtime: &tokio::runtime::Runtime,
    desktop: Desktop,
    paths: &crate::Paths,
    preferences: Preferences,
    folders: &[PathBuf],
) -> Result<(Catalog, catalog::Selection, bool)> {
    let (effects, shown) = mpsc::unbounded_channel();
    runtime.spawn(show(
        shown,
        desktop.renderer,
        paths.assets.clone(),
        desktop.speech,
    ));
    let mut catalog = Catalog::new(&paths.plugin_data, preferences, effects)?;
    let missing = !catalog.restore(folders).is_empty();
    let selected = runtime.block_on(catalog.resolve());
    runtime.spawn(forward_touches(catalog.clone(), desktop.touches));
    #[cfg(target_os = "linux")]
    runtime.spawn(forward_lock(catalog.clone(), desktop.lock));
    Ok((catalog, selected, missing))
}

/// Tells plugins when a character on this desktop is clicked (`touch`) or
/// picked up and put down (`drag`).
pub(crate) async fn forward_touches(
    catalog: Catalog,
    mut touches: tokio::sync::broadcast::Receiver<crate::overlay::renderer::AvatarTouch>,
) {
    use crate::overlay::renderer::Gesture;
    use tokio::sync::broadcast::error::RecvError;
    loop {
        let touch = match touches.recv().await {
            Ok(touch) => touch,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return,
        };
        let character = touch.character;
        let (name, data) = match touch.gesture {
            Gesture::Click(region) => {
                let region = region.map(|region| match region {
                    ene_vrm_wgpu::TouchRegion::Head => "head",
                    ene_vrm_wgpu::TouchRegion::Body => "body",
                });
                ("touch", json!({"character": character, "region": region}))
            }
            Gesture::Drag(active) => ("drag", json!({"character": character, "active": active})),
        };
        catalog.emit(name, &data).await;
    }
}

/// Tells plugins when the desktop is locked or unlocked.
#[cfg(target_os = "linux")]
pub(super) async fn forward_lock(catalog: Catalog, mut lock: crate::screen_lock::LockState) {
    let mut last = None;
    while lock.changed().await.is_ok() {
        let locked = *lock.borrow_and_update();
        if let Some(locked) = locked
            && last != Some(locked)
        {
            last = Some(locked);
            catalog.emit("lock", &json!({"locked": locked})).await;
        }
    }
}

/// The folder a plugin keeps its own state in, created when it starts: what
/// `${data}` means in its `command` and `env`. A program a plugin runs must not
/// share the state of the same program the person installed for themselves, and
/// the plugin's own folder may be read-only.
fn private_data(data: &std::path::Path, id: &str) -> Result<PathBuf> {
    let dir = data.join("plugins-data").join(id);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("cannot make a data folder at {}", dir.display()))?;
    Ok(dir)
}

/// A running plugin. Its thread stops when the last clone is dropped.
#[derive(Clone)]
pub(crate) struct ClientPlugin(Arc<Inner>);

struct Inner {
    id: String,
    revision: String,
    dir: PathBuf,
    tools: Vec<js::Tool>,
    /// Tools the plugin's MCP servers offer; the servers stop with it.
    mcp: mcp::Mcp,
    interprets: bool,
    inbox: std::sync::mpsc::Sender<js::Message>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _stopped = self.inbox.send(js::Message::Stop);
    }
}

impl ClientPlugin {
    async fn start(dir: PathBuf, context: Context) -> Result<Self> {
        let (manifest, revision) = {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || {
                anyhow::Ok((manifest::Manifest::read(&dir)?, manifest::revision(&dir)?))
            })
            .await??
        };
        // Only the servers of this desktop are fetched, and only once the user
        // enabled the plugin, which is what starting it means.
        let installs = download::install(
            &context.data,
            &manifest.id,
            &manifest.downloads,
            &manifest.downloads_used(),
            &context.progress,
            &context.cancel,
        )
        .await
        .with_context(|| format!("plugin {}", manifest.id))?;
        let motions = manifest
            .motions
            .iter()
            .map(|(name, file)| Ok((name.clone(), manifest::inside(&dir, file)?)))
            .collect::<Result<_>>()?;
        let (inbox, started) = js::spawn(js::Setup {
            id: manifest.id.clone(),
            dir: dir.clone(),
            main: manifest::inside(&dir, &manifest.main)?,
            motions,
            effects: context.effects,
            native: manifest
                .native_library(&dir)
                .map(|library| native::command(&library))
                .transpose()?,
            processes: context.processes.clone(),
            awaiting: context.awaiting,
        })
        .await?;
        let mcp = mcp::start(
            &dir,
            &private_data(&context.data, &manifest.id)?,
            &manifest,
            &installs,
            &context.processes,
        )
        .await?;
        ensure!(
            mcp.iter()
                .all(|tool| started.tools.iter().all(|own| own.name != tool.name())),
            "a JavaScript tool and an MCP tool share a name"
        );
        Ok(Self(Arc::new(Inner {
            id: manifest.id,
            revision,
            dir,
            mcp,
            tools: started.tools,
            interprets: started.interprets,
            inbox,
        })))
    }

    fn capability_name(&self, tool: &str) -> String {
        format!("plugin.{}.{tool}", self.0.id)
    }

    /// Why this plugin cannot be used, when one of its MCP servers gave up or
    /// lists none of the tools the plugin offers.
    pub(crate) fn unusable(&self) -> Option<String> {
        self.0.mcp.failure()
    }

    /// The tools this plugin registered, as device capabilities. The schema
    /// carries the plugin's revision, so an edited plugin needs approval anew.
    /// A server's tools work only in tasks, and are read-only only when the
    /// server says so. A plugin that cannot be used offers nothing.
    pub(crate) fn capabilities(&self) -> Vec<Capability> {
        if self.unusable().is_some() {
            return Vec::new();
        }
        let own = self.0.tools.iter().map(|tool| {
            let capability = self.capability(&tool.name, tool.parameters.clone());
            Capability {
                description: tool.description.clone(),
                read_only: !tool.confirm,
                dialogue: true,
                ..capability
            }
        });
        // A tool whose server is between processes is not offered until it has
        // listed its tools again.
        let served = self.0.mcp.iter().filter_map(|tool| {
            let spec = tool.spec()?;
            let schema = Value::Object((*spec.input_schema).clone());
            let capability = self.capability(tool.name(), schema);
            Some(Capability {
                description: spec.description.as_deref().unwrap_or_default().to_owned(),
                read_only: tool.read_only(),
                ..capability
            })
        });
        own.chain(served).collect()
    }

    fn capability(&self, tool: &str, mut schema: Value) -> Capability {
        if let Some(object) = schema.as_object_mut() {
            object.insert("$comment".into(), json!(self.0.revision));
        }
        Capability {
            name: self.capability_name(tool),
            schema_json: schema.to_string(),
            group: format!("plugin.{}", self.0.id),
            immediate: true,
            ..Default::default()
        }
    }

    pub(crate) fn serves(&self, capability: &str) -> bool {
        let names = self.0.tools.iter().map(|tool| tool.name.as_str());
        let served = self.0.mcp.iter().map(mcp::Tool::name);
        names
            .chain(served)
            .any(|tool| self.capability_name(tool) == capability)
    }

    pub(crate) fn serves_perception(&self) -> bool {
        self.0.interprets
    }

    async fn call(
        &self,
        tool: Option<String>,
        input: Vec<Value>,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let (reply, answer) = oneshot::channel();
        self.0
            .inbox
            .send(js::Message::Call { tool, input, reply })
            .ok()
            .context("the plugin has stopped")?;
        tokio::select! {
            answer = tokio::time::timeout(limit, answer) => {
                answer.context("the plugin did not answer in time")?
                    .context("the plugin has stopped")?
            }
            () = cancel.cancelled() => anyhow::bail!("cancelled"),
        }
    }

    /// Runs the tool behind `capability` for `companion` and returns what it
    /// resolved to.
    pub(crate) async fn run_tool(
        &self,
        capability: &str,
        arguments: Value,
        companion: &str,
        cancel: &CancellationToken,
    ) -> Result<(Value, Option<ene_rpc::ScreenFrame>)> {
        if let Some(failure) = self.unusable() {
            bail!("{failure}");
        }
        if let Some(tool) = self
            .0
            .mcp
            .iter()
            .find(|tool| self.capability_name(tool.name()) == capability)
        {
            return self.run_mcp(tool, arguments, cancel).await;
        }
        let tool = self
            .0
            .tools
            .iter()
            .find(|tool| self.capability_name(&tool.name) == capability)
            .context("capability unsupported")?;
        let context = json!({"companion": companion});
        let value = self
            .call(
                Some(tool.name.clone()),
                vec![arguments, context],
                TOOL_TIMEOUT,
                cancel,
            )
            .await?;
        Ok((value, None))
    }

    /// Runs one of a server's tools: an argument the plugin does not offer is
    /// refused first, then the plugin's guard decides, and its observers see the
    /// result afterwards. All of them get frozen copies, so what was approved is
    /// exactly what runs.
    async fn run_mcp(
        &self,
        tool: &mcp::Tool,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<(Value, Option<ene_rpc::ScreenFrame>)> {
        tool.refuse_unoffered(&arguments)?;
        let (server, name) = (tool.server().to_owned(), tool.name().to_owned());
        self.guard(&server, &name, &arguments, cancel).await?;
        let result = tool.call(arguments.clone(), cancel).await;
        self.observed(&server, &name, &arguments, &result);
        result
    }

    /// Asks the plugin's `ene.mcp.guard` whether this call may run. A throw, a
    /// timeout or a stopped plugin refuses it.
    async fn guard(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let (reply, answer) = oneshot::channel();
        self.0
            .inbox
            .send(js::Message::Guard {
                server: server.to_owned(),
                tool: tool.to_owned(),
                args: args.clone(),
                reply,
            })
            .ok()
            .context("the plugin has stopped")?;
        tokio::select! {
            answer = tokio::time::timeout(GUARD_TIMEOUT, answer) => {
                answer.context("the plugin did not answer in time")?.context("the plugin has stopped")?
            }
            () = cancel.cancelled() => bail!("cancelled"),
        }
    }

    /// Shows the result to the plugin's `ene.mcp.on` handlers, which only watch.
    fn observed(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        result: &Result<(Value, Option<ene_rpc::ScreenFrame>)>,
    ) {
        let shown = match result {
            Ok((value, _)) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        let _stopped = self.0.inbox.send(js::Message::Observed {
            server: server.to_owned(),
            tool: tool.to_owned(),
            args: args.clone(),
            result: shown,
        });
    }

    /// Asks the plugin to describe the front window; it answers with
    /// `{observation, interpretation}`.
    pub(crate) async fn observe(
        &self,
        application: &str,
        title: &str,
        idle: Option<bool>,
        cancel: &CancellationToken,
    ) -> Result<(String, String)> {
        let input = |text: &str| text[..text.floor_char_boundary(text.len().min(1024))].to_owned();
        let sample =
            json!({"application": input(application), "title": input(title), "idle": idle});
        let value = self
            .call(None, vec![sample], OBSERVE_TIMEOUT, cancel)
            .await?;
        let text = |key| -> Result<String> {
            let field = value.get(key).and_then(Value::as_str).unwrap_or_default();
            ensure!(
                field.len() <= 1000,
                "plugin observation exceeds the size limit"
            );
            Ok(field.to_owned())
        };
        Ok((text("observation")?, text("interpretation")?))
    }

    /// Passes a desktop event to the plugin's `ene.on` handlers.
    pub(crate) fn emit(&self, name: &str, data: Value) {
        let _stopped = self.0.inbox.send(js::Message::Event {
            name: name.to_owned(),
            data,
        });
    }
}

#[cfg(test)]
mod tests;
