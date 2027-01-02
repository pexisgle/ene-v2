//! One plugin's JavaScript, on its own thread with its own QuickJS runtime.
//!
//! The thread waits for messages and timers, runs their handlers, then drains
//! the promise jobs those queued. Every entry into JavaScript gets a time
//! budget: a script that overruns it is interrupted with an exception, so a
//! runaway loop stops the call, not the desktop.

mod api;
mod scene;

pub(super) use api::{RESULT, mcp_event};

use super::{Act, Effect};
use crate::{motions::Catalog, overlay::Cue};
use anyhow::{Context as _, Result, anyhow};
use ene_vrm_wgpu::Attachment;
use rquickjs::{
    CatchResultExt as _, Context, Ctx, Exception, Function, Module, Persistent, Promise, Runtime,
    Value as JsValue,
    function::Args,
    loader::{Loader, Resolver},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    path::{Component, Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc::UnboundedSender, oneshot};

/// How long one synchronous run of plugin code may take, and how long its main
/// module may take to load and start.
const BUDGET: Duration = Duration::from_secs(1);
const START_BUDGET: Duration = Duration::from_secs(5);
/// How often `frame` handlers run.
const FRAME: Duration = Duration::from_micros(33_333);
const MEMORY: usize = 64 << 20;

/// What the plugin's thread is asked to do.
pub(super) enum Message {
    /// Runs a handler and answers with what it returned or resolved to.
    Call {
        handler: Handler,
        input: Vec<Value>,
        reply: Reply,
    },
    /// Shows `args` to everything subscribed to `name`.
    Event { name: String, args: Vec<Value> },
    /// Settles the [promise](promise) numbered `id`.
    Settled { id: u32, result: Result<Value> },
    /// The plugin was turned off or replaced.
    Stop,
}

type Reply = oneshot::Sender<Result<Value>>;

/// A function the plugin registered to answer calls.
pub(super) enum Handler {
    /// The tool of this name.
    Tool(String),
    /// What describes the front window.
    Perception,
    /// What decides whether a call to this MCP server may run.
    Guard(String),
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub confirm: bool,
    /// Whether the conversation may use it, or only the work.
    pub dialogue: bool,
}

/// What `start` registered.
pub(super) struct Started {
    pub tools: Vec<Tool>,
    pub interprets: bool,
}

pub(super) struct Setup {
    pub id: String,
    pub dir: PathBuf,
    pub main: PathBuf,
    /// The motions the plugin ships, by name.
    pub own_motions: BTreeMap<String, PathBuf>,
    /// Those of this desktop.
    pub motions: Arc<Catalog>,
    pub effects: UnboundedSender<Effect>,
    /// Where the script's calls to its own MCP servers go.
    pub calls: UnboundedSender<ServerCall>,
    /// Whether a card or the settings window is waiting for the user.
    pub awaiting: super::Awaited,
}

/// One `ene.mcp.call`, whose answer settles the promise numbered `id`.
pub(super) struct ServerCall {
    pub id: u32,
    pub server: String,
    pub tool: String,
    pub arguments: Value,
}

/// Starts the plugin's thread and waits until its `start` has run.
pub(super) async fn spawn(setup: Setup) -> Result<(Sender<Message>, Started)> {
    let (inbox, messages) = std::sync::mpsc::channel();
    let (ready, started) = oneshot::channel();
    std::thread::Builder::new()
        .name(format!("plugin-{}", setup.id))
        .spawn(move || run(&setup, &messages, ready))?;
    let started = started
        .await
        .context("the plugin stopped while starting")??;
    Ok((inbox, started))
}

/// Shows what this plugin asks for on the desktop.
#[derive(Clone)]
struct Stage {
    plugin: String,
    effects: UnboundedSender<Effect>,
}

impl Stage {
    fn new(setup: &Setup) -> Self {
        Self {
            plugin: setup.id.clone(),
            effects: setup.effects.clone(),
        }
    }

    /// Asks this of one character, or of every character here.
    fn ask(&self, character: Option<String>, act: Act) {
        let _closed = self.effects.send(Effect {
            plugin: self.plugin.clone(),
            character,
            act,
        });
    }

    fn cue(&self, character: Option<String>, cue: Cue) {
        self.ask(character, Act::Cue(cue));
    }
}

/// A function of the plugin, kept until it is called.
type Saved = Persistent<Function<'static>>;

/// Everything the plugin registered or waits for.
#[derive(Default)]
struct State {
    /// The latest number given to a subscription, timer, promise or object.
    last_id: u32,
    /// Set once `start` has run, after which no tool can be added.
    started: bool,
    tools: Vec<(Tool, Saved)>,
    interpreter: Option<Saved>,
    /// The `ene.mcp.guard` handler of each MCP server.
    guards: HashMap<String, Saved>,
    /// Event handlers by event name, each with the id that unsubscribes it.
    handlers: HashMap<String, Vec<(u32, Saved)>>,
    timers: BTreeMap<(Instant, u32), Saved>,
    /// When `frame` handlers last ran.
    last_frame: Option<Instant>,
    /// What resolves and what rejects each promise settled from outside.
    promises: HashMap<u32, (Saved, Saved)>,
    /// The calls whose handler returned a promise that is still open.
    pending: Vec<(Persistent<Promise<'static>>, Reply)>,
    /// What this plugin shows in the scene, with the character it belongs to.
    scene: HashMap<String, (Option<String>, Attachment)>,
}

type Shared = Rc<RefCell<State>>;

impl State {
    fn next_id(&mut self) -> u32 {
        self.last_id = self.last_id.wrapping_add(1);
        self.last_id
    }

    fn handler(&self, handler: &Handler) -> Option<Saved> {
        match handler {
            Handler::Tool(name) => self
                .tools
                .iter()
                .find(|(tool, _)| tool.name == *name)
                .map(|(_, run)| run.clone()),
            Handler::Perception => self.interpreter.clone(),
            Handler::Guard(server) => self.guards.get(server).cloned(),
        }
    }

    /// When the next timer or frame is due.
    fn wake(&self) -> Option<Instant> {
        let timer = self.timers.keys().next().map(|(at, _)| *at);
        let frame = self.handlers.contains_key("frame").then(|| {
            self.last_frame
                .map_or_else(Instant::now, |last| last + FRAME)
        });
        timer.into_iter().chain(frame).min()
    }
}

/// When the JavaScript that is running must have returned.
#[derive(Clone)]
struct Deadline(Rc<Cell<Instant>>);

impl Deadline {
    fn new() -> Self {
        Self(Rc::new(Cell::new(Instant::now())))
    }

    fn allow(&self, budget: Duration) {
        self.0.set(Instant::now() + budget);
    }

    fn passed(&self) -> bool {
        Instant::now() > self.0.get()
    }
}

fn run(setup: &Setup, messages: &Receiver<Message>, ready: oneshot::Sender<Result<Started>>) {
    let deadline = Deadline::new();
    let (runtime, context, state) = match prepare(setup, &deadline) {
        Ok(prepared) => prepared,
        Err(error) => {
            let _closed = ready.send(Err(error));
            return;
        }
    };
    let started = {
        let state = state.borrow();
        Started {
            tools: state.tools.iter().map(|(tool, _)| tool.clone()).collect(),
            interprets: state.interpreter.is_some(),
        }
    };
    if ready.send(Ok(started)).is_ok() {
        serve(&context, &state, &deadline, messages, &setup.id);
    }
    // A stopped plugin takes its scene objects with it.
    let stage = Stage::new(setup);
    for (id, (character, _)) in state.borrow_mut().scene.drain() {
        stage.cue(character, Cue::Detach { id });
    }
    // Persistent handles must go before the runtime that owns them.
    context.with(|_| drop(state.take()));
    drop(context);
    runtime.run_gc();
}

fn prepare(setup: &Setup, deadline: &Deadline) -> Result<(Runtime, Context, Shared)> {
    let runtime = Runtime::new()?;
    runtime.set_memory_limit(MEMORY);
    runtime.set_max_stack_size(1 << 20);
    let budget = deadline.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || budget.passed())));
    let dir = dunce::canonicalize(&setup.dir)?;
    runtime.set_loader(Folder(dir.clone()), Folder(dir));
    let context = Context::full(&runtime)?;
    let state = Shared::default();
    context.with(|ctx| -> Result<()> {
        deadline.allow(START_BUDGET);
        let ene = or_error(&ctx, api::install(&ctx, &state, setup))?;
        let main = dunce::canonicalize(&setup.main)?;
        let source = std::fs::read(&main)?;
        let module = Module::declare(ctx.clone(), main.to_string_lossy().as_ref(), source)
            .and_then(Module::eval);
        let (module, evaluated) = or_error(&ctx, module)?;
        or_error(&ctx, evaluated.finish::<()>())?;
        let start: Function = module
            .get("start")
            .catch(&ctx)
            .map_err(|_| anyhow!("main module must export start(ene)"))?;
        let value: JsValue = or_error(&ctx, start.call((ene,)))?;
        if let Some(promise) = value.as_promise() {
            or_error(&ctx, promise.finish::<()>())?;
        }
        state.borrow_mut().started = true;
        Ok(())
    })?;
    Ok((runtime, context, state))
}

