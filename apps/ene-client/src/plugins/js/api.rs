//! The `ene` object a plugin's `start` receives, and the globals plugins
//! expect.

use super::{ServerCall, Setup, Shared, Stage, Tool, from_js, or_throw, promise, scene};
use crate::{overlay::Cue, plugins::Act};
use anyhow::{Context as _, Result, anyhow, ensure};
use ene_vrm_wgpu::Motion;
use rquickjs::{
    Coerced, Ctx, Function, Object, Persistent, Value as JsValue,
    function::{Func, Opt, Rest},
};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// The most one `ene.speak` may read aloud, in bytes.
const MAX_SPEECH: usize = 4096;
/// The longest a timer may wait, in milliseconds: a day.
const MAX_DELAY: f64 = 86_400_000.;

pub(super) fn install<'js>(
    ctx: &Ctx<'js>,
    state: &Shared,
    setup: &Setup,
) -> rquickjs::Result<Object<'js>> {
    console(ctx, &setup.id)?;
    timers(ctx, state)?;
    let ene = Object::new(ctx.clone())?;
    let plugin = Object::new(ctx.clone())?;
    plugin.set("id", setup.id.as_str())?;
    plugin.set("dir", setup.dir.to_string_lossy().as_ref())?;
    ene.set("plugin", plugin)?;
    let handlers = state.clone();
    ene.set(
        "on",
        Func::from(
            move |ctx: Ctx<'js>, event: String, handler: Function<'js>| {
                subscribe(&ctx, &handlers, event, handler)
            },
        ),
    )?;
    ene.set("tools", tools(ctx, state)?)?;
    ene.set("perception", perception(ctx, state)?)?;
    ene.set("avatar", avatar(ctx, setup)?)?;
    ene.set("speak", speak(ctx, setup)?)?;
    ene.set("scene", scene::api(ctx, state, setup)?)?;
    ene.set("mcp", mcp(ctx, state, setup)?)?;
    ene.set("desktop", desktop(ctx, setup)?)?;
    Ok(ene)
}

/// `console`: the desktop's log.
fn console(ctx: &Ctx<'_>, plugin: &str) -> rquickjs::Result<()> {
    let console = Object::new(ctx.clone())?;
    for level in ["log", "info", "warn", "error"] {
        let plugin = plugin.to_owned();
        let log = move |parts: Rest<Coerced<String>>| {
            let parts: Vec<String> = parts.0.into_iter().map(|part| part.0).collect();
            let text = parts.join(" ");
            match level {
                "warn" | "error" => tracing::warn!(plugin, "{text}"),
                _ => tracing::info!(plugin, "{text}"),
            }
        };
        console.set(level, Func::from(log))?;
    }
    ctx.globals().set("console", console)
}

/// `setTimeout(fn, milliseconds)` and `clearTimeout(id)`.
fn timers<'js>(ctx: &Ctx<'js>, state: &Shared) -> rquickjs::Result<()> {
    let timers = state.clone();
    ctx.globals().set(
        "setTimeout",
        Func::from(
            move |ctx: Ctx<'js>, callback: Function<'js>, delay: Opt<f64>| {
                let delay = delay.0.unwrap_or(0.).clamp(0., MAX_DELAY);
                let at = Instant::now() + Duration::from_secs_f64(delay / 1000.);
                let mut state = timers.borrow_mut();
                let id = state.next_id();
                let callback = Persistent::save(&ctx, callback);
                state.timers.insert((at, id), callback);
                id
            },
        ),
    )?;
    let timers = state.clone();
    ctx.globals().set(
        "clearTimeout",
        Func::from(move |id: Opt<u32>| {
            let mut state = timers.borrow_mut();
            state.timers.retain(|(_, timer), _| Some(*timer) != id.0);
        }),
    )
}

/// Adds `handler` for `event` and returns a function that removes it.
fn subscribe<'js>(
    ctx: &Ctx<'js>,
    state: &Shared,
    event: String,
    handler: Function<'js>,
) -> rquickjs::Result<Function<'js>> {
    let id = {
        let mut state = state.borrow_mut();
        let id = state.next_id();
        let handler = Persistent::save(ctx, handler);
        let handlers = state.handlers.entry(event.clone()).or_default();
        handlers.push((id, handler));
        id
    };
    let state = state.clone();
    Function::new(ctx.clone(), move || {
        let mut state = state.borrow_mut();
        if let Some(handlers) = state.handlers.get_mut(&event) {
            handlers.retain(|(other, _)| *other != id);
            if handlers.is_empty() {
                state.handlers.remove(&event);
            }
        }
    })
}

