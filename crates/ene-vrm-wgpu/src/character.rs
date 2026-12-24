//! One character: what it was asked to show, and the figure that shows it.

mod figure;
mod loader;
mod motion;
mod particles;
mod prop;

use crate::{
    Attachment, Motion, Place, Placement,
    asset::{Clip, Model, Pose, Transform},
    gpu::Graphics,
};
use anyhow::{Result, ensure};
pub(crate) use figure::Figure;
use glam::{Mat4, Vec2};
use loader::{Load, poll};
use motion::Playback;
use std::{
    fmt::{self, Debug, Formatter},
    path::PathBuf,
    sync::Arc,
};

pub use loader::Loader;
pub(crate) use particles::Emitter;
pub(crate) use particles::MAX_PARTICLES;
pub(crate) use prop::Prop;

/// At most this many props, and this many emitters, per character.
const MAX_ATTACHMENTS: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// Its model, or the motion it appears with, is still being read.
    #[default]
    Loading,
    Ready,
    /// Its model cannot be shown.
    Failed,
}

/// One animated character. Its caller sets what it should show, lets it take in
/// what was read ([`Character::poll`]) and moves it on by a frame
/// ([`Character::frame`]).
#[derive(Default)]
pub struct Character {
    pub id: String,
    pub place: Place,
    /// How large it is drawn, in percent.
    pub size: f32,
    pub placement: Option<Placement>,
    /// The expression its face takes, or `None` for a neutral one.
    pub expression: Option<String>,
    /// How far its voice opens its mouth, from 0 to 1.
    pub lip: f32,
    /// Where it looks, as yaw and pitch in degrees, instead of where its motion
    /// has it look.
    pub gaze: Option<[f32; 2]>,
    state: State,
    /// Whether the motion it was given last has ended or could not be read.
    over: bool,
    loading: Option<Load<Model>>,
    pending: Option<Pending>,
    pub(crate) avatar: Option<Avatar>,
    motion: Option<Motion>,
    playback: Playback,
    expression_weight: f32,
    /// The expression that is shown while it fades out.
    fading: Option<String>,
    lip_level: f32,
    pub(crate) props: Vec<Prop>,
    pub(crate) emitters: Vec<Emitter>,
}

impl Debug for Character {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Character")
            .field("id", &self.id)
            .field("state", &self.state)
            .field("placement", &self.placement)
            .finish_non_exhaustive()
    }
}

/// A motion the character changes to once its clip is read.
struct Pending {
    motion: Option<Motion>,
    clip: Option<Load<Arc<Clip>>>,
}

impl Pending {
    fn poll(&self) -> Option<Result<Option<Arc<Clip>>>> {
        match &self.clip {
            Some(clip) => poll(clip).map(|read| read.map(Some)),
            None => Some(Ok(None)),
        }
    }
}