fn serve(
    context: &Context,
    state: &Shared,
    deadline: &Deadline,
    messages: &Receiver<Message>,
    plugin: &str,
) {
    loop {
        let wake = state.borrow().wake();
        let received = match wake {
            Some(at) => messages.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => messages.recv().map_err(RecvTimeoutError::from),
        };
        let message = match received {
            Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
        };
        context.with(|ctx| {
            deadline.allow(BUDGET);
            if let Some(message) = message {
                handle(&ctx, state, message, plugin);
            }
            fire_timers(&ctx, state, deadline, plugin);
            deadline.allow(BUDGET);
            fire_frame(&ctx, state, plugin);
            deadline.allow(BUDGET);
            if let Err(error) = ctx.drain_jobs() {
                tracing::warn!(plugin, %error, "plugin job failed");
            }
            answer(&ctx, state);
        });
    }
}

fn handle(ctx: &Ctx<'_>, state: &Shared, message: Message, plugin: &str) {
    match message {
        Message::Call {
            handler,
            input,
            reply,
        } => call(ctx, state, &handler, &input, reply),
        Message::Event { name, args } => dispatch(ctx, state, &name, &args, plugin),
        Message::Settled { id, result } => settle(ctx, state, id, result, plugin),
        Message::Stop => {}
    }
}

