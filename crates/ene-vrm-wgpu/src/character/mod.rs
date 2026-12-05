mod loader;
mod motion;
mod particles;
mod prop;

use crate::{
    AvatarEvent, AvatarStatus, CharacterConfig, FrameOutput, Placement,
    asset::{Bounds, Clip, Face, Model, Transform},
    gpu::{GpuModel, Graphics},
};
use anyhow::Result;
use glam::{Mat4, Vec2, Vec3};
use loader::{Load, asset_path, poll};
use motion::Playback;
use std::{
    fmt::{self, Debug, Formatter},
    sync::Arc,
};

pub use loader::Loader;
pub use particles::{Emitter, MAX_EMITTERS, MAX_PARTICLES};
pub use prop::{MAX_PROPS, Prop};

/// One animated character, driven by commands and polled for the frame it
/// should draw next.
///
/// Every field is public so a host can inspect and drive the character
/// without a second state machine of its own. The bookkeeping that only the
/// renderer needs stays private.
pub struct Character {
    pub key: u64,
    pub id: String,
    pub config: CharacterConfig,
    pub state: AvatarState,
    pub avatar: Option<Avatar>,
    pub placement: Option<Placement>,
    pub expression: Option<String>,
    pub expression_weight: f32,
    pub lip: f32,
    pub lip_level: f32,
    pub gaze: Option<(f32, f32)>,
    /// Models shown with the character, in the order they were added.
    pub props: Vec<Prop>,
    pub emitters: Vec<Emitter>,
    last_head: Option<glam::IVec2>,
    fade_expression: Option<String>,
    loading: Option<Loading>,
    pending: Option<Motion>,
    playback: Playback,
}

impl Debug for Character {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Character")
            .field("key", &self.key)
            .field("id", &self.id)
            .field("state", &self.state)
            .field("placement", &self.placement)
            .finish_non_exhaustive()
    }
}

struct Loading {
    model: Load<Model>,
    loaded: Option<Model>,
}

struct Motion {
    path: Option<String>,
    looping: bool,
    resting: bool,
    request: Option<u64>,
    clip: Option<Load<Arc<Clip>>>,
    initial: bool,
}

/// A loaded avatar and the state the renderer keeps for it.
///
/// The fields the renderer reads are crate visible; which GPU buffers exist is
/// not part of the interface a host shares.
pub struct Avatar {
    pub(crate) model: Model,
    pub(crate) gpu: Option<GpuModel>,
    pub(crate) bounds: Vec<Bounds>,
    pub(crate) face: Face,
    local: Vec<Transform>,
    world: Vec<Mat4>,
    joints: Vec<Mat4>,
}

impl Debug for Avatar {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Avatar")
            .field("bounds", &self.bounds.len())
            .field("uploaded", &self.gpu.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AvatarState {
    #[default]
    Loading,
    Ready,
    Suspended,
    Error(String),
}

impl AvatarState {
    pub fn status(&self) -> AvatarStatus {
        match self {
            Self::Loading => AvatarStatus::Loading,
            Self::Ready => AvatarStatus::Ready,
            Self::Suspended => AvatarStatus::Suspended,
            Self::Error(_) => AvatarStatus::Error,
        }
    }
}

pub fn validate_config(config: &CharacterConfig) -> Result<()> {
    for path in std::iter::once(&config.model).chain(config.motion.iter()) {
        asset_path(path)?;
    }
    anyhow::ensure!(
        valid_size(config.size_percent) && valid_position(config.position),
        "invalid size or position"
    );
    anyhow::ensure!(
        has_extension(&config.model, "vrm")
            && config
                .motion
                .as_ref()
                .is_none_or(|path| has_extension(path, "vrma")),
        "expected .vrm or .vrma path"
    );
    Ok(())
}

/// Whether a size percentage is one a character may be drawn at.
pub fn valid_size(size_percent: f32) -> bool {
    (50. ..=200.).contains(&size_percent)
}

/// Whether a foot position is absent or finite logical pixels within reach.
pub fn valid_position(position: Option<[f32; 2]>) -> bool {
    position.is_none_or(|point| {
        point
            .into_iter()
            .all(|v| v.is_finite() && v.abs() <= 1_000_000.)
    })
}

fn has_extension(path: &str, extension: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(stem, suffix)| !stem.is_empty() && suffix.eq_ignore_ascii_case(extension))
}

impl Character {
    pub fn new(key: u64, id: String, config: CharacterConfig) -> Self {
        Self {
            key,
            id,
            config,
            state: AvatarState::Loading,
            avatar: None,
            placement: None,
            expression: None,
            expression_weight: 0.,
            lip: 0.,
            lip_level: 0.,
            gaze: None,
            props: Vec::new(),
            emitters: Vec::new(),
            last_head: None,
            fade_expression: None,
            loading: None,
            pending: None,
            playback: Playback::default(),
        }
    }

