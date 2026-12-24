//! A motion, retargeted to the bones and expressions of any character.

use super::{
    Gltf, Humanoid, MOTION_FILE_BYTES, NodeRef, Rig, Transform, ensure_extension, extension,
    version,
};
use anyhow::{Context, Result, ensure};
use glam::{Quat, Vec3, Vec4};
use gltf::animation::{Interpolation, Property, util::ReadOutputs};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

#[derive(Default)]
pub(crate) struct Pose {
    pub rotations: BTreeMap<String, Quat>,
    pub hips: Vec3,
    pub expressions: BTreeMap<String, f32>,
    pub gaze: Option<Quat>,
}

impl Pose {
    pub(crate) fn mix(&mut self, next: Self, amount: f32) {
        for (name, rotation) in &mut self.rotations {
            *rotation = rotation.slerp(
                next.rotations.get(name).copied().unwrap_or(Quat::IDENTITY),
                amount,
            );
        }
        for (name, rotation) in next.rotations {
            self.rotations
                .entry(name)
                .or_insert_with(|| Quat::IDENTITY.slerp(rotation, amount));
        }
        for (name, value) in &mut self.expressions {
            *value += (next.expressions.get(name).copied().unwrap_or(0.) - *value) * amount;
        }
        for (name, value) in next.expressions {
            self.expressions.entry(name).or_insert(value * amount);
        }
        self.hips = self.hips.lerp(next.hips, amount);
        if self.gaze.is_some() || next.gaze.is_some() {
            self.gaze = Some(
                self.gaze
                    .unwrap_or(Quat::IDENTITY)
                    .slerp(next.gaze.unwrap_or(Quat::IDENTITY), amount),
            );
        }
    }

    pub(crate) fn local(&self, rig: &Rig, output: &mut Vec<Transform>) {
        output.clone_from(&rig.local);
        for (name, &rotation) in &self.rotations {
            if let Some(node) = rig.bone(name) {
                let (_, global, _) = rig.rest[node].to_scale_rotation_translation();
                output[node].rotation =
                    (rig.local[node].rotation * global.inverse() * rotation * global).normalize();
            }
        }
        if let Some(node) = rig.bone("hips") {
            output[node].translation += rig
                .rest_parent(node)
                .inverse()
                .transform_vector3(self.hips * rig.hips_height);
        }
    }
}

#[derive(Deserialize, Default)]
struct MotionExpressions {
    #[serde(default)]
    preset: BTreeMap<String, NodeRef>,
    #[serde(default)]
    custom: BTreeMap<String, NodeRef>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Motion {
    spec_version: String,
    humanoid: Option<Humanoid>,
    #[serde(default)]
    expressions: MotionExpressions,
    look_at: Option<NodeRef>,
}

enum Target {
    Bone(String, Quat, Quat),
    Hips(Vec3, glam::Mat4, f32),
    Expression(String),
    Gaze,
}

impl Target {
    /// Whether its keyframes are rotations.
    fn turns(&self) -> bool {
        matches!(self, Self::Bone(..) | Self::Gaze)
    }
}

struct Channel {
    target: Target,
    times: Vec<f32>,
    values: Vec<Vec4>,
    interpolation: Interpolation,
}

pub(crate) struct Clip {
    channels: Vec<Channel>,
    pub duration: f32,
}

impl Clip {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        ensure_extension(path, &["vrma"])?;
        let gltf = Gltf::load(path, MOTION_FILE_BYTES)?;
        let motion: Motion = extension(
            gltf.doc.extension_value("VRMC_vrm_animation"),
            "VRMC_vrm_animation",
        )?;
        version(&motion.spec_version, "VRMC_vrm_animation")?;
        let rig = Rig::read(
            &gltf.doc,
            motion
                .humanoid
                .map_or_else(BTreeMap::new, |humanoid| humanoid.human_bones),
        )?;
        let bones: HashMap<_, _> = rig
            .bones
            .iter()
            .map(|(name, node)| (node.node, name))
            .collect();
        let expressions: HashMap<_, _> = motion
            .expressions
            .custom
            .into_iter()
            .chain(motion.expressions.preset)
            .map(|(name, node)| (node.node, name))
            .collect();
        let animation = gltf
            .doc
            .animations()
            .next()
            .context("VRMA has no animation")?;
        let mut clip = Self {
            channels: Vec::new(),
            duration: 0.,
        };
        for channel in animation.channels() {
            let index = channel.target().node().index();
            let bone = bones.get(&index);
            let property = channel.target().property();
            let target = match (property, bone) {
                (Property::Rotation, Some(name)) => {
                    let (_, rest, _) = rig.rest[index].to_scale_rotation_translation();
                    Target::Bone((*name).clone(), rig.local[index].rotation, rest)
                }
                (Property::Translation, Some(name)) if name.as_str() == "hips" => Target::Hips(
                    rig.local[index].translation,
                    rig.rest_parent(index),
                    rig.hips_height,
                ),
                (Property::Translation, _) if expressions.contains_key(&index) => {
                    Target::Expression(expressions[&index].clone())
                }
                (Property::Rotation, _)
                    if motion.look_at.is_some_and(|node| node.node == index) =>
                {
                    Target::Gaze
                }
                _ => continue,
            };
            let channel = Channel::read(&gltf, &channel, target)?;
            clip.duration = clip
                .duration
                .max(channel.times.last().copied().unwrap_or(0.));
            clip.channels.push(channel);
        }
        Ok(clip)
    }

