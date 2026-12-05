//! Static glTF models that follow one of a character's bones.
use super::loader::{Load, Loader, asset_path, poll};
use crate::{
    PropConfig,
    asset::{Bounds, Model},
    gpu::{GpuModel, Graphics},
};
use anyhow::Result;
use glam::{Mat4, Quat, Vec3};
use std::sync::atomic::{AtomicU64, Ordering};

/// Draw keys for props, apart from character keys so bind groups never mix.
static NEXT_KEY: AtomicU64 = AtomicU64::new(1 << 62);

/// At most this many props per character.
pub const MAX_PROPS: usize = 32;

/// Where a prop sits on its bone.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pose {
    offset: Vec3,
    rotation: Quat,
    scale: f32,
}

impl Pose {
    fn of(config: &PropConfig) -> Self {
        Self {
            offset: Vec3::from_array(config.offset),
            rotation: config.rotation(),
            scale: config.scale,
        }
    }

    fn blend(self, to: Self, t: f32) -> Self {
        Self {
            offset: self.offset.lerp(to.offset, t),
            rotation: self.rotation.slerp(to.rotation, t),
            scale: self.scale + (to.scale - self.scale) * t,
        }
    }
}

/// A move toward the configured pose that is still under way.
#[derive(Clone, Copy, Debug)]
struct Tween {
    from: Pose,
    elapsed: f32,
    duration: f32,
}

pub struct Prop {
    pub id: String,
    config: PropConfig,
    /// The pose drawn last frame.
    shown: Pose,
    tween: Option<Tween>,
    /// Degrees turned so far by `spin`.
    turned: Vec3,
    pub(crate) key: u64,
    pub(crate) model: Option<Model>,
    pub(crate) gpu: Option<GpuModel>,
    pub(crate) bounds: Vec<Bounds>,
    loading: Option<Load<Model>>,
    joints: Vec<Mat4>,
}

impl std::fmt::Debug for Prop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prop")
            .field("id", &self.id)
            .field("loaded", &self.model.is_some())
            .finish_non_exhaustive()
    }
}

impl Prop {
    pub(super) fn load(loader: &Loader, id: String, config: PropConfig) -> Result<Self> {
        let loading = loader.prop(asset_path(&config.model)?)?;
        Ok(Self {
            id,
            shown: Pose::of(&config),
            tween: None,
            turned: Vec3::ZERO,
            config,
            key: NEXT_KEY.fetch_add(1, Ordering::Relaxed),
            model: None,
            gpu: None,
            bounds: Vec::new(),
            loading: Some(loading),
            joints: Vec::new(),
        })
    }

    pub fn config(&self) -> &PropConfig {
        &self.config
    }

    /// Moves the prop to `config` over `duration` seconds, easing in and out.
    /// A move to another bone happens at once.
    pub(super) fn retarget(&mut self, config: PropConfig, duration: f32) {
        self.tween = (duration > 0. && config.bone == self.config.bone).then_some(Tween {
            from: self.shown,
            elapsed: 0.,
            duration,
        });
        if self.tween.is_none() {
            self.shown = Pose::of(&config);
        }
        self.config = config;
    }

    /// The pose for this frame after `dt` seconds, with the spin on top.
    fn advance(&mut self, dt: f32) -> Mat4 {
        let target = Pose::of(&self.config);
        self.shown = match &mut self.tween {
            Some(tween) => {
                tween.elapsed += dt;
                let t = (tween.elapsed / tween.duration).min(1.);
                let pose = tween.from.blend(target, t * t * (3. - 2. * t));
                if t >= 1. {
                    self.tween = None;
                }
                pose
            }
            None => target,
        };
        self.turned = (self.turned + Vec3::from_array(self.config.spin) * dt) % 360.;
        let [x, y, z] = self.turned.to_array().map(f32::to_radians);
        let spin = Quat::from_euler(glam::EulerRot::XYZ, x, y, z);
        Mat4::from_scale_rotation_translation(
            Vec3::splat(self.shown.scale),
            self.shown.rotation * spin,
            self.shown.offset,
        )
    }