impl Character {
    /// A character nobody sees until it wears a model.
    pub fn new(id: String, size: f32, place: Place) -> Self {
        Self {
            id,
            size,
            place,
            ..Self::default()
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// Whether the motion it was given last has ended or could not be read.
    pub fn over(&self) -> bool {
        self.over
    }

    /// Whether anything it was given is still being read.
    pub fn loading(&self) -> bool {
        match self.state {
            State::Loading => true,
            State::Ready => self.pending.is_some(),
            State::Failed => false,
        }
    }

    /// Whether it plays something livelier than a motion to rest in.
    pub fn gesturing(&self) -> bool {
        self.motion.as_ref().is_some_and(|motion| !motion.resting)
    }

    /// Puts on another model. The character is gone until that is read.
    pub fn wear(&mut self, loader: &Loader, model: PathBuf) {
        self.state = State::Loading;
        self.loading = Some(loader.model(model));
        self.avatar = None;
        self.placement = None;
        self.motion = None;
        self.playback = Playback::default();
    }

    /// Changes to `motion` as soon as it is read.
    pub fn play(&mut self, loader: &Loader, motion: Option<Motion>) {
        let clip = motion.as_ref();
        self.over = false;
        self.pending = Some(Pending {
            clip: clip.map(|motion| loader.motion(motion.path.clone())),
            motion,
        });
    }

    /// Shows an attachment under `id`, or changes the one it has. A prop takes
    /// `duration` seconds to move, and an emitter keeps the particles it already
    /// released.
    pub fn attach(
        &mut self,
        loader: &Loader,
        id: String,
        attachment: Attachment,
        duration: f32,
    ) -> Result<()> {
        match attachment {
            Attachment::Prop(config) => {
                if let Some(prop) = self.props.iter_mut().find(|prop| prop.id == id) {
                    prop.retarget(config, duration);
                } else {
                    ensure!(self.props.len() < MAX_ATTACHMENTS, "too many props");
                    let model = loader.prop(config.model.clone());
                    self.props.push(Prop::new(id, config, model));
                }
            }
            Attachment::Emitter(config) => {
                if let Some(emitter) = self.emitters.iter_mut().find(|emitter| emitter.id == id) {
                    emitter.config = config;
                } else {
                    ensure!(self.emitters.len() < MAX_ATTACHMENTS, "too many emitters");
                    self.emitters.push(Emitter::new(id, config));
                }
            }
        }
        Ok(())
    }

    pub fn detach(&mut self, id: &str) {
        self.props.retain(|prop| prop.id != id);
        self.emitters.retain(|emitter| emitter.id != id);
    }

    fn fail(&mut self, error: &anyhow::Error) {
        tracing::warn!(character = %self.id, "the avatar cannot be shown: {error:#}");
        self.state = State::Failed;
        self.avatar = None;
    }

    /// Takes in what was read since the last call.
    pub fn poll(&mut self) {
        self.props.retain_mut(|prop| match prop.poll() {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(prop = %prop.id, "the prop did not load: {error:#}");
                false
            }
        });
        if let Some(read) = self.loading.as_ref().and_then(poll) {
            self.loading = None;
            match read {
                Ok(model) => self.avatar = Some(Avatar::new(model)),
                Err(error) => self.fail(&error),
            }
        }
        if self.avatar.is_none() {
            return;
        }
        if let Some(read) = self.pending.as_ref().and_then(Pending::poll) {
            let motion = self.pending.take().and_then(|pending| pending.motion);
            match read {
                Ok(clip) => {
                    let looping = motion.as_ref().is_some_and(|motion| motion.looping);
                    let crossfade = self.state == State::Ready;
                    self.playback.change(clip, looping, crossfade);
                    self.motion = motion;
                }
                Err(error) => {
                    tracing::warn!(character = %self.id, "the motion did not load: {error:#}");
                    self.over = true;
                }
            }
        }
        // It appears in the motion it starts with, never in the bare pose of its
        // model.
        if self.pending.is_none() {
            self.state = State::Ready;
        }
    }

    /// Moves on by `dt` seconds, and uploads the result where there is a `gpu`.
    pub fn frame(&mut self, dt: f32, gpu: Option<&Graphics>) {
        if self.state != State::Ready {
            return;
        }
        self.over |= self.playback.advance(dt);
        self.smooth(dt);
        let Some(avatar) = self.avatar.as_mut() else {
            return;
        };
        let mut pose = self.playback.pose();
        if let Some(name) = &self.fading
            && self.expression_weight > 0.
        {
            pose.expressions.insert(
                avatar.figure.model.expressions.normalize(name),
                self.expression_weight,
            );
        }
        if self.lip_level > 0. {
            pose.expressions.insert("aa".into(), self.lip_level);
        }
        let spring_delta = if self.motion.is_some() { dt } else { 0. };
        if let Err(error) = avatar.update(pose, self.gaze, spring_delta, gpu) {
            self.fail(&error);
            return;
        }
        let bone = |name: Option<&str>| {
            name.and_then(|name| avatar.bone(name))
                .unwrap_or(Mat4::IDENTITY)
        };
        for prop in &mut self.props {
            let attached = bone(prop.config().bone.as_deref());
            if let Err(error) = prop.update(dt, attached, gpu) {
                tracing::warn!(prop = %prop.id, "the prop cannot be drawn: {error:#}");
                prop.figure = None;
            }
        }
        for emitter in &mut self.emitters {
            emitter.update(dt, bone(emitter.config.bone.as_deref()), gpu);
        }
    }

    /// The expressions its face can take.
    pub fn expressions(&self) -> Vec<String> {
        let avatar = self.avatar.as_ref();
        avatar.map_or_else(Vec::new, |avatar| avatar.figure.model.expressions.names())
    }

    /// Where its head is drawn.
    pub fn head(&self) -> Option<Vec2> {
        let head = self.avatar.as_ref()?.bone("head")?;
        let point = self.placement?.project(head.w_axis.truncate());
        point.is_finite().then_some(point)
    }

    fn smooth(&mut self, dt: f32) {
        let approach = |current: f32, target: f32, attack: f32, release: f32| {
            if (target - current).abs() < 0.002 {
                return target;
            }
            let tau = if target > current { attack } else { release };
            current + (target - current) * (1. - (-dt / tau).exp())
        };
        self.lip_level = approach(self.lip_level, self.lip, 0.02, 0.06);
        if self.expression.is_some() {
            self.fading.clone_from(&self.expression);
        }
        let weight = f32::from(self.expression.is_some());
        self.expression_weight = approach(self.expression_weight, weight, 0.15, 0.2);
    }
}

/// A loaded model and the pose it is in.
pub(crate) struct Avatar {
    pub figure: Figure,
    local: Vec<Transform>,
}

impl Avatar {
    fn new(model: Model) -> Self {
        Self {
            local: model.rig.local.clone(),
            figure: Figure::new(model),
        }
    }