    pub(crate) fn sample(&self, time: f32) -> Pose {
        let mut pose = Pose::default();
        for channel in &self.channels {
            let value = channel.sample(time);
            match &channel.target {
                Target::Bone(name, source_rest, source_global) => {
                    let rotation = Quat::from_vec4(value).normalize();
                    // Retarget the source bone's motion as a rotation delta
                    // against its own rest pose, then express it in world space
                    // with the source rest frame that `Pose::local` undoes.
                    pose.rotations.insert(
                        name.clone(),
                        (*source_global
                            * rotation
                            * source_rest.inverse()
                            * source_global.inverse())
                        .normalize(),
                    );
                }
                Target::Hips(local, parent, height) => {
                    pose.hips = parent.transform_vector3(value.truncate() - *local) / *height
                }
                Target::Expression(name) => {
                    pose.expressions.insert(name.clone(), value.x.clamp(0., 1.));
                }
                Target::Gaze => pose.gaze = Some(Quat::from_vec4(value).normalize()),
            }
        }
        pose
    }
}

/// How many values one keyframe has. A spline's are the tangent it is entered
/// with, the value itself, and the tangent it is left with.
fn stride(interpolation: Interpolation) -> usize {
    if interpolation == Interpolation::CubicSpline {
        3
    } else {
        1
    }
}

impl Channel {
    fn read(gltf: &Gltf, channel: &gltf::animation::Channel<'_>, target: Target) -> Result<Self> {
        let interpolation = channel.sampler().interpolation();
        let reader = channel.reader(|buffer| gltf.buffer(&buffer));
        let times: Vec<_> = reader
            .read_inputs()
            .context("missing VRMA keyframe times")?
            .collect();
        let values: Vec<_> = match reader.read_outputs().context("missing VRMA keyframes")? {
            ReadOutputs::Rotations(values) => values.into_f32().map(Vec4::from_array).collect(),
            ReadOutputs::Translations(values) => values
                .map(|value| Vec3::from_array(value).extend(0.))
                .collect(),
            _ => anyhow::bail!("unexpected VRMA keyframe property"),
        };
        let stride = stride(interpolation);
        ensure!(
            !times.is_empty()
                && times.iter().all(|t| t.is_finite() && *t >= 0.)
                && times.windows(2).all(|t| t[0] < t[1]),
            "invalid VRMA keyframe times"
        );
        ensure!(
            values.len() == times.len() * stride && values.iter().all(|value| value.is_finite()),
            "invalid VRMA keyframe values"
        );
        if target.turns() {
            ensure!(
                values
                    .iter()
                    .skip(stride / 2)
                    .step_by(stride)
                    .all(|value| value.length_squared() > 0.),
                "invalid VRMA rotation"
            );
        }
        Ok(Self {
            target,
            times,
            values,
            interpolation,
        })
    }

    fn sample(&self, time: f32) -> Vec4 {
        let right = self.times.partition_point(|&key| key <= time);
        let left = right.saturating_sub(1);
        let stride = stride(self.interpolation);
        let start = self.values[left * stride + stride / 2];
        if right == 0 || right == self.times.len() || self.interpolation == Interpolation::Step {
            return start;
        }
        let end = self.values[right * stride + stride / 2];
        let interval = self.times[right] - self.times[left];
        let t = (time - self.times[left]) / interval;
        if self.interpolation == Interpolation::CubicSpline {
            let t2 = t * t;
            let t3 = t2 * t;
            let result = start * (2. * t3 - 3. * t2 + 1.)
                + self.values[left * 3 + 2] * (interval * (t3 - 2. * t2 + t))
                + end * (-2. * t3 + 3. * t2)
                + self.values[right * 3] * (interval * (t3 - t2));
            return if self.target.turns() && result.length_squared() <= f32::EPSILON {
                start
            } else {
                result
            };
        }
        if self.target.turns() {
            return Quat::from_vec4(start)
                .normalize()
                .slerp(Quat::from_vec4(end).normalize(), t)
                .into();
        }
        start.lerp(end, t)
    }
}
