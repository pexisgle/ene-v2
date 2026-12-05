//! `ene.scene`: glTF objects and particle emitters on a character's bones.
//! `add` and `emit` return an id that `set` changes and `remove` takes away.
use super::{Action, Effect, Setup, Shared, from_js};
use ene_vrm_wgpu::{EmitterConfig, PropConfig};
use rquickjs::{Ctx, Exception, Function, Object as JsObject, function::Opt};
use serde::Deserialize;
use std::path::Path;

/// Something a plugin shows in the scene.
#[derive(Clone, Debug)]
pub(super) enum Object {
    Prop(PropConfig),
    Emitter(EmitterConfig),
}

impl Object {
    /// The action that shows this object, moving there over `duration` seconds.
    fn action(&self, id: String, duration: f32) -> Action {
        match self {
            Self::Prop(prop) => Action::Prop {
                id,
                prop: Some(prop.clone()),
                duration,
            },
            Self::Emitter(emitter) => Action::Emitter {
                id,
                emitter: Some(emitter.clone()),
            },
        }
    }

    /// The action that takes this object away.
    pub(super) fn removal(&self, id: String) -> Action {
        match self {
            Self::Prop(_) => Action::Prop {
                id,
                prop: None,
                duration: 0.,
            },
            Self::Emitter(_) => Action::Emitter { id, emitter: None },
        }
    }
}

/// Options for `add`, `emit` and `set`. Each field left out keeps its value.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    character: Option<String>,
    bone: Option<String>,
    offset: Option<[f32; 3]>,
    rotation: Option<[f32; 3]>,
    scale: Option<f32>,
    spin: Option<[f32; 3]>,
    /// Seconds a `set` takes to move an object to its new place.
    duration: Option<f32>,
    rate: Option<f32>,
    burst: Option<u32>,
    lifetime: Option<f32>,
    speed: Option<f32>,
    direction: Option<[f32; 3]>,
    spread: Option<f32>,
    gravity: Option<[f32; 3]>,
    size: Option<Ramp<f32>>,
    color: Option<Ramp<[f32; 4]>>,
    shader: Option<String>,
}

/// One value for a particle's whole life, or `[birth, death]`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Ramp<T> {
    Fixed(T),
    Change([T; 2]),
}

impl<T: Copy> Ramp<T> {
    fn ends(self) -> [T; 2] {
        match self {
            Self::Fixed(value) => [value; 2],
            Self::Change(ends) => ends,
        }
    }
}

fn read<'js>(ctx: &Ctx<'js>, options: Option<JsObject<'js>>) -> rquickjs::Result<Options> {
    let Some(options) = options else {
        return Ok(Options::default());
    };
    let json = from_js(ctx, options.into_value())
        .and_then(|json| Ok(serde_json::from_value(json)?))
        .map_err(|error| {
            Exception::throw_message(ctx, &format!("invalid scene options: {error}"))
        })?;
    Ok(json)
}

fn throw(ctx: &Ctx<'_>, message: &str) -> rquickjs::Error {
    Exception::throw_message(ctx, message)
}

/// A file inside the plugin folder, as an absolute path.
fn file(ctx: &Ctx<'_>, dir: &Path, name: &str) -> rquickjs::Result<std::path::PathBuf> {
    crate::plugins::manifest::inside(dir, name)
        .ok()
        .filter(|path| path.is_file())
        .ok_or_else(|| throw(ctx, &format!("{name} is not in the plugin folder")))
}

