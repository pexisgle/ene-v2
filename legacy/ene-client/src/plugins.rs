//! Desktop plugins: a folder with `plugin.json` and JavaScript that the
//! desktop runs in QuickJS. A plugin moves the avatar, registers tools the
//! companion can call as device capabilities, and interprets what the eyes
//! see before it leaves this computer.

mod catalog;
mod download;
mod js;
mod manifest;
mod mcp;
use catalog::Catalog;
pub(crate) use catalog::{Change, Row, Source, Standing};
pub(crate) use download::Fetching;

use crate::{
    motions::Catalog as Motions,
    network::Output,
    overlay::{Cue, Gesture, Overlay, Touch},
    preferences::PreferenceFile,
    screen::ScreenState,
};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use ene_rpc::{self as w, Capability};
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{
    Notify,
    broadcast::{self, error::RecvError},
    mpsc, oneshot, watch,
};

const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
const OBSERVE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a plugin's MCP guard has to allow or refuse a call.
const GUARD_TIMEOUT: Duration = Duration::from_secs(5);

/// A call went out, but what it did is not known.
#[derive(Debug)]
pub(crate) struct Unfinished;

impl std::fmt::Display for Unfinished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "The call was sent but its answer never came, so it may have taken effect. Look at \
             the actual state before calling again.",
        )
    }
}

impl std::error::Error for Unfinished {}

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
    /// What this desktop's characters can play, besides the plugins' own motions.
    pub motions: Arc<Motions>,
    pub effects: Effects,
    pub awaiting: Awaited,
    /// What is downloaded now.
    pub fetching: watch::Sender<Option<Fetching>>,
    /// How a broken MCP server is started again.
    pub retry: mcp::Retry,
    /// Told when a plugin gives up on one of its servers.
    pub gave_up: Arc<Notify>,
}

impl Context {
    /// A context with nothing but a data folder and a place for effects, which
    /// is all a test needs, and no patience for a broken server.
    #[cfg(test)]
    pub(crate) fn new(data: impl Into<PathBuf>, effects: Effects) -> Self {
        Self {
            data: data.into(),
            motions: Arc::default(),
            effects,
            awaiting: Awaited::default(),
            fetching: watch::Sender::default(),
            retry: mcp::Retry {
                base: Duration::from_millis(20),
                max: Duration::from_millis(80),
                limit: 3,
                ..Default::default()
            },
            gave_up: Arc::default(),
        }
    }
}

/// Something a plugin asked this desktop for.
#[derive(Debug, PartialEq)]
pub(crate) struct Effect {
    pub plugin: String,
    /// `None` is every character on this desktop.
    pub character: Option<String>,
    pub act: Act,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Act {
    Cue(Cue),
    /// Has the host read this aloud without adding it to the conversation.
    Speak(String),
}

pub(crate) type Effects = mpsc::UnboundedSender<Effect>;

/// Carries out what plugins ask for until every plugin has stopped.
async fn perform(
    mut effects: mpsc::UnboundedReceiver<Effect>,
    overlay: Overlay,
    speak: impl AsyncFn(w::SpeakRequest) -> Result<()>,
) {
    while let Some(effect) = effects.recv().await {
        let characters = match effect.character {
            Some(character) => vec![character],
            None => overlay.characters(),
        };
        let done = match effect.act {
            Act::Cue(cue) => {
                let each = characters.iter();
                let each = each.map(|character| overlay.perform(character, cue.clone()));
                join_all(each).await.into_iter().collect()
            }
            Act::Speak(text) => match <[String; 1]>::try_from(characters) {
                Ok([companion_id]) => {
                    speak(w::SpeakRequest {
                        companion_id,
                        text,
                        ..Default::default()
                    })
                    .await
                }
                Err(_) => Err(anyhow!("the speech names no character")),
            },
        };
        if let Err(error) = done {
            tracing::warn!(effect.plugin, %error, "a plugin's effect was not carried out");
        }
    }
}

/// What plugins see of this desktop.
pub(crate) struct Desktop {
    pub overlay: Overlay,
    pub motions: Arc<Motions>,
    pub touches: broadcast::Receiver<Touch>,
    pub screen: ScreenState,
    pub awaiting: Awaited,
    /// The host that says what a plugin has a companion say.
    pub link: watch::Receiver<Option<crate::network::Clients>>,
    pub preferences: PreferenceFile,
    /// Where the windows hear what could not be done.
    pub updates: mpsc::Sender<crate::network::Update>,
}

/// The plugins that run now.
pub(crate) type Running = Arc<[ClientPlugin]>;

/// The plugins of this desktop. One task starts and stops them, so nobody
/// waits while one of them fetches what it needs.
#[derive(Clone)]
pub(crate) struct Plugins {
    changes: mpsc::UnboundedSender<Change>,
    pub running: watch::Receiver<Running>,
    /// Every plugin that is here, as the settings list it.
    pub rows: watch::Receiver<Vec<Row>>,
    /// What is downloaded now.
    pub fetching: watch::Receiver<Option<Fetching>>,
}

impl Plugins {
    pub(crate) fn launch(
        desktop: Desktop,
        paths: &crate::Paths,
        folders: Vec<PathBuf>,
    ) -> Result<Self> {
        let (effects, asked) = mpsc::unbounded_channel();
        let link = desktop.link;
        let speak = async move |request| {
            let host = link.borrow().as_ref().map(|link| link.voice.clone());
            host.context("no host is connected")?.speak(request).await?;
            Ok(())
        };
        tokio::spawn(perform(asked, desktop.overlay, speak));
        let data = std::path::absolute(&paths.plugin_data)?;
        let folders = catalog::Folders::new(&data, folders)?;
        let (progress, fetching) = watch::channel(None);
        let context = Context {
            data,
            motions: desktop.motions,
            effects,
            awaiting: desktop.awaiting,
            fetching: progress,
            retry: mcp::Retry::default(),
            gave_up: Arc::default(),
        };
        let (changes, asked) = mpsc::unbounded_channel();
        let (started, running) = watch::channel(Running::default());
        let (listed, rows) = watch::channel(Vec::new());
        let catalog = Catalog::new(folders, context, desktop.preferences);
        tokio::spawn(catalog.serve(asked, started, listed, desktop.updates));
        tokio::spawn(forward_touches(running.clone(), desktop.touches));
        tokio::spawn(forward_lock(running.clone(), desktop.screen));
        Ok(Self {
            changes,
            running,
            rows,
            fetching,
        })
    }