fn call(ctx: &Ctx<'_>, state: &Shared, handler: &Handler, input: &[Value], reply: Reply) {
    let guards = matches!(handler, Handler::Guard(_));
    let Some(function) = state.borrow().handler(handler) else {
        let _closed = reply.send(if guards {
            Ok(Value::Null) // nothing objects
        } else {
            Err(anyhow!("the plugin no longer offers this"))
        });
        return;
    };
    let convert = if guards { frozen } else { to_js };
    let input = input.iter().map(|value| convert(ctx, value));
    let called = or_error(ctx, invoke(ctx, function, input));
    let answer = match called {
        Ok(value) => match value.as_promise() {
            Some(promise) => {
                let promise = Persistent::save(ctx, promise.clone());
                state.borrow_mut().pending.push((promise, reply));
                return;
            }
            None => from_js(ctx, value),
        },
        Err(error) => Err(error),
    };
    let _closed = reply.send(answer);
}

/// Answers the calls whose promises have settled.
fn answer(ctx: &Ctx<'_>, state: &Shared) {
    let pending = std::mem::take(&mut state.borrow_mut().pending);
    for (promise, reply) in pending {
        if reply.is_closed() {
            continue;
        }
        let settled = promise
            .clone()
            .restore(ctx)
            .map(|promise| promise.result::<JsValue>());
        let result = match settled {
            Ok(None) => {
                state.borrow_mut().pending.push((promise, reply));
                continue;
            }
            Ok(Some(result)) => result,
            Err(error) => Err(error),
        };
        let _closed = reply.send(or_error(ctx, result).and_then(|value| from_js(ctx, value)));
    }
}

/// Runs every handler of an event. One that fails does not stop the others.
fn dispatch(ctx: &Ctx<'_>, state: &Shared, name: &str, args: &[Value], plugin: &str) {
    let handlers: Vec<_> = state
        .borrow()
        .handlers
        .get(name)
        .into_iter()
        .flatten()
        .map(|(_, handler)| handler.clone())
        .collect();
    for handler in handlers {
        let args = args.iter().map(|arg| to_js(ctx, arg));
        if let Err(error) = invoke(ctx, handler, args).catch(ctx) {
            tracing::warn!(plugin, event = name, %error, "plugin event handler failed");
        }
    }
}

/// A promise that a [`Message::Settled`] with the returned number settles.
fn promise<'js>(ctx: &Ctx<'js>, state: &Shared) -> rquickjs::Result<(u32, Promise<'js>)> {
    let (promise, resolve, reject) = Promise::new(ctx)?;
    let settle = (
        Persistent::save(ctx, resolve),
        Persistent::save(ctx, reject),
    );
    let mut state = state.borrow_mut();
    let id = state.next_id();
    state.promises.insert(id, settle);
    Ok((id, promise))
}