    pub fn needs_frame(&self, has_output: bool) -> bool {
        self.state == AvatarState::Loading
            || self.pending.is_some()
            || (has_output && matches!(self.state, AvatarState::Ready | AvatarState::Suspended))
    }

    pub fn gesturing(&self) -> bool {
        self.state == AvatarState::Ready && self.config.motion.is_some() && !self.config.resting
    }

    pub fn reload(&mut self, loader: &Loader, request: Option<u64>, output: &mut Vec<FrameOutput>) {
        self.cancel(output);
        self.avatar = None;
        self.placement = None;
        self.last_head = None;
        self.playback = Playback::default();
        self.state = AvatarState::Loading;
        self.notify(output);
        let started = (|| {
            let model = loader.model(asset_path(&self.config.model)?)?;
            let motion = Motion::load(
                loader,
                self.config.motion.clone(),
                (self.config.looping, self.config.resting),
                request,
                true,
            )?;
            Ok((model, motion))
        })();
        match started {
            Ok((model, motion)) => {
                self.loading = Some(Loading {
                    model,
                    loaded: None,
                });
                self.pending = Some(motion);
            }
            Err(error) => {
                self.fail(&error, output);
                motion_reply(request, false, output);
            }
        }
    }

    /// Shows, moves or (with `None`) removes the prop `id`. A move takes
    /// `duration` seconds. A changed model loads in the background; the old
    /// one stays until it is ready.
    pub fn set_prop(
        &mut self,
        loader: &Loader,
        id: String,
        config: Option<crate::PropConfig>,
        duration: f32,
    ) -> Result<()> {
        let index = self.props.iter().position(|prop| prop.id == id);
        let Some(config) = config else {
            if let Some(index) = index {
                self.props.remove(index);
            }
            return Ok(());
        };
        anyhow::ensure!(config.valid(), "invalid prop placement");
        anyhow::ensure!(
            duration.is_finite() && (0.0..=600.).contains(&duration),
            "invalid move duration"
        );
        match index {
            Some(index) if self.props[index].config().model == config.model => {
                self.props[index].retarget(config, duration);
            }
            Some(index) => self.props[index] = Prop::load(loader, id, config)?,
            None => {
                anyhow::ensure!(self.props.len() < MAX_PROPS, "too many props");
                self.props.push(Prop::load(loader, id, config)?);
            }
        }
        Ok(())
    }

    /// Starts, changes or (with `None`) stops the emitter `id`. A changed
    /// emitter keeps the particles it already released.
    pub fn set_emitter(&mut self, id: String, config: Option<crate::EmitterConfig>) -> Result<()> {
        let index = self.emitters.iter().position(|emitter| emitter.id == id);
        let Some(config) = config else {
            if let Some(index) = index {
                self.emitters.remove(index);
            }
            return Ok(());
        };
        anyhow::ensure!(config.valid(), "invalid particle emitter");
        match index {
            Some(index) => self.emitters[index].config = config,
            None => {
                anyhow::ensure!(self.emitters.len() < MAX_EMITTERS, "too many emitters");
                self.emitters.push(Emitter::new(id, config));
            }
        }
        Ok(())
    }

    pub fn queue_motion(
        &mut self,
        loader: &Loader,
        path: Option<String>,
        (looping, resting): (bool, bool),
        request: Option<u64>,
        output: &mut Vec<FrameOutput>,
    ) -> Result<()> {
        let motion = Motion::load(loader, path, (looping, resting), request, false)?;
        self.cancel(output);
        self.pending = Some(motion);
        Ok(())
    }

