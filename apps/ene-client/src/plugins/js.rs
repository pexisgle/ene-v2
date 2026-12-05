//! One plugin's JavaScript, on its own thread with its own QuickJS runtime.
//!
//! The thread waits for calls and timers, runs them, then drains the
//! promise jobs they queued. Every entry into JavaScript gets a time budget:
//! a script that overruns it is interrupted with an exception, so a runaway
//! loop stops the call, not the desktop.
use super::{Action, Effect, Motion};
use anyhow::{Context as _, Result, anyhow};
use rquickjs::{
    CatchResultExt as _, Context, Ctx, Exception, Function, Module, Object, Persistent, Promise,
    Runtime, Value,
    function::{Opt, Rest},
    loader::{Loader, Resolver},
    promise::PromiseState,
};
use serde::Serialize;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    path::{Component, Path, PathBuf},
    rc::Rc,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc::UnboundedSender, oneshot};

/// How long one synchronous run of plugin code may take.
const BUDGET: Duration = Duration::from_secs(1);
const MEMORY: usize = 64 << 20;

pub(super) enum Message {
    /// Runs a registered tool, or the perception interpreter when `tool` is
    /// `None`, and answers with what it returned or resolved to.
    Call {
        tool: Option<String>,
        input: Vec<serde_json::Value>,
        reply: oneshot::Sender<Result<serde_json::Value>>,
    },
    Event {
        name: String,
        data: serde_json::Value,
    },
    /// The native extension answered `ene.native.call` number `id`.
    NativeReply {
        id: u64,
        result: std::result::Result<serde_json::Value, String>,
    },
    /// The plugin was turned off or replaced.
    Stop,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub confirm: bool,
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
    pub motions: BTreeMap<String, PathBuf>,
    pub effects: UnboundedSender<Effect>,
    /// The command that starts the native extension, if this OS has one.
    pub native: Option<Vec<std::ffi::OsString>>,
}

/// Starts the plugin's thread and waits until its `start` has run.
pub(super) async fn spawn(setup: Setup) -> Result<(Sender<Message>, Started)> {
    let (inbox, messages) = std::sync::mpsc::channel();
    let (ready, started) = oneshot::channel();
    let native = setup
        .native
        .clone()
        .map(|command| super::native::bridge(command, inbox.clone()));
    std::thread::Builder::new()
        .name(format!("plugin-{}", setup.id))
        .spawn(move || run(&setup, native, &messages, ready))?;
    let started = started
        .await
        .context("the plugin stopped while starting")??;
    Ok((inbox, started))
}

#[derive(Default)]
struct State {
    handlers: HashMap<String, Vec<Persistent<Function<'static>>>>,
    tools: Vec<(Tool, Persistent<Function<'static>>)>,
    interpreter: Option<Persistent<Function<'static>>>,
    timers: BTreeMap<(Instant, u32), Persistent<Function<'static>>>,
    next_timer: u32,
    started: bool,
    native: Option<UnboundedSender<super::native::Request>>,
    native_calls: HashMap<u64, (Persistent<Function<'static>>, Persistent<Function<'static>>)>,
    next_native: u64,
    /// Scene objects this plugin shows, with the character they belong to.
    props: HashMap<String, (Option<String>, ene_vrm_wgpu::PropConfig)>,
    next_prop: u32,
    pending: Vec<(
        Persistent<Promise<'static>>,
        oneshot::Sender<Result<serde_json::Value>>,
    )>,
}

type Shared = Rc<RefCell<State>>;

fn run(
    setup: &Setup,
    native: Option<UnboundedSender<super::native::Request>>,
    messages: &Receiver<Message>,
    ready: oneshot::Sender<Result<Started>>,
) {
    let deadline = Rc::new(Cell::new(Instant::now()));
    let prepared = prepare(setup, native, &deadline);
    let (runtime, context, state) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            let _closed = ready.send(Err(error));
            return;
        }
    };
    let started = context.with(|_| {
        let state = state.borrow();
        Started {
            tools: state.tools.iter().map(|(tool, _)| tool.clone()).collect(),
            interprets: state.interpreter.is_some(),
        }
    });
    if ready.send(Ok(started)).is_ok() {
        serve(&context, &state, &deadline, messages, &setup.id);
    }
    // A stopped plugin takes its scene objects with it.
    for (id, (character, _)) in state.borrow_mut().props.drain() {
        let _closed = setup.effects.send(Effect {
            plugin: setup.id.clone(),
            character,
            action: Action::Prop { id, prop: None },
        });
    }
    // Persistent handles must go before the runtime that owns them.
    context.with(|_| drop(state.take()));
    drop(context);
    runtime.run_gc();
}