fn settle(ctx: &Ctx<'_>, state: &Shared, id: u32, result: Result<Value>, plugin: &str) {
    let Some((resolve, reject)) = state.borrow_mut().promises.remove(&id) else {
        return;
    };
    let settled = match result {
        Ok(value) => invoke(ctx, resolve, [to_js(ctx, &value)]),
        Err(error) => {
            let error = Exception::from_message(ctx.clone(), &format!("{error:#}"));
            invoke(ctx, reject, [error.map(Exception::into_value)])
        }
    };
    if let Err(error) = settled.catch(ctx) {
        tracing::warn!(plugin, %error, "could not settle a promise");
    }
}

/// Runs `frame` handlers with the seconds since the last frame, once a frame
/// is due.
fn fire_frame(ctx: &Ctx<'_>, state: &Shared, plugin: &str) {
    let now = Instant::now();
    let last = {
        let mut state = state.borrow_mut();
        if !state.handlers.contains_key("frame") {
            state.last_frame = None;
            return;
        }
        if state.last_frame.is_some_and(|last| now < last + FRAME) {
            return;
        }
        state.last_frame.replace(now)
    };
    let dt = last.map_or(0., |last| (now - last).as_secs_f32().min(1.));
    dispatch(ctx, state, "frame", &[json!({ "dt": dt })], plugin);
}

fn fire_timers(ctx: &Ctx<'_>, state: &Shared, deadline: &Deadline, plugin: &str) {
    let due = |state: &Shared| {
        let mut state = state.borrow_mut();
        let first = state.timers.first_entry()?;
        (first.key().0 <= Instant::now()).then(|| first.remove())
    };
    while let Some(callback) = due(state) {
        deadline.allow(BUDGET);
        if let Err(error) = invoke(ctx, callback, []).catch(ctx) {
            tracing::warn!(plugin, %error, "plugin timer failed");
        }
    }
}

fn invoke<'js>(
    ctx: &Ctx<'js>,
    function: Saved,
    input: impl IntoIterator<Item = rquickjs::Result<JsValue<'js>>>,
) -> rquickjs::Result<JsValue<'js>> {
    let input: Vec<_> = input.into_iter().collect::<rquickjs::Result<_>>()?;
    let mut args = Args::new(ctx.clone(), input.len());
    args.push_args(input)?;
    function.restore(ctx)?.call_arg(args)
}

fn to_js<'js>(ctx: &Ctx<'js>, value: &Value) -> rquickjs::Result<JsValue<'js>> {
    ctx.json_parse(value.to_string())
}

/// Like [`to_js`], but nothing in the value can be changed. A guard that tried
/// to correct a call this way must fail instead of letting the call through as
/// it was.
fn frozen<'js>(ctx: &Ctx<'js>, value: &Value) -> rquickjs::Result<JsValue<'js>> {
    let parse: Function =
        ctx.eval("(text) => JSON.parse(text, (key, value) => Object.freeze(value))")?;
    parse.call((value.to_string(),))
}

fn from_js<'js>(ctx: &Ctx<'js>, value: JsValue<'js>) -> Result<Value> {
    // JSON has no text for `undefined`, or for a function.
    let Some(text) = or_error(ctx, ctx.json_stringify(value))? else {
        return Ok(Value::Null);
    };
    Ok(serde_json::from_str(&text.to_string()?)?)
}

/// What the script threw, as an error on this side.
fn or_error<T>(ctx: &Ctx<'_>, result: rquickjs::Result<T>) -> Result<T> {
    result.catch(ctx).map_err(|error| anyhow!("{error}"))
}

/// An error on this side, thrown into the script that asked for it.
fn or_throw<T>(ctx: &Ctx<'_>, result: Result<T>) -> rquickjs::Result<T> {
    result.map_err(|error| Exception::throw_message(ctx, &format!("{error:#}")))
}

/// Resolves `./` and `../` imports inside the plugin folder, and loads them.
struct Folder(PathBuf);

impl Resolver for Folder {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let refuse = || rquickjs::Error::new_resolving(base, name);
        if !name.starts_with("./") && !name.starts_with("../") {
            return Err(refuse());
        }
        let parent = Path::new(base).parent().unwrap_or(&self.0);
        let mut path = PathBuf::new();
        for part in parent.join(name).components() {
            match part {
                Component::ParentDir => {
                    path.pop();
                }
                Component::CurDir => {}
                part => path.push(part),
            }
        }
        if !path.starts_with(&self.0) {
            return Err(refuse());
        }
        Ok(path.to_string_lossy().into_owned())
    }
}

impl Loader for Folder {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js>> {
        let source = std::fs::read(name).map_err(|_| rquickjs::Error::new_loading(name))?;
        Module::declare(ctx.clone(), name, source)
    }
}