    /// Where the humanoid bone `name` is, in the character's model space.
    fn bone(&self, name: &str) -> Option<Mat4> {
        Some(self.figure.world[self.figure.model.rig.bone(name)?])
    }

    fn update(
        &mut self,
        mut pose: Pose,
        gaze: Option<[f32; 2]>,
        dt: f32,
        gpu: Option<&Graphics>,
    ) -> Result<()> {
        let Figure {
            model, face, world, ..
        } = &mut self.figure;
        pose.local(&model.rig, &mut self.local);
        model
            .expressions
            .apply(model, &mut pose, &mut self.local, gaze, face);
        model.constraints.apply(&model.rig, &mut self.local);
        model.springs.apply(&model.rig, &mut self.local, dt);
        model.rig.propagate(&self.local, world);
        self.figure.update(gpu)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{assets, motion, settle, square};
    use anyhow::Context as _;

    #[test]
    fn the_bundled_avatar_moves_speaks_and_shows_an_expression() -> Result<()> {
        let loader = Loader::new()?;
        let mut ene = Character::default();
        ene.wear(&loader, assets().join("characters/ene/ENE.vrm"));
        ene.play(&loader, Some(motion("idle-breath.vrma", true)));
        settle(&mut ene)?;
        assert_eq!(ene.state(), State::Ready);
        assert!(ene.expressions().iter().any(|name| name == "happy"));
        let output = square(512.);
        ene.placement = Placement::new(&ene.place, 75., &[output], 0.);
        ene.expression = Some("happy".into());
        ene.lip = 0.8;
        ene.frame(0.32, None);
        assert!(ene.lip_level > 0.5 && ene.expression_weight > 0.5);
        let (head, foot) = (ene.head(), ene.placement.context("placement")?.origin);
        assert!(head.is_some_and(|head| head.y < foot.y));

        // A motion that ends says so, and one that cannot be read is over as well.
        for file in ["welcome-back.vrma", "missing.vrma"] {
            ene.play(&loader, Some(motion(file, false)));
            assert!(!ene.over());
            settle(&mut ene)?;
            ene.frame(60., None);
            assert!(ene.over(), "{file}");
            assert_eq!(ene.state(), State::Ready);
        }
        ene.wear(&loader, assets().join("missing.vrm"));
        settle(&mut ene)?;
        assert_eq!(ene.state(), State::Failed);
        Ok(())
    }

    #[test]
    fn an_attachment_is_changed_in_place_and_taken_away_by_its_id() -> Result<()> {
        let loader = Loader::new()?;
        let mut character = Character::default();
        let mut emitter = crate::EmitterConfig::default();
        let mut show = |character: &mut Character, id: &str, rate| {
            emitter.rate = rate;
            let attachment = Attachment::Emitter(emitter.clone());
            character.attach(&loader, id.into(), attachment, 0.)
        };
        show(&mut character, "sparks", 10.)?;
        show(&mut character, "sparks", 40.)?;
        assert_eq!(character.emitters.len(), 1);
        assert!((character.emitters[0].config.rate - 40.).abs() < f32::EPSILON);
        for index in 1..MAX_ATTACHMENTS {
            show(&mut character, &index.to_string(), 1.)?;
        }
        assert!(show(&mut character, "one more", 1.).is_err());
        character.detach("sparks");
        show(&mut character, "one more", 1.)
    }
}