fn prepare(
    setup: &Setup,
    native: Option<UnboundedSender<super::native::Request>>,
    deadline: &Rc<Cell<Instant>>,
) -> Result<(Runtime, Context, Shared)> {
    let runtime = Runtime::new()?;
    runtime.set_memory_limit(MEMORY);
    runtime.set_max_stack_size(1 << 20);
    let budget = deadline.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() > budget.get())));
    let dir = dunce::canonicalize(&setup.dir)?;
    runtime.set_loader(Folder(dir.clone()), Folder(dir));
    let context = Context::full(&runtime)?;
    let state = Shared::default();
    state.borrow_mut().native = native;
    context.with(|ctx| -> Result<()> {
        deadline.set(Instant::now() + BUDGET * 5);
        let ene = install(&ctx, &state, setup).catch(&ctx).map_err(js_error)?;
        let main = dunce::canonicalize(&setup.main)?;
        let source = std::fs::read(&main)?;
        let (module, evaluated) =
            Module::declare(ctx.clone(), main.to_string_lossy().as_ref(), source)
                .and_then(Module::eval)
                .catch(&ctx)
                .map_err(js_error)?;
        evaluated.finish::<()>().catch(&ctx).map_err(js_error)?;
        let start: Function = module
            .get("start")
            .catch(&ctx)
            .map_err(|_| anyhow!("main module must export start(ene)"))?;
        let value: Value = start.call((ene,)).catch(&ctx).map_err(js_error)?;
        if let Some(promise) = value.as_promise() {
            promise.finish::<()>().catch(&ctx).map_err(js_error)?;
        }
        state.borrow_mut().started = true;
        Ok(())
    })?;
    Ok((runtime, context, state))
}

#[expect(clippy::needless_pass_by_value, reason = "used as a map_err callback")]
fn js_error(error: rquickjs::CaughtError<'_>) -> anyhow::Error {
    anyhow!("{error}")
}