impl Options {
    /// Applies the fields that are set to `object`.
    fn apply(self, ctx: &Ctx<'_>, dir: &Path, object: &mut Object) -> rquickjs::Result<()> {
        let bone = self
            .bone
            .map(|bone| Some(bone).filter(|bone| bone != "root"));
        match object {
            Object::Prop(prop) => {
                let particle_only = self.rate.is_some()
                    || self.burst.is_some()
                    || self.lifetime.is_some()
                    || self.speed.is_some()
                    || self.direction.is_some()
                    || self.spread.is_some()
                    || self.gravity.is_some()
                    || self.size.is_some()
                    || self.color.is_some()
                    || self.shader.is_some();
                if particle_only {
                    return Err(throw(ctx, "that option is for particles"));
                }
                set(&mut prop.bone, bone);
                set(&mut prop.offset, self.offset);
                set(&mut prop.rotation, self.rotation);
                set(&mut prop.scale, self.scale);
                set(&mut prop.spin, self.spin);
                if !prop.valid() {
                    return Err(throw(ctx, "invalid placement"));
                }
            }
            Object::Emitter(emitter) => {
                if self.rotation.is_some()
                    || self.scale.is_some()
                    || self.spin.is_some()
                    || self.duration.is_some()
                {
                    return Err(throw(ctx, "that option is for objects"));
                }
                set(&mut emitter.bone, bone);
                set(&mut emitter.offset, self.offset);
                set(&mut emitter.rate, self.rate);
                set(&mut emitter.burst, self.burst);
                set(&mut emitter.lifetime, self.lifetime);
                set(&mut emitter.speed, self.speed);
                set(&mut emitter.direction, self.direction);
                set(&mut emitter.spread, self.spread);
                set(&mut emitter.gravity, self.gravity);
                set(&mut emitter.size, self.size.map(Ramp::ends));
                set(&mut emitter.color, self.color.map(Ramp::ends));
                if let Some(name) = self.shader {
                    let source = std::fs::read_to_string(file(ctx, dir, &name)?)
                        .map_err(|error| throw(ctx, &error.to_string()))?;
                    ene_vrm_wgpu::gpu::check_shader(&source)
                        .map_err(|error| throw(ctx, &format!("{name}: {error}")))?;
                    emitter.shader = Some(source);
                }
                if !emitter.valid() {
                    return Err(throw(ctx, "invalid particle settings"));
                }
            }
        }
        Ok(())
    }
}

fn set<T>(field: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *field = value;
    }
}

pub(super) fn api<'js>(
    ctx: &Ctx<'js>,
    state: &Shared,
    setup: &Setup,
) -> rquickjs::Result<JsObject<'js>> {
    let scene = JsObject::new(ctx.clone())?;
    let show = {
        let (effects, plugin) = (setup.effects.clone(), setup.id.clone());
        move |character: Option<String>, action: Action| {
            let _closed = effects.send(Effect {
                plugin: plugin.clone(),
                character,
                action,
            });
        }
    };
    // Adds a new object built by `make` from the options.
    let create = {
        let (state, dir, plugin, show) = (
            state.clone(),
            setup.dir.clone(),
            setup.id.clone(),
            show.clone(),
        );
        move |ctx: &Ctx<'_>, mut object: Object, options: Options| -> rquickjs::Result<String> {
            if options.duration.is_some() {
                return Err(throw(ctx, "duration is for set"));
            }
            let character = options.character.clone();
            options.apply(ctx, &dir, &mut object)?;
            let mut state = state.borrow_mut();
            state.next_scene += 1;
            let id = format!("{plugin}/{}", state.next_scene);
            show(character.clone(), object.action(id.clone(), 0.));
            state.scene.insert(id.clone(), (character, object));
            Ok(id)
        }
    };
    let (add, dir) = (create.clone(), setup.dir.clone());
    scene.set(
        "add",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  model: String,
                  options: Opt<JsObject<'js>>|
                  -> rquickjs::Result<String> {
                let prop = PropConfig {
                    model: file(&ctx, &dir, &model)?.to_string_lossy().into_owned(),
                    bone: None,
                    offset: [0.; 3],
                    rotation: [0.; 3],
                    scale: 1.,
                    spin: [0.; 3],
                };
                add(&ctx, Object::Prop(prop), read(&ctx, options.0)?)
            },
        )?,
    )?;
    scene.set(
        "emit",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, options: Opt<JsObject<'js>>| -> rquickjs::Result<String> {
                let options = read(&ctx, options.0)?;
                create(&ctx, Object::Emitter(EmitterConfig::default()), options)
            },
        )?,
    )?;
    let (objects, dir, send) = (state.clone(), setup.dir.clone(), show.clone());
    scene.set(
        "set",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, id: String, options: JsObject<'js>| -> rquickjs::Result<()> {
                let options = read(&ctx, Some(options))?;
                if options.character.is_some() {
                    return Err(throw(&ctx, "an object cannot move to another character"));
                }
                let duration = options.duration.unwrap_or(0.);
                if !(0.0..=600.).contains(&duration) {
                    return Err(throw(&ctx, "duration must be 0 to 600 seconds"));
                }
                let mut state = objects.borrow_mut();
                let Some((character, object)) = state.scene.get_mut(&id) else {
                    return Err(throw(&ctx, "unknown scene object"));
                };
                let mut changed = object.clone();
                options.apply(&ctx, &dir, &mut changed)?;
                *object = changed;
                send(character.clone(), object.action(id, duration));
                Ok(())
            },
        )?,
    )?;
    let objects = state.clone();
    scene.set(
        "remove",
        Function::new(ctx.clone(), move |id: String| {
            if let Some((character, object)) = objects.borrow_mut().scene.remove(&id) {
                show(character, object.removal(id));
            }
        })?,
    )?;
    Ok(scene)
}
