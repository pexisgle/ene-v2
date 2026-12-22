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

/// One `play` at a time: the pointer and the keyboard belong to whoever has
/// them, and two calls would take each other's input.
#[cfg(windows)]
static DRIVING: Mutex<()> = Mutex::new(());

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

/// Stops a script call's own work when the call ends, however it ends: `play`
/// waits on this token, so a call that timed out or whose caller went away does
/// not leave the input running.
struct Ends(CancellationToken);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.cancel();
    }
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

/// The one thing a step may do, and the fields that step may carry.
#[cfg(windows)]
const ACTIONS: [&str; 6] = ["keys", "click", "move", "look", "scroll", "wait"];

/// What `ene.desktop.play` drives: the picture last seen on each window, and the
/// frame a script tool may hand back as its result.
#[cfg(windows)]
#[derive(Clone)]
pub(crate) struct Play {
    processes: Processes,
    awaiting: Awaited,
    /// Where the last picture of each window came from, so a coordinate the
    /// model gives in it can be turned back into a place on the screen.
    pictures: Arc<Mutex<std::collections::BTreeMap<u64, ene_platform_os::play::Picture>>>,
    /// The frame of the latest call: a tool result that names it takes it, and
    /// only the latest is kept.
    frame: Arc<Mutex<Option<ene_rpc::ScreenFrame>>>,
}

#[cfg(windows)]
impl Play {
    pub(crate) fn new(processes: Processes, awaiting: Awaited) -> Self {
        Self {
            processes,
            awaiting,
            pictures: Arc::default(),
            frame: Arc::default(),
        }
    }

    /// Plays one call, and comes back with what to tell the model and the
    /// picture to show it. This runs on a thread of its own: the desktop's input
    /// is taken for as long as the steps hold it.
    pub(crate) fn perform(
        &self,
        request: &ene_platform_os::play::Request,
        cancel: &CancellationToken,
    ) -> Result<(String, ene_rpc::ScreenFrame)> {
        use ene_platform_os::play;

        // Two calls must not take each other's input. A poisoned lock still
        // says the call before this one ended, so it is not a reason to refuse.
        let _driving = DRIVING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A call that was stopped while it waited for the desktop to be free
        // must not take it: no picture, and nothing sent.
        ensure!(
            !cancel.is_cancelled(),
            "cancelled before the desktop was taken"
        );
        // The picture this window last showed, which is what x,y refer to.
        let seen = self
            .pictures
            .lock()
            .ok()
            .and_then(|pictures| pictures.get(&request.window).copied());
        let stopped = || cancel.is_cancelled();
        let asked = || self.awaiting.get();
        let owns = |pid| self.processes.owns(pid);
        let rules = play::Rules {
            stopped: &stopped,
            asked: &asked,
            owns: &owns,
        };
        let played = play::play(request, seen, &rules)?;
        let frame = crate::computer::encode(played.pixels)?;
        let picture = play::Picture {
            size: (frame.width, frame.height),
            ..played.picture
        };
        if let Ok(mut pictures) = self.pictures.lock() {
            pictures.insert(request.window, picture);
        }
        let ran = match played.steps {
            0 => "No steps ran.".to_owned(),
            1 => "Ran 1 step.".to_owned(),
            steps => format!("Ran {steps} steps."),
        };
        let text = format!(
            "{ran} The picture is {}x{} pixels of the window's client area, and x,y are pixels of \
             this picture.",
            frame.width, frame.height
        );
        self.keep(&frame);
        Ok((text, frame))
    }

    /// Keeps `frame` for a tool result to name, replacing the one before it.
    pub(crate) fn keep(&self, frame: &ene_rpc::ScreenFrame) {
        if let Ok(mut latest) = self.frame.lock() {
            *latest = Some(frame.clone());
        }
    }

    /// The frame `id` names, when it is the one this call took.
    pub(crate) fn take(&self, id: &str) -> Option<ene_rpc::ScreenFrame> {
        let mut latest = self.frame.lock().ok()?;
        match latest.as_ref() {
            Some(frame) if frame.id == id => latest.take(),
            _ => None,
        }
    }
}