fn serve(
    context: &Context,
    state: &Shared,
    deadline: &Rc<Cell<Instant>>,
    messages: &Receiver<Message>,
    id: &str,
) {
    loop {
        let next = state.borrow().timers.keys().next().map(|(at, _)| *at);
        let message = match next {
            Some(at) => messages.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => messages.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let message = match message {
            Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
        };
        context.with(|ctx| {
            deadline.set(Instant::now() + BUDGET);
            if let Some(message) = message {
                handle(&ctx, state, message);
            }
            fire_timers(&ctx, state, deadline, id);
            deadline.set(Instant::now() + BUDGET);
            if let Err(error) = ctx.drain_jobs() {
                tracing::warn!(plugin = id, %error, "plugin job failed");
            }
            settle(&ctx, state);
        });
    }
}

fn handle(ctx: &Ctx<'_>, state: &Shared, message: Message) {
    match message {
        Message::Stop => {}
        Message::NativeReply { id, result } => settle_native(ctx, state, id, result),
        Message::Event { name, data } => dispatch(ctx, state, &name, &data),
        Message::Call { tool, input, reply } => call(ctx, state, tool.as_deref(), &input, reply),
    }
}

fn settle_native(
    ctx: &Ctx<'_>,
    state: &Shared,
    id: u64,
    result: std::result::Result<serde_json::Value, String>,
) {
    let Some((resolve, reject)) = state.borrow_mut().native_calls.remove(&id) else {
        return;
    };
    let settled = match result {
        Ok(value) => resolve
            .restore(ctx)
            .and_then(|resolve| resolve.call::<_, ()>((to_js(ctx, &value)?,))),
        Err(message) => reject.restore(ctx).and_then(|reject| {
            reject.call::<_, ()>((Exception::from_message(ctx.clone(), &message)?,))
        }),
    };
    if let Err(error) = settled.catch(ctx) {
        tracing::warn!(%error, "could not settle a native call");
    }
}

fn dispatch(ctx: &Ctx<'_>, state: &Shared, name: &str, data: &serde_json::Value) {
    let handlers: Vec<_> = state
        .borrow()
        .handlers
        .get(name)
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    for handler in handlers {
        let called = handler
            .restore(ctx)
            .and_then(|handler| handler.call::<_, Value>((to_js(ctx, data)?,)))
            .catch(ctx);
        if let Err(error) = called {
            tracing::warn!(event = name, %error, "plugin event handler failed");
        }
    }
}

fn call(
    ctx: &Ctx<'_>,
    state: &Shared,
    tool: Option<&str>,
    input: &[serde_json::Value],
    reply: oneshot::Sender<Result<serde_json::Value>>,
) {
    let function = {
        let state = state.borrow();
        match tool {
            Some(name) => state
                .tools
                .iter()
                .find(|(tool, _)| tool.name == name)
                .map(|(_, run)| run.clone()),
            None => state.interpreter.clone(),
        }
    };
    let Some(function) = function else {
        let _closed = reply.send(Err(anyhow!("the plugin no longer offers this")));
        return;
    };
    let called = (|| {
        let args = input
            .iter()
            .map(|value| to_js(ctx, value))
            .collect::<rquickjs::Result<Vec<_>>>()?;
        let mut call = rquickjs::function::Args::new(ctx.clone(), args.len());
        call.push_args(args)?;
        function.restore(ctx)?.call_arg::<Value>(call)
    })()
    .catch(ctx);
    match called {
        Ok(value) => match value.as_promise() {
            Some(promise) => state
                .borrow_mut()
                .pending
                .push((Persistent::save(ctx, promise.clone()), reply)),
            None => {
                let _closed = reply.send(from_js(ctx, value));
            }
        },
        Err(error) => {
            let _closed = reply.send(Err(anyhow!("{error}")));
        }
    }
}

/// Answers the calls whose promises have settled.
fn settle(ctx: &Ctx<'_>, state: &Shared) {
    let pending = std::mem::take(&mut state.borrow_mut().pending);
    for (promise, reply) in pending {
        if reply.is_closed() {
            continue;
        }
        let Ok(restored) = promise.clone().restore(ctx) else {
            continue;
        };
        let answer = match restored.state() {
            PromiseState::Pending => {
                state.borrow_mut().pending.push((promise, reply));
                continue;
            }
            PromiseState::Resolved => restored
                .result::<Value>()
                .context("promise settled without a value")
                .and_then(|value| from_js(ctx, value?)),
            PromiseState::Rejected => match restored.result::<Value>() {
                Some(Err(error)) => Err(anyhow!("{}", error_text(ctx, error))),
                _ => Err(anyhow!("the plugin rejected the call")),
            },
        };
        let _closed = reply.send(answer);
    }
}

fn error_text(ctx: &Ctx<'_>, error: rquickjs::Error) -> String {
    match error {
        rquickjs::Error::Exception => {
            let thrown = ctx.catch();
            thrown
                .as_exception()
                .and_then(Exception::message)
                .or_else(|| thrown.as_string().and_then(|text| text.to_string().ok()))
                .unwrap_or_else(|| "the plugin threw".into())
        }
        error => error.to_string(),
    }
}

fn fire_timers(ctx: &Ctx<'_>, state: &Shared, deadline: &Rc<Cell<Instant>>, id: &str) {
    loop {
        let due = {
            let mut state = state.borrow_mut();
            match state.timers.first_key_value() {
                Some(((at, _), _)) if *at <= Instant::now() => state.timers.pop_first(),
                _ => None,
            }
        };
        let Some((_, callback)) = due else { return };
        deadline.set(Instant::now() + BUDGET);
        let called = callback
            .restore(ctx)
            .and_then(|callback| callback.call::<_, Value>(()))
            .catch(ctx);
        if let Err(error) = called {
            tracing::warn!(plugin = id, %error, "plugin timer failed");
        }
    }
}

fn to_js<'js>(ctx: &Ctx<'js>, value: &serde_json::Value) -> rquickjs::Result<Value<'js>> {
    ctx.json_parse(value.to_string())
}

fn from_js<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<serde_json::Value> {
    if value.is_undefined() {
        return Ok(serde_json::Value::Null);
    }
    let text = ctx
        .json_stringify(value)
        .map_err(|error| anyhow!("{}", error_text(ctx, error)))?
        .map(|text| text.to_string())
        .transpose()?;
    Ok(text.map_or(Ok(serde_json::Value::Null), |text| {
        serde_json::from_str(&text)
    })?)
}