    /// Asks for a change, which shows in the rows once it is made.
    pub(crate) fn change(&self, change: Change) {
        let _stopped = self.changes.send(change);
    }
}

/// Passes a desktop event to every running plugin's `ene.on` handlers.
fn emit(plugins: &watch::Receiver<Running>, name: &str, data: &Value) {
    for plugin in plugins.borrow().iter() {
        plugin.emit(name.to_owned(), vec![data.clone()]);
    }
}

/// Tells plugins when a character on this desktop is clicked (`touch`) or
/// picked up and put down (`drag`).
async fn forward_touches(
    plugins: watch::Receiver<Running>,
    mut touches: broadcast::Receiver<Touch>,
) {
    loop {
        let touch = match touches.recv().await {
            Ok(touch) => touch,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return,
        };
        let character = touch.character;
        let (name, data) = match touch.gesture {
            Gesture::Click(region) => (
                "touch",
                json!({"character": character, "region": region.name()}),
            ),
            Gesture::Drag(active) => ("drag", json!({"character": character, "active": active})),
        };
        emit(&plugins, name, &data);
    }
}

/// Tells plugins when the desktop is locked or unlocked.
async fn forward_lock(plugins: watch::Receiver<Running>, mut screen: ScreenState) {
    let mut last = None;
    while screen.changed().await.is_ok() {
        let locked = screen.borrow_and_update().locked;
        if locked.is_some() && locked != last {
            last = locked;
            emit(&plugins, "lock", &json!({"locked": locked}));
        }
    }
}

/// `text` cut to what a title or a source may hold, at a character boundary.
fn label(text: &str) -> String {
    text[..text.floor_char_boundary(Capability::MAX_LABEL)].to_owned()
}

/// A running plugin, which stops when it is told to or when the last clone is
/// dropped.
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
        // A plugin starts once the user enabled it, so this downloads nothing
        // they did not agree to.
        let folders = download::install(&context, &manifest).await;
        let mut values = folders.with_context(|| format!("plugin {}", manifest.id))?;
        let own_motions = manifest
            .motions
            .iter()
            .map(|(name, file)| Ok((name.clone(), manifest::inside(&dir, file)?)))
            .collect::<Result<_>>()?;
        let (calls, asked) = mpsc::unbounded_channel();
        let (inbox, started) = js::spawn(js::Setup {
            id: manifest.id.clone(),
            dir: dir.clone(),
            main: manifest::inside(&dir, &manifest.main)?,
            own_motions,
            motions: context.motions.clone(),
            effects: context.effects.clone(),
            calls,
            awaiting: context.awaiting.clone(),
        })
        .await?;
        // A program a plugin runs must not share the state of the same program the
        // person installed for themselves, and the plugin folder may be read-only.
        let data = context.data.join("plugins-data").join(&manifest.id);
        std::fs::create_dir_all(&data)
            .with_context(|| format!("cannot make a data folder at {}", data.display()))?;
        values.insert(manifest::DATA.into(), data.to_string_lossy().into_owned());
        values.insert(manifest::ARCH.into(), std::env::consts::ARCH.into());
        let site = mcp::Site {
            dir: &dir,
            values: &values,
            script: &inbox,
        };
        let mcp = mcp::start(&context, &manifest, site).await?;
        mcp.answer(asked, inbox.clone());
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
        })))
    }

    /// Stops the script and the MCP servers, whoever else holds this plugin, and
    /// waits until nothing runs in its folder.
    async fn stop(&self) {
        let _stopped = self.0.inbox.send(js::Message::Stop);
        self.0.mcp.stop().await;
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
        // A tool that its server no longer lists is not offered.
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
        let group = format!("plugin.{}", self.0.id);
        Capability {
            name: format!("{group}.{tool}"),
            title: label(
                &title
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| tool.to_owned()),
            ),
            source: label(&self.0.name),
            schema_json: schema.to_string(),
            group,
            immediate: true,
            ..Default::default()
        }
    }

    /// The tool that `capability` names.
    fn find(&self, capability: &str) -> Option<Served<'_>> {
        let tool = capability.strip_prefix("plugin.")?;
        let tool = tool.strip_prefix(self.0.id.as_str())?.strip_prefix('.')?;
        let mut own = self.0.tools.iter();
        let mut servers = self.0.mcp.iter();
        let own = own.find(|own| own.name == tool).map(Served::Script);
        own.or_else(|| servers.find(|its| its.name() == tool).map(Served::Server))
    }

    pub(crate) fn serves(&self, capability: &str) -> bool {
        self.find(capability).is_some()
    }

    pub(crate) fn serves_perception(&self) -> bool {
        self.0.interprets
    }

    /// Has the plugin's script handle one call. A throw, a timeout or a stopped
    /// plugin is an error.
    async fn call(
        &self,
        handler: js::Handler,
        input: Vec<Value>,
        limit: Duration,
    ) -> Result<Value> {
        let (reply, answer) = oneshot::channel();
        self.0
            .inbox
            .send(js::Message::Call {
                handler,
                input,
                reply,
            })
            .ok()
            .context("the plugin has stopped")?;
        let answer = tokio::time::timeout(limit, answer).await;
        answer
            .context("the plugin did not answer in time")?
            .context("the plugin has stopped")?
    }

    /// Runs the tool behind `capability` for `companion` and returns what it
    /// resolved to.
    pub(crate) async fn run_tool(
        &self,
        capability: &str,
        arguments: Value,
        companion: &str,
    ) -> Result<Output> {
        if let Some(failure) = self.unusable() {
            bail!("{failure}");
        }
        match self.find(capability).context("capability unsupported")? {
            Served::Script(tool) => {
                let handler = js::Handler::Tool(tool.name.clone());
                let input = vec![arguments, json!({"companion": companion})];
                let value = self.call(handler, input, TOOL_TIMEOUT).await?;
                Ok(value.into())
            }
            Served::Server(tool) => self.run_mcp(tool, arguments).await,
        }
    }

    /// Runs one of a server's tools: an argument the plugin does not offer is
    /// refused first, then the plugin's guard decides, and its observers see the
    /// result afterwards. All of them get copies, so what was approved is exactly
    /// what runs.
    async fn run_mcp(&self, tool: &mcp::Tool, arguments: Value) -> Result<Output> {
        tool.check(&arguments)?;
        let guard = js::Handler::Guard(tool.server().to_owned());
        let called = vec![json!(tool.name()), arguments.clone()];
        self.call(guard, called.clone(), GUARD_TIMEOUT).await?;
        let result = tool.call(arguments).await;
        let shown = match &result {
            Ok(output) => output.value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        let args = called.into_iter().chain([shown]).collect();
        self.emit(js::mcp_event(tool.server(), js::RESULT), args);
        result
    }

    /// Asks the plugin to describe the front window; it answers with
    /// `{observation, interpretation}`.
    pub(crate) async fn observe(
        &self,
        application: &str,
        title: &str,
        idle: Option<bool>,
    ) -> Result<(String, String)> {
        let sample = json!({"application": application, "title": title, "idle": idle});
        let value = self
            .call(js::Handler::Perception, vec![sample], OBSERVE_TIMEOUT)
            .await?;
        let text = |key| -> Result<String> {
            let field = value.get(key).and_then(Value::as_str).unwrap_or_default();
            ensure!(
                field.len() <= ene_rpc::Perception::MAX_TEXT,
                "plugin observation exceeds the size limit"
            );
            Ok(field.to_owned())
        };
        Ok((text("observation")?, text("interpretation")?))
    }

    /// Tells the plugin's `ene.on` handlers what happened. They only watch.
    fn emit(&self, name: String, args: Vec<Value>) {
        let _stopped = self.0.inbox.send(js::Message::Event { name, args });
    }
}

/// What answers a call to a plugin's tool.
enum Served<'a> {
    /// The plugin's own script.
    Script(&'a js::Tool),
    /// One of its MCP servers.
    Server(&'a mcp::Tool),
}

#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;