    /// Takes the decoded model once it is ready; `Err` drops the prop.
    pub(super) fn poll(&mut self) -> Result<()> {
        if let Some(result) = self.loading.as_ref().and_then(poll) {
            self.loading = None;
            let model = result?;
            self.joints = vec![Mat4::IDENTITY; model.joints.len()];
            self.model = Some(model);
        }
        Ok(())
    }

    /// Moves the prop `dt` seconds on along `bone`, a matrix in the
    /// character's model space.
    pub(super) fn update(&mut self, dt: f32, bone: Mat4, gpu: Option<&Graphics>) -> Result<()> {
        let attach = bone * self.advance(dt);
        let Some(model) = self.model.as_mut() else {
            return Ok(());
        };
        for (matrix, &(node, inverse)) in self.joints.iter_mut().zip(&model.joints) {
            *matrix = attach * model.rig.rest[node] * inverse;
        }
        self.bounds.clear();
        self.bounds.extend(model.meshes.iter().filter_map(|mesh| {
            mesh.joint_bounds
                .iter()
                .map(|&(joint, bounds)| bounds.transformed(self.joints[joint], Vec3::ZERO))
                .reduce(Bounds::union)
        }));
        let Some(gpu) = gpu else { return Ok(()) };
        if self.gpu.is_none() {
            self.gpu = Some(GpuModel::upload(gpu, model)?);
            for mesh in &mut model.meshes {
                mesh.vertices = Vec::new();
                mesh.indices = Vec::new();
                mesh.morphs = Vec::new();
            }
        }
        if let Some(data) = &mut self.gpu {
            let morphs: Vec<_> = model
                .meshes
                .iter()
                .map(|mesh| mesh.weights.clone())
                .collect();
            data.update(&gpu.queue, &self.joints, &morphs, &model.materials);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hat(offset: [f32; 3], spin: [f32; 3]) -> PropConfig {
        PropConfig {
            model: "hat.glb".into(),
            bone: Some("head".into()),
            offset,
            rotation: [0.; 3],
            scale: 1.,
            spin,
        }
    }

    fn prop(config: PropConfig) -> Prop {
        Prop {
            id: "party/1".into(),
            shown: Pose::of(&config),
            tween: None,
            turned: Vec3::ZERO,
            config,
            key: 0,
            model: None,
            gpu: None,
            bounds: Vec::new(),
            loading: None,
            joints: Vec::new(),
        }
    }

    #[test]
    fn a_move_eases_to_its_target_and_spin_keeps_turning() {
        let mut prop = prop(hat([0.; 3], [0.; 3]));
        prop.retarget(hat([0., 1., 0.], [0., 90., 0.]), 1.);
        let height = |matrix: Mat4| matrix.w_axis.y;
        let quarter = height(prop.advance(0.25));
        let half = height(prop.advance(0.25));
        assert!(quarter > 0. && quarter < 0.25, "eases in: {quarter}");
        assert!((half - 0.5).abs() < 1e-4);
        let end = prop.advance(0.5);
        assert!((height(end) - 1.).abs() < 1e-5);
        assert!(prop.tween.is_none());
        // A quarter turn a second for a second: the model's X axis now points
        // along -Z.
        assert!(end.x_axis.truncate().abs_diff_eq(Vec3::NEG_Z, 1e-4));
    }

    #[test]
    fn a_move_to_another_bone_is_immediate() {
        let mut prop = prop(hat([0.; 3], [0.; 3]));
        let mut hand = hat([0., 1., 0.], [0.; 3]);
        hand.bone = Some("rightHand".into());
        prop.retarget(hand, 5.);
        assert!((prop.advance(0.).w_axis.y - 1.).abs() < 1e-6);
    }
}