/// Builds the `ene` object and the globals plugins expect.
fn install<'js>(ctx: &Ctx<'js>, state: &Shared, setup: &Setup) -> rquickjs::Result<Object<'js>> {
    let globals = ctx.globals();
    let console = Object::new(ctx.clone())?;
    for level in ["log", "info", "warn", "error"] {
        let id = setup.id.clone();
        console.set(
            level,
            Function::new(
                ctx.clone(),
                move |parts: Rest<rquickjs::Coerced<String>>| {
                    let text = parts
                        .0
                        .into_iter()
                        .map(|part| part.0)
                        .collect::<Vec<_>>()
                        .join(" ");
                    match level {
                        "warn" | "error" => tracing::warn!(plugin = id, "{text}"),
                        _ => tracing::info!(plugin = id, "{text}"),
                    }
                },
            )?,
        )?;
    }
    globals.set("console", console)?;
    let timers = state.clone();
    globals.set(
        "setTimeout",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, callback: Function<'js>, delay: Opt<f64>| {
                let delay =
                    Duration::from_secs_f64(delay.0.unwrap_or(0.).clamp(0., 86_400.) / 1000.);
                let mut state = timers.borrow_mut();
                state.next_timer = state.next_timer.wrapping_add(1);
                let id = state.next_timer;
                state.timers.insert(
                    (Instant::now() + delay, id),
                    Persistent::save(&ctx, callback),
                );
                id
            },
        )?,
    )?;
    let timers = state.clone();
    globals.set(
        "clearTimeout",
        Function::new(ctx.clone(), move |id: Opt<u32>| {
            if let Some(id) = id.0 {
                timers
                    .borrow_mut()
                    .timers
                    .retain(|(_, timer), _| *timer != id);
            }
        })?,
    )?;

    let ene = Object::new(ctx.clone())?;
    let plugin = Object::new(ctx.clone())?;
    plugin.set("id", setup.id.clone())?;
    plugin.set("dir", setup.dir.to_string_lossy().into_owned())?;
    ene.set("plugin", plugin)?;

    let handlers = state.clone();
    ene.set(
        "on",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, event: String, handler: Function<'js>| {
                handlers
                    .borrow_mut()
                    .handlers
                    .entry(event)
                    .or_default()
                    .push(Persistent::save(&ctx, handler));
            },
        )?,
    )?;

    let tools = Object::new(ctx.clone())?;
    let registry = state.clone();
    tools.set(
        "register",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, spec: Object<'js>| {
            register(&ctx, &registry, &spec)
        })?,
    )?;
    ene.set("tools", tools)?;

    let perception = Object::new(ctx.clone())?;
    let interpreter = state.clone();
    perception.set(
        "interpret",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, handler: Function<'js>| {
            interpreter.borrow_mut().interpreter = Some(Persistent::save(&ctx, handler));
        })?,
    )?;
    ene.set("perception", perception)?;

    ene.set("avatar", avatar(ctx, setup)?)?;
    ene.set("speak", speak(ctx, setup)?)?;
    ene.set("scene", scene(ctx, state, setup)?)?;
    if state.borrow().native.is_some() {
        ene.set("native", native(ctx, state)?)?;
    }
    Ok(ene)
}

fn register<'js>(ctx: &Ctx<'js>, state: &Shared, spec: &Object<'js>) -> rquickjs::Result<()> {
    if state.borrow().started {
        return Err(Exception::throw_message(
            ctx,
            "register tools inside start()",
        ));
    }
    let name: String = spec.get("name")?;
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(Exception::throw_message(
            ctx,
            "tool names use lowercase letters, digits, - and _",
        ));
    }
    let run: Function = spec.get("run")?;
    let parameters: Option<Value> = spec.get("parameters")?;
    let parameters = match parameters {
        Some(value) => from_js(ctx, value)
            .map_err(|error| Exception::throw_message(ctx, &error.to_string()))?,
        None => serde_json::json!({"type": "object"}),
    };
    let tool = Tool {
        name,
        description: spec
            .get::<_, Option<String>>("description")?
            .unwrap_or_default(),
        parameters,
        confirm: spec.get::<_, Option<bool>>("confirm")?.unwrap_or(false),
    };
    let mut state = state.borrow_mut();
    if state.tools.iter().any(|(known, _)| known.name == tool.name) {
        return Err(Exception::throw_message(
            ctx,
            "this tool is already registered",
        ));
    }
    state.tools.push((tool, Persistent::save(ctx, run)));
    Ok(())
}

