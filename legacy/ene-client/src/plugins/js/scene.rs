//! `ene.scene`: glTF objects and particle emitters on a character's bones.
//! `add` and `emit` return an id that `set` changes and `remove` takes away.

use super::{Setup, Shared, Stage, from_js, or_throw};
use crate::overlay::Cue;
use anyhow::{Context as _, Result, anyhow, ensure};
use ene_vrm_wgpu::{Attachment, EmitterConfig, PropConfig};
use rquickjs::{
    Ctx, Object,
    function::{Func, Opt},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The longest a `set` may take to move an object, in seconds.
const MAX_DURATION: f32 = 600.;

/// The options a script gave, by name. What nobody takes out or reads is an
/// error, so a misspelt option is never ignored.
type Options = Map<String, Value>;

/// Changes what `options` names and nothing else.
fn change(attachment: &mut Attachment, options: Options, dir: &Path) -> Result<()> {
    match attachment {
        Attachment::Prop(prop) => {
            serde_json::from_value::<PropOptions>(options.into())?.apply(prop)
        }
        Attachment::Emitter(emitter) => {
            serde_json::from_value::<EmitterOptions>(options.into())?.apply(emitter, dir)
        }
    }
}

fn take<T: DeserializeOwned>(options: &mut Options, name: &str) -> Result<Option<T>> {
    let value = options.remove(name).map(serde_json::from_value);
    value
        .transpose()
        .with_context(|| format!("invalid option {name}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PropOptions {
    bone: Option<String>,
    offset: Option<[f32; 3]>,
    rotation: Option<[f32; 3]>,
    scale: Option<f32>,
    spin: Option<[f32; 3]>,
}

impl PropOptions {
    fn apply(self, prop: &mut PropConfig) -> Result<()> {
        set(&mut prop.bone, self.bone.map(bone));
        set(&mut prop.offset, self.offset);
        set(&mut prop.rotation, self.rotation);
        set(&mut prop.scale, self.scale);
        set(&mut prop.spin, self.spin);
        ensure!(prop.valid(), "invalid placement");
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmitterOptions {
    bone: Option<String>,
    offset: Option<[f32; 3]>,
    rate: Option<f32>,
    burst: Option<u32>,
    lifetime: Option<f32>,
    speed: Option<f32>,
    direction: Option<[f32; 3]>,
    spread: Option<f32>,
    gravity: Option<[f32; 3]>,
    size: Option<Ramp<f32>>,
    color: Option<Ramp<[f32; 4]>>,
    /// A WGSL file in the plugin folder.
    shader: Option<String>,
}

impl EmitterOptions {
    fn apply(self, emitter: &mut EmitterConfig, dir: &Path) -> Result<()> {
        set(&mut emitter.bone, self.bone.map(bone));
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
            let source = std::fs::read_to_string(file(dir, &name)?)?;
            ene_vrm_wgpu::gpu::check_shader(&source).map_err(|error| anyhow!("{name}: {error}"))?;
            emitter.shader = Some(source);
        }
        ensure!(emitter.valid(), "invalid particle settings");
        Ok(())
    }
}

/// One value for a particle's whole life, or `[birth, death]`.
#[derive(Deserialize)]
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

/// The bone an option names; `root` is the character itself.
fn bone(name: String) -> Option<String> {
    (name != "root").then_some(name)
}

fn set<T>(field: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *field = value;
    }
}

/// A file inside the plugin folder.
fn file(dir: &Path, name: &str) -> Result<PathBuf> {
    crate::plugins::manifest::inside(dir, name)
        .ok()
        .filter(|path| path.is_file())
        .with_context(|| format!("{name} is not in the plugin folder"))
}

/// What one plugin has in the scene.
#[derive(Clone)]
struct Scene {
    state: Shared,
    stage: Stage,
    dir: PathBuf,
}

impl Scene {
    fn add(&self, mut attachment: Attachment, mut options: Options) -> Result<String> {
        let character: Option<String> = take(&mut options, "character")?;
        change(&mut attachment, options, &self.dir)?;
        let mut state = self.state.borrow_mut();
        let id = format!("{}/{}", self.stage.plugin, state.next_id());
        self.show(character.clone(), &id, &attachment, 0.);
        state.scene.insert(id.clone(), (character, attachment));
        Ok(id)
    }

    fn set(&self, id: &str, mut options: Options) -> Result<()> {
        let mut state = self.state.borrow_mut();
        let (character, attachment) = state.scene.get_mut(id).context("unknown scene object")?;
        let duration = match attachment {
            Attachment::Prop(_) => take(&mut options, "duration")?.unwrap_or(0.),
            Attachment::Emitter(_) => 0.,
        };
        ensure!(
            (0.0..=MAX_DURATION).contains(&duration),
            "duration must be 0 to {MAX_DURATION} seconds"
        );
        let mut changed = attachment.clone();
        change(&mut changed, options, &self.dir)?;
        self.show(character.clone(), id, &changed, duration);
        *attachment = changed;
        Ok(())
    }

    fn show(&self, character: Option<String>, id: &str, attachment: &Attachment, duration: f32) {
        let cue = Cue::Attach {
            id: id.to_owned(),
            attachment: attachment.clone(),
            duration,
        };
        self.stage.cue(character, cue);
    }

    fn remove(&self, id: String) {
        if let Some((character, _)) = self.state.borrow_mut().scene.remove(&id) {
            self.stage.cue(character, Cue::Detach { id });
        }
    }
}

pub(super) fn api<'js>(
    ctx: &Ctx<'js>,
    state: &Shared,
    setup: &Setup,
) -> rquickjs::Result<Object<'js>> {
    fn read<'js>(ctx: &Ctx<'js>, options: Option<Object<'js>>) -> Result<Options> {
        options.map_or(Ok(Options::new()), |options| {
            Ok(serde_json::from_value(from_js(ctx, options.into_value())?)?)
        })
    }
    let api = Object::new(ctx.clone())?;
    let scene = Scene {
        state: state.clone(),
        stage: Stage::new(setup),
        dir: setup.dir.clone(),
    };
    let this = scene.clone();
    let add = move |ctx: &Ctx<'js>, model: &str, options| {
        let prop = PropConfig {
            model: file(&this.dir, model)?,
            bone: None,
            offset: [0.; 3],
            rotation: [0.; 3],
            scale: 1.,
            spin: [0.; 3],
        };
        this.add(Attachment::Prop(prop), read(ctx, options)?)
    };
    api.set(
        "add",
        Func::from(
            move |ctx: Ctx<'js>, model: String, options: Opt<Object<'js>>| {
                or_throw(&ctx, add(&ctx, &model, options.0))
            },
        ),
    )?;
    let this = scene.clone();
    api.set(
        "emit",
        Func::from(move |ctx: Ctx<'js>, options: Opt<Object<'js>>| {
            let emitter = Attachment::Emitter(EmitterConfig::default());
            let options = read(&ctx, options.0);
            or_throw(&ctx, options.and_then(|options| this.add(emitter, options)))
        }),
    )?;
    let this = scene.clone();
    api.set(
        "set",
        Func::from(move |ctx: Ctx<'js>, id: String, options: Object<'js>| {
            let options = read(&ctx, Some(options));
            or_throw(&ctx, options.and_then(|options| this.set(&id, options)))
        }),
    )?;
    api.set("remove", Func::from(move |id: String| scene.remove(id)))?;
    Ok(api)
}