    pub fn cancel(&mut self, output: &mut Vec<FrameOutput>) {
        if let Some(motion) = self.pending.take() {
            motion_reply(motion.request, false, output);
        }
    }

    fn notify(&self, output: &mut Vec<FrameOutput>) {
        let expressions = self
            .avatar
            .as_ref()
            .map_or_else(Vec::new, |avatar| avatar.model.expressions.names());
        output.push(FrameOutput::Event(AvatarEvent::State {
            character: self.id.clone(),
            status: self.state.status(),
            expressions,
        }));
    }

    fn fail(&mut self, error: &anyhow::Error, output: &mut Vec<FrameOutput>) {
        self.loading = None;
        self.avatar = None;
        self.state = AvatarState::Error(format!("{error:#}"));
        self.notify(output);
        self.cancel(output);
    }

    pub fn poll(&mut self, has_output: bool, output: &mut Vec<FrameOutput>) {
        self.props.retain_mut(|prop| match prop.poll() {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(prop = %prop.id, %error, "the prop did not load");
                false
            }
        });
        if let Some(loading) = self.loading.as_mut()
            && loading.loaded.is_none()
            && let Some(result) = poll(&loading.model)
        {
            match result {
                Ok(model) => loading.loaded = Some(model),
                Err(error) => {
                    self.fail(&error, output);
                    return;
                }
            }
        }
        let model_ready = self
            .loading
            .as_ref()
            .is_some_and(|loading| loading.loaded.is_some());
        if (model_ready || self.avatar.is_some())
            && let Some(motion) = self.pending.as_ref()
            && let Some(result) = motion
                .clip
                .as_ref()
                .map_or(Some(Ok(None)), |clip| poll(clip).map(|clip| clip.map(Some)))
            && let Some(motion) = self.pending.take()
        {
            let accepted = match result {
                Ok(clip) => {
                    self.config.motion = motion.path;
                    self.config.looping = motion.looping;
                    self.config.resting = motion.resting;
                    let crossfade = self.config.playing && self.state == AvatarState::Ready;
                    self.playback
                        .change(clip, motion.looping, motion.request, crossfade);
                    true
                }
                Err(error) => {
                    if motion.initial {
                        self.fail(&error, output);
                    } else {
                        tracing::warn!(character = %self.id, %error, "the motion did not load");
                    }
                    false
                }
            };
            motion_reply(motion.request, accepted, output);
        }
        if self.pending.is_none()
            && let Some(loading) = self.loading.as_mut()
            && let Some(model) = loading.loaded.take()
        {
            self.loading = None;
            self.avatar = Some(Avatar::new(model));
        }
        if self.avatar.is_some() {
            let next = if has_output {
                AvatarState::Ready
            } else {
                AvatarState::Suspended
            };
            if self.state != next {
                self.state = next;
                self.last_head = None;
                self.notify(output);
            }
        }
    }

    pub fn frame(&mut self, dt: f32, gpu: Option<&Graphics>, output: &mut Vec<FrameOutput>) {
        if self.state != AvatarState::Ready {
            return;
        }
        let playing = self.config.playing;
        if playing && let Some(request_id) = self.playback.advance(dt, self.config.looping) {
            output.push(FrameOutput::Event(AvatarEvent::Finished {
                character: self.id.clone(),
                request_id,
            }));
        }
        self.smooth(dt);
        let Some(avatar) = self.avatar.as_mut() else {
            return;
        };
        let mut pose = self.playback.pose();
        if let Some(name) = &self.fade_expression
            && self.expression_weight > 0.
        {
            pose.expressions.insert(
                avatar.model.expressions.normalize(name),
                self.expression_weight,
            );
        }
        if self.lip_level > 0. {
            pose.expressions.insert("aa".into(), self.lip_level);
        }
        let spring_delta = if playing && self.config.motion.is_some() {
            dt
        } else {
            0.
        };
        if let Err(error) = avatar.update(pose, self.gaze, spring_delta, gpu) {
            self.fail(&error, output);
            return;
        }
        let bone = |name: Option<&str>| {
            name.and_then(|name| avatar.model.rig.bone(name))
                .map_or(Mat4::IDENTITY, |node| avatar.world[node])
        };
        for prop in &mut self.props {
            let attached = bone(prop.config().bone.as_deref());
            if let Err(error) = prop.update(dt, attached, gpu) {
                tracing::warn!(prop = %prop.id, %error, "the prop cannot be drawn");
                prop.model = None;
            }
        }
        for emitter in &mut self.emitters {
            emitter.update(dt, bone(emitter.config.bone.as_deref()), gpu);
        }
        if let Some(point) = self.head() {
            let point = point.round().as_ivec2();
            if self
                .last_head
                .is_none_or(|old| (old - point).abs().max_element() >= 8)
            {
                self.last_head = Some(point);
                output.push(FrameOutput::Event(AvatarEvent::Head {
                    character: self.id.clone(),
                    position: point.to_array(),
                }));
            }
        }
    }