/// `ene.avatar`: each call names its character in `{character}`, or else
/// moves every character on this desktop.
/// `ene.speak(text, {character})`: the host reads it aloud and keeps it out
/// of the conversation.
fn speak<'js>(ctx: &Ctx<'js>, setup: &Setup) -> rquickjs::Result<Function<'js>> {
    let (effects, plugin) = (setup.effects.clone(), setup.id.clone());
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, text: String, options: Opt<Object<'js>>| -> rquickjs::Result<()> {
            if text.trim().is_empty() || text.len() > 4096 {
                return Err(Exception::throw_message(
                    &ctx,
                    "speech must be 1 to 4096 bytes",
                ));
            }
            let character = options
                .0
                .map_or(Ok(None), |options| options.get("character"))?;
            let _closed = effects.send(Effect {
                plugin: plugin.clone(),
                character,
                action: Action::Speak(text),
            });
            Ok(())
        },
    )
}

fn avatar<'js>(ctx: &Ctx<'js>, setup: &Setup) -> rquickjs::Result<Object<'js>> {
    fn target(options: Opt<Object<'_>>) -> rquickjs::Result<Option<String>> {
        options
            .0
            .map_or(Ok(None), |options| options.get("character"))
    }
    let avatar = Object::new(ctx.clone())?;
    let send = |effects: &UnboundedSender<Effect>, plugin: &str, character, action| {
        let _closed = effects.send(Effect {
            plugin: plugin.to_owned(),
            character,
            action,
        });
    };
    let (effects, plugin) = (setup.effects.clone(), setup.id.clone());
    avatar.set(
        "expression",
        Function::new(
            ctx.clone(),
            move |name: Option<String>, options: Opt<Object<'js>>| -> rquickjs::Result<()> {
                send(
                    &effects,
                    &plugin,
                    target(options)?,
                    Action::Expression(name),
                );
                Ok(())
            },
        )?,
    )?;
    let (effects, plugin, motions) = (
        setup.effects.clone(),
        setup.id.clone(),
        setup.motions.clone(),
    );
    avatar.set(
        "motion",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String, options: Opt<Object<'js>>| -> rquickjs::Result<()> {
                let motion = match motions.get(&name) {
                    Some(path) => Motion::File(path.clone()),
                    None if !name.is_empty()
                        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
                    {
                        Motion::Preset(name)
                    }
                    None => return Err(Exception::throw_message(&ctx, "unknown motion")),
                };
                let looping = options
                    .0
                    .as_ref()
                    .map_or(Ok(None), |options| options.get::<_, Option<bool>>("loop"))?
                    .unwrap_or(false);
                send(
                    &effects,
                    &plugin,
                    target(options)?,
                    Action::Motion(motion, looping),
                );
                Ok(())
            },
        )?,
    )?;
    let (effects, plugin) = (setup.effects.clone(), setup.id.clone());
    avatar.set(
        "lookAt",
        Function::new(
            ctx.clone(),
            move |gaze: Option<Object<'js>>, options: Opt<Object<'js>>| -> rquickjs::Result<()> {
                let (yaw, pitch) = match gaze {
                    Some(gaze) => (gaze.get("yaw")?, gaze.get("pitch")?),
                    None => (None, None),
                };
                send(
                    &effects,
                    &plugin,
                    target(options)?,
                    Action::LookAt { yaw, pitch },
                );
                Ok(())
            },
        )?,
    )?;
    Ok(avatar)
}

/// Reads `bone`, `offset`, `rotation` and `scale` from scene options.
fn place(
    options: Option<&Object<'_>>,
    prop: &mut ene_vrm_wgpu::PropConfig,
) -> rquickjs::Result<()> {
    let Some(options) = options else {
        return Ok(());
    };
    if let Some(bone) = options.get::<_, Option<String>>("bone")? {
        prop.bone = Some(bone).filter(|bone| bone != "root");
    }
    let vector = |key: &str| -> rquickjs::Result<Option<[f32; 3]>> {
        let Some(values) = options.get::<_, Option<Vec<f32>>>(key)? else {
            return Ok(None);
        };
        <[f32; 3]>::try_from(values)
            .map(Some)
            .map_err(|_| Exception::throw_message(&options.ctx().clone(), "expected [x, y, z]"))
    };
    if let Some(offset) = vector("offset")? {
        prop.offset = offset;
    }
    if let Some(rotation) = vector("rotation")? {
        prop.rotation = rotation;
    }
    if let Some(scale) = options.get::<_, Option<f32>>("scale")? {
        prop.scale = scale;
    }
    Ok(())
}