/// `ene.tools.register(tool)`: a tool a companion can use.
fn tools<'js>(ctx: &Ctx<'js>, state: &Shared) -> rquickjs::Result<Object<'js>> {
    let tools = Object::new(ctx.clone())?;
    let registry = state.clone();
    tools.set(
        "register",
        Func::from(move |ctx: Ctx<'js>, spec: Object<'js>| {
            let run: Function = spec.get("run")?;
            let tool = Tool {
                name: spec.get("name")?,
                description: spec
                    .get::<_, Option<String>>("description")?
                    .unwrap_or_default(),
                parameters: match spec.get::<_, Option<JsValue>>("parameters")? {
                    Some(schema) => or_throw(&ctx, from_js(&ctx, schema))?,
                    None => serde_json::json!({"type": "object"}),
                },
                confirm: spec.get::<_, Option<bool>>("confirm")?.unwrap_or(false),
                dialogue: spec.get::<_, Option<bool>>("dialogue")?.unwrap_or(true),
            };
            let mut state = registry.borrow_mut();
            let known = state.tools.iter().any(|(known, _)| known.name == tool.name);
            or_throw(&ctx, registrable(&tool.name, known, state.started))?;
            state.tools.push((tool, Persistent::save(&ctx, run)));
            rquickjs::Result::Ok(())
        }),
    )?;
    Ok(tools)
}

fn registrable(name: &str, known: bool, started: bool) -> Result<()> {
    ensure!(!started, "register tools inside start()");
    ensure!(!known, "this tool is already registered");
    ensure!(
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'),
        "tool names use lowercase letters, digits, - and _"
    );
    Ok(())
}

/// `ene.perception.interpret(fn)`: describes the front window.
fn perception<'js>(ctx: &Ctx<'js>, state: &Shared) -> rquickjs::Result<Object<'js>> {
    let perception = Object::new(ctx.clone())?;
    let state = state.clone();
    perception.set(
        "interpret",
        Func::from(move |ctx: Ctx<'js>, handler: Function<'js>| {
            state.borrow_mut().interpreter = Some(Persistent::save(&ctx, handler));
        }),
    )?;
    Ok(perception)
}

/// The character `{character}` names, or none for all of them.
fn character(options: Opt<Object<'_>>) -> rquickjs::Result<Option<String>> {
    options
        .0
        .map_or(Ok(None), |options| options.get("character"))
}

/// `ene.speak(text, {character})`: the host reads it aloud and keeps it out of
/// the conversation.
fn speak<'js>(ctx: &Ctx<'js>, setup: &Setup) -> rquickjs::Result<Function<'js>> {
    let stage = Stage::new(setup);
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, text: String, options: Opt<Object<'js>>| {
            if text.trim().is_empty() || text.len() > MAX_SPEECH {
                let refusal = anyhow!("speech must be 1 to {MAX_SPEECH} bytes");
                return or_throw(&ctx, Err(refusal));
            }
            stage.ask(character(options)?, Act::Speak(text));
            Ok(())
        },
    )
}

/// `ene.avatar`: each call names its character in `{character}`, or else moves
/// every character on this desktop.
fn avatar<'js>(ctx: &Ctx<'js>, setup: &Setup) -> rquickjs::Result<Object<'js>> {
    let avatar = Object::new(ctx.clone())?;
    let stage = Stage::new(setup);
    avatar.set(
        "expression",
        Func::from(move |name: Option<String>, options: Opt<Object<'js>>| {
            stage.cue(character(options)?, Cue::Expression(name));
            rquickjs::Result::Ok(())
        }),
    )?;
    let stage = Stage::new(setup);
    let (own, motions) = (setup.own_motions.clone(), setup.motions.clone());
    let motion = move |name: &str| {
        let own = own.get(name).map(|path| Motion {
            path: path.clone(),
            looping: false,
            resting: false,
        });
        own.or_else(|| motions.motion(name).cloned())
            .with_context(|| format!("unknown motion {name}"))
    };
    avatar.set(
        "motion",
        Func::from(
            move |ctx: Ctx<'js>, name: String, options: Opt<Object<'js>>| {
                let mut motion = or_throw(&ctx, motion(&name))?;
                let looping = options.0.as_ref().map(|options| options.get("loop"));
                motion.looping = looping.transpose()?.flatten().unwrap_or(false);
                stage.cue(character(options)?, Cue::Motion(motion));
                rquickjs::Result::Ok(())
            },
        ),
    )?;
    let stage = Stage::new(setup);
    avatar.set(
        "lookAt",
        Func::from(
            move |ctx: Ctx<'js>, gaze: Option<Object<'js>>, options: Opt<Object<'js>>| {
                let cue = match gaze {
                    Some(gaze) => {
                        or_throw(&ctx, Cue::look_at(gaze.get("yaw")?, gaze.get("pitch")?))?
                    }
                    None => Cue::LookAt(None),
                };
                stage.cue(character(options)?, cue);
                rquickjs::Result::Ok(())
            },
        ),
    )?;
    Ok(avatar)
}