    pub fn head(&self) -> Option<Vec2> {
        let avatar = self.avatar.as_ref()?;
        let node = avatar.model.rig.bone("head")?;
        let world = avatar.world[node].w_axis.truncate();
        let point = self.placement?.project(world);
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
            self.fade_expression.clone_from(&self.expression);
        }
        self.expression_weight = approach(
            self.expression_weight,
            f32::from(self.expression.is_some()),
            0.15,
            0.2,
        );
    }
}

impl Motion {
    fn load(
        loader: &Loader,
        path: Option<String>,
        (looping, resting): (bool, bool),
        request: Option<u64>,
        initial: bool,
    ) -> Result<Self> {
        let clip = path
            .as_deref()
            .map(|value| loader.motion(asset_path(value)?))
            .transpose()?;
        Ok(Self {
            path,
            looping,
            resting,
            request,
            clip,
            initial,
        })
    }
}

fn motion_reply(request: Option<u64>, accepted: bool, output: &mut Vec<FrameOutput>) {
    if let Some(id) = request {
        output.push(FrameOutput::Reply { id, accepted });
    }
}

impl Avatar {
    fn new(model: Model) -> Self {
        let face = Face {
            morphs: model
                .meshes
                .iter()
                .map(|mesh| mesh.weights.clone())
                .collect(),
            materials: model.materials.clone(),
        };
        let world = model.rig.rest.clone();
        let local = model.rig.local.clone();
        let joints = vec![Mat4::IDENTITY; model.joints.len()];
        let bounds = Vec::with_capacity(model.meshes.len());
        Self {
            model,
            gpu: None,
            bounds,
            face,
            local,
            world,
            joints,
        }
    }

    fn update(
        &mut self,
        mut pose: crate::asset::Pose,
        gaze: Option<(f32, f32)>,
        dt: f32,
        gpu: Option<&Graphics>,
    ) -> Result<()> {
        let model = &mut self.model;
        pose.local(&model.rig, &mut self.local);
        model
            .expressions
            .apply(model, &mut pose, &mut self.local, gaze, &mut self.face);
        model.constraints.apply(&model.rig, &mut self.local);
        model.springs.apply(&model.rig, &mut self.local, dt);
        model.rig.propagate(&self.local, &mut self.world);
        for (matrix, &(node, inverse)) in self.joints.iter_mut().zip(&model.joints) {
            *matrix = self.world[node] * inverse;
        }
        self.bounds.clear();
        self.bounds
            .extend(
                model
                    .meshes
                    .iter()
                    .zip(&self.face.morphs)
                    .filter_map(|(mesh, weights)| {
                        let extent = mesh
                            .morph_extent
                            .iter()
                            .zip(weights)
                            .fold(Vec3::ZERO, |sum, (extent, weight)| {
                                sum + *extent * weight.abs()
                            });
                        mesh.joint_bounds
                            .iter()
                            .map(|&(joint, bounds)| bounds.transformed(self.joints[joint], extent))
                            .reduce(Bounds::union)
                    }),
            );
        if let Some(gpu) = gpu {
            if self.gpu.is_none() {
                self.gpu = Some(GpuModel::upload(gpu, model)?);
                for mesh in &mut model.meshes {
                    mesh.vertices = Vec::new();
                    mesh.indices = Vec::new();
                    mesh.morphs = Vec::new();
                }
            }
            if let Some(data) = &mut self.gpu {
                data.update(
                    &gpu.queue,
                    &self.joints,
                    &self.face.morphs,
                    &self.face.materials,
                );
            }
        }
        Ok(())
    }
}
