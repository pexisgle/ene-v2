//! Static glTF models that follow one of a character's bones.

use super::{
    figure::Figure,
    loader::{Load, poll},
};
use crate::{PropConfig, asset::Model, gpu::Graphics};
use anyhow::Result;
use glam::{FloatExt as _, Mat4, Quat, Vec3};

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
            scale: self.scale.lerp(to.scale, t),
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

pub(crate) struct Prop {
    pub id: String,
    config: PropConfig,
    /// The pose drawn last frame.
    shown: Pose,
    tween: Option<Tween>,
    /// Degrees turned so far by `spin`.
    turned: Vec3,
    loading: Option<Load<Model>>,
    pub figure: Option<Figure>,
}

impl Prop {
    /// A prop whose model is still being read.
    pub(super) fn new(id: String, config: PropConfig, loading: Load<Model>) -> Self {
        Self {
            id,
            shown: Pose::of(&config),
            tween: None,
            turned: Vec3::ZERO,
            config,
            loading: Some(loading),
            figure: None,
        }
    }

    pub(crate) fn config(&self) -> &PropConfig {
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
                let eased = tween.elapsed.smoothstep(0., tween.duration);
                let pose = tween.from.blend(target, eased);
                if tween.elapsed >= tween.duration {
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
            self.figure = Some(Figure::new(result?));
        }
        Ok(())
    }

    /// Moves the prop `dt` seconds on along `bone`, a matrix in the
    /// character's model space.
    pub(super) fn update(&mut self, dt: f32, bone: Mat4, gpu: Option<&Graphics>) -> Result<()> {
        let attach = bone * self.advance(dt);
        let Some(figure) = &mut self.figure else {
            return Ok(());
        };
        for (world, rest) in figure.world.iter_mut().zip(&figure.model.rig.rest) {
            *world = attach * *rest;
        }
        figure.update(gpu)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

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

    #[test]
    fn a_move_eases_to_its_target_and_spin_keeps_turning() {
        let mut prop = Prop::new("party/1".into(), hat([0.; 3], [0.; 3]), channel().1);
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
        let mut prop = Prop::new("party/1".into(), hat([0.; 3], [0.; 3]), channel().1);
        let mut hand = hat([0., 1., 0.], [0.; 3]);
        hand.bone = Some("rightHand".into());
        prop.retarget(hand, 5.);
        assert!((prop.advance(0.).w_axis.y - 1.).abs() < 1e-6);
    }
}