/// The call a plugin's `play` arguments describe.
///
/// Everything is checked here, so a call this desktop will not carry out is
/// refused while nothing has been sent.
#[cfg(windows)]
pub(crate) fn play_arguments(args: &Value) -> Result<ene_platform_os::play::Request> {
    use ene_platform_os::play;

    let carried = |name: &str| args.get(name);
    let pid = number(carried("pid"), "pid")?;
    let window = number(carried("window_id"), "window_id")?;
    let front = match carried("front") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(front)) => *front,
        Some(_) => bail!("front is true or false"),
    };
    let steps = match carried("steps") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(steps)) => steps.iter().map(one_step).collect::<Result<_>>()?,
        Some(_) => bail!("steps is a list of steps"),
    };
    play::Request::new(
        u32::try_from(pid).context("pid is the process id list_windows reported")?,
        u64::try_from(window).context("window_id is the window list_windows reported")?,
        front,
        steps,
    )
}

/// One step of a call, from what the model wrote.
#[cfg(windows)]
fn one_step(value: &Value) -> Result<ene_platform_os::play::Step> {
    use ene_platform_os::play;

    let step = value.as_object().context("a step is an object")?;
    let named: Vec<&String> = step
        .keys()
        .filter(|key| ACTIONS.contains(&key.as_str()))
        .collect();
    let [action] = named.as_slice() else {
        bail!("a step is exactly one of keys, click, move, look, scroll or wait");
    };
    let allowed: &[&str] = match action.as_str() {
        "click" => &["ms", "button", "to"],
        "keys" | "look" => &["ms"],
        _ => &[],
    };
    for key in step.keys() {
        ensure!(
            key == *action || allowed.contains(&key.as_str()),
            "a {action} step has no field \"{key}\""
        );
    }
    Ok(match action.as_str() {
        "keys" => play::Step::Keys {
            keys: names(step.get("keys"))?
                .iter()
                .map(|name| play::Key::parse(name))
                .collect::<Result<_>>()?,
            ms: millis(step.get("ms"), play::HOLD)?,
        },
        "click" => play::Step::Click {
            at: pixel(step.get("click"))?,
            button: match step.get("button") {
                None | Some(Value::Null) => play::Button::Left,
                Some(button) => play::Button::parse(
                    button.as_str().context("button is left, right or middle")?,
                )?,
            },
            ms: millis(step.get("ms"), play::HOLD)?,
            to: match step.get("to") {
                None | Some(Value::Null) => None,
                Some(to) => Some(pixel(Some(to))?),
            },
        },
        "move" => play::Step::Move {
            to: pixel(step.get("move"))?,
        },
        "look" => play::Step::Look {
            by: pixel(step.get("look"))?,
            ms: millis(step.get("ms"), play::LOOK)?,
        },
        "scroll" => play::Step::Scroll {
            notches: i32::try_from(number(step.get("scroll"), "scroll")?)
                .context("scroll counts wheel notches")?,
        },
        _ => play::Step::Wait {
            ms: i32::try_from(number(step.get("wait"), "wait")?)
                .context("wait is a number of milliseconds")
                .and_then(|ms| u32::try_from(ms).context("wait is at most 5000 milliseconds"))?,
        },
    })
}

/// A whole number the model wrote.
#[cfg(windows)]
fn number(value: Option<&Value>, name: &str) -> Result<i64> {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .with_context(|| format!("{name} is a whole number")),
        _ => bail!("{name} is a whole number"),
    }
}

/// How long a step holds, or the default when it does not say.
#[cfg(windows)]
fn millis(value: Option<&Value>, default: u32) -> Result<u32> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|ms| u32::try_from(ms).ok())
            .with_context(|| format!("ms is 0 to 5000 milliseconds, not {number}")),
        Some(_) => bail!("ms is 0 to 5000 milliseconds"),
    }
}

/// The key names of a `keys` step.
#[cfg(windows)]
fn names(value: Option<&Value>) -> Result<Vec<&str>> {
    let Some(Value::Array(keys)) = value else {
        bail!("keys is a list of key names, such as [\"w\", \"shift\"]")
    };
    keys.iter()
        .map(|key| key.as_str().context("a key is a name, such as \"w\""))
        .collect()
}