/// What a companion's call to a server returned.
pub(in crate::plugins) const RESULT: &str = "result";

/// The `event` of one server among those of the others and of the desktop.
pub(in crate::plugins) fn mcp_event(server: &str, event: &str) -> String {
    format!("mcp:{event}:{server}")
}

/// `ene.mcp`, which speaks of the servers `plugin.json` names:
/// `call(server, tool, args)` resolves with what any of their tools answers,
/// `guard(server, fn)` decides whether a companion's call may run, and
/// `on(server, event, fn)` watches what those returned (`result`) or a
/// notification of the server's own, by its method.
fn mcp<'js>(ctx: &Ctx<'js>, state: &Shared, setup: &Setup) -> rquickjs::Result<Object<'js>> {
    let api = Object::new(ctx.clone())?;
    let (promises, calls) = (state.clone(), setup.calls.clone());
    api.set(
        "call",
        Func::from(
            move |ctx: Ctx<'js>, server: String, tool: String, arguments: Opt<JsValue<'js>>| {
                let arguments = arguments.0.map(|arguments| from_js(&ctx, arguments));
                let arguments = or_throw(&ctx, arguments.transpose())?.unwrap_or_default();
                let (id, promise) = promise(&ctx, &promises)?;
                let call = ServerCall {
                    id,
                    server,
                    tool,
                    arguments,
                };
                let sent = calls
                    .send(call)
                    .map_err(|_| anyhow!("the plugin has stopped"));
                or_throw(&ctx, sent)?;
                rquickjs::Result::Ok(promise)
            },
        ),
    )?;
    let guards = state.clone();
    api.set(
        "guard",
        Func::from(
            move |ctx: Ctx<'js>, server: String, handler: Function<'js>| {
                let handler = Persistent::save(&ctx, handler);
                guards.borrow_mut().guards.insert(server, handler);
            },
        ),
    )?;
    let handlers = state.clone();
    api.set(
        "on",
        Func::from(
            move |ctx: Ctx<'js>, server: String, event: String, handler: Function<'js>| {
                subscribe(&ctx, &handlers, mcp_event(&server, &event), handler)
            },
        ),
    )?;
    Ok(api)
}

/// `ene.desktop`: what a plugin may know about this desktop, so a guard can
/// refuse to operate on ene itself or while the user is being asked.
fn desktop<'js>(ctx: &Ctx<'js>, setup: &Setup) -> rquickjs::Result<Object<'js>> {
    let api = Object::new(ctx.clone())?;
    api.set("ownsProcess", Func::from(owns_process))?;
    let awaiting = setup.awaiting.clone();
    api.set("awaitingUser", Func::from(move || awaiting.get()))?;
    Ok(api)
}

/// Whether `pid` is this desktop or runs under it, as its host and the servers of
/// its plugins do.
fn owns_process(pid: u32) -> bool {
    let me = std::process::id();
    let started_by_me = || {
        let mut running = System::new().ok()?;
        let nothing_more = ProcessRefreshKind::nothing();
        running.refresh_processes_specifics(ProcessesToUpdate::All, true, nothing_more);
        let first = running.process(Pid::from_u32(pid));
        let mut line = std::iter::successors(first, |child| {
            let parent = running.process(child.parent()?)?;
            // A younger one has the number of a parent that is gone.
            (parent.start_time() <= child.start_time()).then_some(parent)
        });
        Some(line.any(|process| process.pid() == Pid::from_u32(me)))
    };
    // What cannot be told apart from ene is not to be touched either.
    pid == me || started_by_me().unwrap_or(true)
}