/// `ene.scene`: glTF objects attached to a character's bones. `add` returns
/// an id that `set` moves and `remove` takes away.
fn scene<'js>(ctx: &Ctx<'js>, state: &Shared, setup: &Setup) -> rquickjs::Result<Object<'js>> {
    let scene = Object::new(ctx.clone())?;
    let show = {
        let (effects, plugin) = (setup.effects.clone(), setup.id.clone());
        move |id: &str, character: Option<String>, prop: Option<ene_vrm_wgpu::PropConfig>| {
            let _closed = effects.send(Effect {
                plugin: plugin.clone(),
                character,
                action: Action::Prop {
                    id: id.to_owned(),
                    prop,
                },
            });
        }
    };
    let (props, dir, plugin, send) = (
        state.clone(),
        setup.dir.clone(),
        setup.id.clone(),
        show.clone(),
    );
    scene.set(
        "add",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  model: String,
                  options: Opt<Object<'js>>|
                  -> rquickjs::Result<String> {
                let path = super::manifest::inside(&dir, &model)
                    .ok()
                    .filter(|path| path.is_file())
                    .ok_or_else(|| {
                        Exception::throw_message(&ctx, "the model is not in the plugin folder")
                    })?;
                let mut prop = ene_vrm_wgpu::PropConfig {
                    model: path.to_string_lossy().into_owned(),
                    bone: None,
                    offset: [0.; 3],
                    rotation: [0.; 3],
                    scale: 1.,
                };
                place(options.0.as_ref(), &mut prop)?;
                if !prop.valid() {
                    return Err(Exception::throw_message(&ctx, "invalid placement"));
                }
                let character = options
                    .0
                    .as_ref()
                    .map_or(Ok(None), |options| options.get("character"))?;
                let mut state = props.borrow_mut();
                state.next_prop += 1;
                let id = format!("{plugin}/{}", state.next_prop);
                send(&id, character.clone(), Some(prop.clone()));
                state.props.insert(id.clone(), (character, prop));
                Ok(id)
            },
        )?,
    )?;
    let (props, send) = (state.clone(), show.clone());
    scene.set(
        "set",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, id: String, options: Object<'js>| -> rquickjs::Result<()> {
                let mut state = props.borrow_mut();
                let Some((character, prop)) = state.props.get_mut(&id) else {
                    return Err(Exception::throw_message(&ctx, "unknown scene object"));
                };
                let mut moved = prop.clone();
                place(Some(&options), &mut moved)?;
                if !moved.valid() {
                    return Err(Exception::throw_message(&ctx, "invalid placement"));
                }
                *prop = moved;
                send(&id, character.clone(), Some(prop.clone()));
                Ok(())
            },
        )?,
    )?;
    let props = state.clone();
    scene.set(
        "remove",
        Function::new(ctx.clone(), move |id: String| {
            if let Some((character, _)) = props.borrow_mut().props.remove(&id) {
                show(&id, character, None);
            }
        })?,
    )?;
    Ok(scene)
}

/// `ene.native`: `call(name, args)` resolves with the extension's answer and
/// `on(event, fn)` receives what it emits.
fn native<'js>(ctx: &Ctx<'js>, state: &Shared) -> rquickjs::Result<Object<'js>> {
    let native = Object::new(ctx.clone())?;
    let calls = state.clone();
    native.set(
        "call",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  name: String,
                  args: Opt<Value<'js>>|
                  -> rquickjs::Result<Promise<'js>> {
                let args = match args.0 {
                    Some(value) => from_js(&ctx, value)
                        .map_err(|error| Exception::throw_message(&ctx, &error.to_string()))?,
                    None => serde_json::Value::Null,
                };
                let (promise, resolve, reject) = Promise::new(&ctx)?;
                let mut state = calls.borrow_mut();
                state.next_native += 1;
                let id = state.next_native;
                let sent = state.native.as_ref().is_some_and(|native| {
                    native
                        .send(super::native::Request { id, name, args })
                        .is_ok()
                });
                if sent {
                    state.native_calls.insert(
                        id,
                        (
                            Persistent::save(&ctx, resolve),
                            Persistent::save(&ctx, reject),
                        ),
                    );
                } else {
                    drop(state);
                    reject.call::<_, ()>((Exception::from_message(
                        ctx.clone(),
                        "the native extension is unavailable",
                    )?,))?;
                }
                Ok(promise)
            },
        )?,
    )?;
    let handlers = state.clone();
    native.set(
        "on",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, event: String, handler: Function<'js>| {
                handlers
                    .borrow_mut()
                    .handlers
                    .entry(format!("native:{event}"))
                    .or_default()
                    .push(Persistent::save(&ctx, handler));
            },
        )?,
    )?;
    Ok(native)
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