/// A place in the picture, as the model wrote it.
#[cfg(windows)]
fn pixel(value: Option<&Value>) -> Result<(i32, i32)> {
    let Some(Value::Array(pair)) = value else {
        bail!("a coordinate is [x, y], in pixels of the last picture")
    };
    let [x, y] = pair.as_slice() else {
        bail!("a coordinate is [x, y], in pixels of the last picture")
    };
    Ok((
        i32::try_from(number(Some(x), "x")?).context("x is a pixel of the picture")?,
        i32::try_from(number(Some(y), "y")?).context("y is a pixel of the picture")?,
    ))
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

/// The longest title or source a declaration may carry, which is what the host
/// accepts for a name.
const MAX_LABEL: usize = 100;

/// `text` cut to [`MAX_LABEL`] bytes at a character boundary. The host refuses a
/// whole declaration whose title or source is longer, so one long plugin name or
/// MCP title is cut here rather than costing this desktop its connection.
fn label(text: &str) -> String {
    if text.len() <= MAX_LABEL {
        return text.to_owned();
    }
    let mut end = MAX_LABEL;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// A running plugin. Its thread stops when the last clone is dropped.
#[derive(Clone)]
pub(crate) struct ClientPlugin(Arc<Inner>);

struct Inner {
    id: String,
    /// What the plugin calls itself, which is the heading its tools are listed
    /// under.
    name: String,
    revision: String,
    dir: PathBuf,
    tools: Vec<js::Tool>,
    /// Tools the plugin's MCP servers offer; the servers stop with it.
    mcp: mcp::Mcp,
    interprets: bool,
    inbox: std::sync::mpsc::Sender<js::Message>,
    /// What `ene.desktop.play` drives, where this desktop has one.
    #[cfg(windows)]
    play: Play,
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
        #[cfg(windows)]
        let play = Play::new(context.processes.clone(), context.awaiting.clone());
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
            #[cfg(windows)]
            play: play.clone(),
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
            name: manifest.name,
            revision,
            dir,
            mcp,
            tools: started.tools,
            interprets: started.interprets,
            inbox,
            #[cfg(windows)]
            play,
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
            let capability = self.capability(&tool.name, None, tool.parameters.clone());
            Capability {
                description: tool.description.clone(),
                read_only: !tool.confirm,
                dialogue: tool.dialogue,
                ..capability
            }
        });
        // A tool whose server is between processes is not offered until it has
        // listed its tools again.
        let served = self.0.mcp.iter().filter_map(|tool| {
            let spec = tool.spec()?;
            let title = spec
                .title
                .clone()
                .or_else(|| spec.annotations.as_ref()?.title.clone());
            let schema = Value::Object((*spec.input_schema).clone());
            let capability = self.capability(tool.name(), title, schema);
            Some(Capability {
                description: spec.description.as_deref().unwrap_or_default().to_owned(),
                read_only: tool.read_only(),
                ..capability
            })
        });
        own.chain(served).collect()
    }

    /// One tool's declaration: what it is called, how a person reads it and
    /// where it comes from. A plugin's tools are the person's to grant, so none
    /// of them is granted before they say so.
    fn capability(&self, tool: &str, title: Option<String>, mut schema: Value) -> Capability {
        if let Some(object) = schema.as_object_mut() {
            object.insert("$comment".into(), json!(self.0.revision));
        }
        Capability {
            name: self.capability_name(tool),
            title: label(
                &title
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| tool.to_owned()),
            ),
            source: label(&self.0.name),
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
        // What the script started belongs to this call: a call that times out,
        // or whose caller goes away, ends it too, so nothing it began runs on
        // with nobody to answer.
        let stop = cancel.child_token();
        let _ends = Ends(stop.clone());
        let (reply, answer) = oneshot::channel();
        self.0
            .inbox
            .send(js::Message::Call {
                tool,
                input,
                reply,
                cancel: stop,
            })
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
        Ok(self.take_picture(value))
    }

    /// The picture a script tool's result names, as the frame of its call.
    ///
    /// `ene.desktop.play` resolves to `{text, picture}`, where `picture` is a
    /// handle to a frame this desktop keeps. A result that names the latest one
    /// carries it and the handle drops out of the text; any other handle is
    /// ignored, and the frame waits where it is until the next call replaces it.
    fn take_picture(&self, value: Value) -> (Value, Option<ene_rpc::ScreenFrame>) {
        #[cfg(windows)]
        if let Some(frame) = value
            .get("picture")
            .and_then(Value::as_str)
            .and_then(|id| self.0.play.take(id))
        {
            let mut result = value;
            if let Some(object) = result.as_object_mut() {
                object.remove("picture");
            }
            return (result, Some(frame));
        }
        (value, None)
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
