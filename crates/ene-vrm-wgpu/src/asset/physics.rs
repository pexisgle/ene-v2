//! What moves by itself: the bones that follow others, and the springs of hair and
//! clothes.

use super::{Rig, Transform, extension, version};
use anyhow::{Context, Result, ensure};
use glam::{Mat4, Quat, Vec3};
use petgraph::{algo::toposort, graphmap::DiGraphMap};
use serde::Deserialize;
use std::{collections::HashMap, time::Duration};

pub(crate) struct Constraints(Vec<Constraint>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NodeConstraint {
    spec_version: String,
    constraint: Rules,
}

#[derive(Deserialize)]
struct Rules {
    roll: Option<ConstraintInput>,
    aim: Option<ConstraintInput>,
    rotation: Option<ConstraintInput>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConstraintInput {
    source: usize,
    #[serde(default = "whole")]
    weight: f32,
    roll_axis: Option<String>,
    aim_axis: Option<String>,
}

#[derive(Clone, Copy)]
enum Rule {
    Roll(Vec3),
    Aim(Vec3),
    Rotation,
}

struct Constraint {
    target: usize,
    source: usize,
    weight: f32,
    rule: Rule,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum TransformNode {
    Local(usize),
    World(usize),
}

impl Constraints {
    pub(super) fn read(doc: &gltf::Document, rig: &Rig) -> Result<Self> {
        use TransformNode::{Local, World};
        let mut constraints = HashMap::new();
        let mut dependencies = DiGraphMap::<TransformNode, ()>::new();
        for node in doc.nodes() {
            let Some(data) = node.extension_value("VRMC_node_constraint") else {
                continue;
            };
            let definition: NodeConstraint = extension(Some(data), "VRMC_node_constraint")?;
            version(&definition.spec_version, "VRMC_node_constraint")?;
            let (input, rule) = match (
                definition.constraint.roll,
                definition.constraint.aim,
                definition.constraint.rotation,
            ) {
                (Some(input), None, None) => {
                    let axis = axis(&ROLL_AXES, input.roll_axis.as_deref())?;
                    (input, Rule::Roll(axis))
                }
                (None, Some(input), None) => {
                    let axis = axis(&AIM_AXES, input.aim_axis.as_deref())?;
                    (input, Rule::Aim(axis))
                }
                (None, None, Some(input)) => (input, Rule::Rotation),
                _ => anyhow::bail!("VRM node constraint must have one rule"),
            };
            let target = node.index();
            ensure!(
                input.source < rig.local.len()
                    && input.source != target
                    && (0. ..=1.).contains(&input.weight),
                "invalid VRM node constraint"
            );
            if matches!(rule, Rule::Aim(_)) {
                dependencies.add_edge(World(input.source), Local(target), ());
                if let Some(parent) = rig.parent[target] {
                    dependencies.add_edge(World(parent), Local(target), ());
                }
            } else {
                dependencies.add_edge(Local(input.source), Local(target), ());
            }
            constraints.insert(
                Local(target),
                Constraint {
                    target,
                    source: input.source,
                    weight: input.weight,
                    rule,
                },
            );
        }
        if constraints.values().any(|c| matches!(c.rule, Rule::Aim(_))) {
            // Share each parent transform between all aims that read its descendants.
            for (node, &parent) in rig.parent.iter().enumerate() {
                dependencies.add_edge(Local(node), World(node), ());
                if let Some(parent) = parent {
                    dependencies.add_edge(World(parent), World(node), ());
                }
            }
        }
        let order = toposort(&dependencies, None)
            .map_err(|_| anyhow::anyhow!("VRM node constraints contain a cycle"))?;
        Ok(Self(
            order
                .into_iter()
                .filter_map(|node| constraints.remove(&node))
                .collect(),
        ))
    }

    pub(crate) fn apply(&self, rig: &Rig, local: &mut [Transform]) {
        for constraint in &self.0 {
            let Constraint {
                target,
                source,
                weight,
                rule,
            } = *constraint;
            let rest = rig.local[target].rotation;
            let source_rest = rig.local[source].rotation;
            let delta = source_rest.inverse() * local[source].rotation;
            let rotation = match rule {
                Rule::Rotation => rest * delta,
                Rule::Roll(axis) => {
                    let in_target =
                        rest.inverse() * source_rest * delta * source_rest.inverse() * rest;
                    rest * twist_about(in_target, axis)
                }
                Rule::Aim(axis) => {
                    let from = rig.global(local, target).w_axis.truncate();
                    let to = rig.global(local, source).w_axis.truncate();
                    let parent = rig.parent[target].map_or(Quat::IDENTITY, |node| {
                        rig.global(local, node).to_scale_rotation_translation().1
                    });
                    let Some(direction) = ((parent * rest).inverse() * (to - from)).try_normalize()
                    else {
                        continue;
                    };
                    rest * Quat::from_rotation_arc(axis, direction)
                }
            };
            local[target].rotation = rest.slerp(rotation.normalize(), weight);
        }
    }
}

/// Extracts the rotation about `axis`. A degenerate or non-finite axis, or an
/// input that leaves nothing to twist about, yields the identity rotation
/// rather than a NaN quaternion.
fn twist_about(rotation: Quat, axis: Vec3) -> Quat {
    let Some(axis) = axis.try_normalize() else {
        return Quat::IDENTITY;
    };
    let projection = axis * axis.dot(rotation.xyz());
    let twist = Quat::from_xyzw(projection.x, projection.y, projection.z, rotation.w);
    let length_squared = twist.length_squared();
    if length_squared.is_finite() && length_squared > f32::EPSILON {
        twist.normalize()
    } else {
        Quat::IDENTITY
    }
}

const ROLL_AXES: [(&str, Vec3); 3] = [("X", Vec3::X), ("Y", Vec3::Y), ("Z", Vec3::Z)];
const AIM_AXES: [(&str, Vec3); 6] = [
    ("PositiveX", Vec3::X),
    ("PositiveY", Vec3::Y),
    ("PositiveZ", Vec3::Z),
    ("NegativeX", Vec3::NEG_X),
    ("NegativeY", Vec3::NEG_Y),
    ("NegativeZ", Vec3::NEG_Z),
];

fn axis(known: &[(&str, Vec3)], name: Option<&str>) -> Result<Vec3> {
    let found = known.iter().find(|(known, _)| Some(*known) == name);
    found
        .map(|&(_, axis)| axis)
        .context("invalid VRM node constraint axis")
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpringDefinition {
    spec_version: String,
    #[serde(default)]
    colliders: Vec<Collider>,
    #[serde(default)]
    collider_groups: Vec<ColliderGroup>,
    #[serde(default)]
    springs: Vec<ChainDefinition>,
}

#[derive(Deserialize)]
struct Collider {
    node: usize,
    shape: Shapes,
}

#[derive(Deserialize)]
struct Shapes {
    sphere: Option<Shape>,
    capsule: Option<Shape>,
}

#[derive(Deserialize)]
struct Shape {
    #[serde(default)]
    offset: Vec3,
    #[serde(default)]
    tail: Vec3,
    #[serde(default)]
    radius: f32,
}

#[derive(Deserialize)]
struct ColliderGroup {
    colliders: Vec<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChainDefinition {
    center: Option<usize>,
    #[serde(default)]
    collider_groups: Vec<usize>,
    joints: Vec<Joint>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Joint {
    node: usize,
    #[serde(default = "down")]
    gravity_dir: Vec3,
    #[serde(default)]
    gravity_power: f32,
    #[serde(default = "whole")]
    stiffness: f32,
    #[serde(default = "drag")]
    drag_force: f32,
    #[serde(default)]
    hit_radius: f32,
}

fn down() -> Vec3 {
    Vec3::NEG_Y
}

fn whole() -> f32 {
    1.
}

fn drag() -> f32 {
    0.5
}

struct Bound {
    node: usize,
    head: Vec3,
    tail: Vec3,
    radius: f32,
}

struct Swing {
    props: Joint,
    tail: Vec3,
    motion: Option<[Vec3; 2]>,
    applied: Option<Quat>,
}

struct Chain {
    center: Option<usize>,
    colliders: Vec<usize>,
    joints: Vec<Swing>,
    // Collider positions for the step in progress, reused across steps.
    bounds: Vec<(Vec3, Vec3, f32)>,
}

#[derive(Default)]
pub(crate) struct Springs {
    colliders: Vec<Bound>,
    chains: Vec<Chain>,
    remaining: Duration,
}

impl Springs {
    pub(super) fn read(doc: &gltf::Document, rig: &Rig) -> Result<Self> {
        let Some(value) = doc.extension_value("VRMC_springBone") else {
            return Ok(Self::default());
        };
        let definition: SpringDefinition = extension(Some(value), "VRMC_springBone")?;
        version(&definition.spec_version, "VRMC_springBone")?;
        let mut springs = Self::default();
        for collider in definition.colliders {
            ensure!(
                collider.node < rig.local.len(),
                "VRM collider node out of range"
            );
            let (head, tail, radius) = match (collider.shape.sphere, collider.shape.capsule) {
                (Some(sphere), None) => (sphere.offset, sphere.offset, sphere.radius),
                (None, Some(capsule)) => (capsule.offset, capsule.tail, capsule.radius),
                _ => anyhow::bail!("invalid VRM spring collider shape"),
            };
            ensure!(magnitude(radius), "invalid VRM collider radius");
            springs.colliders.push(Bound {
                node: collider.node,
                head,
                tail,
                radius,
            });
        }
        for chain in definition.springs {
            springs.push_chain(chain, &definition.collider_groups, rig)?;
        }
        Ok(springs)
    }

    fn push_chain(
        &mut self,
        chain: ChainDefinition,
        groups: &[ColliderGroup],
        rig: &Rig,
    ) -> Result<()> {
        ensure!(
            chain.center.is_none_or(|index| index < rig.local.len()),
            "VRM spring center is out of range"
        );
        let mut colliders = Vec::new();
        for index in chain.collider_groups {
            let group = groups
                .get(index)
                .context("VRM spring group is out of range")?;
            colliders.extend(&group.colliders);
        }
        ensure!(
            colliders.iter().all(|&index| index < self.colliders.len()),
            "VRM spring collider is out of range"
        );
        ensure!(
            chain
                .joints
                .iter()
                .all(|joint| joint.node < rig.local.len()),
            "VRM spring joint is out of range"
        );
        for joint in &chain.joints {
            ensure!(
                magnitude(joint.stiffness)
                    && magnitude(joint.gravity_power)
                    && magnitude(joint.hit_radius)
                    && (0. ..=1.).contains(&joint.drag_force)
                    && joint.gravity_dir.is_finite(),
                "invalid VRM spring joint"
            );
        }
        // The solver has to walk a parent before its children, whatever order
        // the file happens to list the joints in.
        let mut definition = chain.joints;
        definition.sort_by_key(|joint| rig.ancestors(joint.node).count());
        let mut iter = definition.into_iter().peekable();
        let mut joints = Vec::new();
        while let Some(props) = iter.next() {
            let Some(next) = iter.peek() else {
                break;
            };
            ensure!(
                rig.ancestors(next.node).any(|parent| parent == props.node),
                "VRM spring joints must follow the node hierarchy"
            );
            let tail = rig.rest[props.node]
                .inverse()
                .transform_point3(rig.rest[next.node].w_axis.truncate());
            joints.push(Swing {
                props,
                tail,
                motion: None,
                applied: None,
            });
        }
        self.chains.push(Chain {
            center: chain.center,
            colliders,
            joints,
            bounds: Vec::new(),
        });
        Ok(())
    }

    pub(crate) fn apply(&mut self, rig: &Rig, local: &mut [Transform], dt: f32) {
        // A fixed step keeps the integration independent of the frame time.
        const STEP: Duration = Duration::from_nanos(16_666_667);
        const MAX_STEPS: u32 = 15;
        let step = STEP.as_secs_f32();
        // A negative, non-finite or absurd frame time contributes no time.
        let dt = Duration::try_from_secs_f32(dt).unwrap_or_default();
        self.remaining = (self.remaining + dt).min(STEP.saturating_mul(MAX_STEPS));
        let steps = (self.remaining.as_nanos() / STEP.as_nanos()) as u32;
        self.remaining -= STEP * steps;
        if steps == 0 {
            for joint in self.chains.iter().flat_map(|chain| &chain.joints) {
                if let Some(rotation) = joint.applied {
                    local[joint.props.node].rotation = rotation;
                }
            }
        }
        for _ in 0..steps {
            for chain in &mut self.chains {
                chain.step(rig, local, &self.colliders, step);
            }
        }
    }
}

impl Chain {
    fn step(&mut self, rig: &Rig, local: &mut [Transform], colliders: &[Bound], dt: f32) {
        let center = self
            .center
            .map_or(Mat4::IDENTITY, |node| rig.global(local, node));
        let inverse_center = center.inverse();
        self.bounds.clear();
        for &index in &self.colliders {
            let bound = &colliders[index];
            let world = rig.global(local, bound.node);
            let scale = world.to_scale_rotation_translation().0.abs().max_element();
            let radius = bound.radius * scale;
            self.bounds.push((
                world.transform_point3(bound.head),
                world.transform_point3(bound.tail),
                if magnitude(radius) { radius } else { 0. },
            ));
        }
        for swing in &mut self.joints {
            let props = &swing.props;
            let parent =
                rig.parent[props.node].map_or(Mat4::IDENTITY, |node| rig.global(local, node));
            let rest = rig.local[props.node];
            let posed = parent * rest.matrix();
            let head = posed.w_axis.truncate();
            let tail = posed.transform_point3(swing.tail);
            let axis = tail - head;
            let length = axis.length();
            if length <= f32::EPSILON || !length.is_finite() {
                continue;
            }
            // The authored spring constants and hit radius are proportions of
            // the model, so the frame's own scale carries them into world space
            // and scaling the root leaves the motion unchanged.
            let scale = posed.to_scale_rotation_translation().0.abs().max_element();
            let scale = if scale.is_finite() { scale } else { 1. };
            let along = axis / length;
            let [current, previous] = swing.motion.map_or([tail; 2], |state| {
                state.map(|point| center.transform_point3(point))
            });
            let restoring = along * (props.stiffness * dt * scale);
            let gravity = props.gravity_dir * (props.gravity_power * dt * scale);
            let proposed =
                current + (current - previous) * (1. - props.drag_force) + restoring + gravity;
            let mut next = on_sphere(proposed, head, length, along);
            for &(from, to, radius) in &self.bounds {
                let segment = to - from;
                let t = ((next - from).dot(segment) / segment.length_squared().max(f32::EPSILON))
                    .clamp(0., 1.);
                let nearest = from + segment * t;
                let away = next - nearest;
                let clearance = radius + props.hit_radius * scale;
                if away.length_squared() < clearance * clearance {
                    let direction = away
                        .try_normalize()
                        .or_else(|| (head - nearest).try_normalize())
                        .unwrap_or(Vec3::Y);
                    next = on_sphere(nearest + direction * clearance, head, length, along);
                }
            }
            let source = swing.tail.try_normalize();
            let direction = posed
                .inverse()
                .transform_vector3(next - head)
                .try_normalize();
            if let (Some(source), Some(direction)) = (source, direction) {
                let rotation =
                    (rest.rotation * Quat::from_rotation_arc(source, direction)).normalize();
                local[props.node].rotation = rotation;
                swing.applied = Some(rotation);
                swing.motion =
                    Some([next, current].map(|point| inverse_center.transform_point3(point)));
            }
        }
    }
}

/// Whether `value` can be a length or a force: not negative, and with an end.
fn magnitude(value: f32) -> bool {
    (0. ..f32::INFINITY).contains(&value)
}

fn on_sphere(point: Vec3, center: Vec3, radius: f32, fallback: Vec3) -> Vec3 {
    center + (point - center).normalize_or(fallback) * radius
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::document;
    use serde_json::json;

    #[test]
    fn aiming_at_a_descendant_would_read_the_constraints_own_output() -> Result<()> {
        let doc = document(json!({
            "asset": {"version":"2.0"},
            "nodes": [{"children":[1], "extensions":{"VRMC_node_constraint":{
                "specVersion":"1.0", "constraint":{"aim":{"source":1, "aimAxis":"PositiveY"}}
            }}}, {}]
        }))?;
        let rig = Rig::read(&doc, Default::default())?;
        assert!(
            Constraints::read(&doc, &rig).is_err_and(|error| error.to_string().contains("cycle"))
        );
        Ok(())
    }

    #[test]
    fn sphere_and_capsule_default_to_zero_radius() -> Result<()> {
        let doc = document(json!({
            "asset":{"version":"2.0"}, "nodes":[{}], "extensions":{"VRMC_springBone":{
                "specVersion":"1.0", "colliders":[
                    {"node":0,"shape":{"sphere":{}}},
                    {"node":0,"shape":{"capsule":{"tail":[0,1,0]}}},
                    {"node":0,"shape":{"sphere":{"radius":0.25}}}
                ]
            }}
        }))?;
        let rig = Rig::read(&doc, Default::default())?;
        let springs = Springs::read(&doc, &rig)?;
        assert_eq!(
            springs
                .colliders
                .iter()
                .map(|c| c.radius)
                .collect::<Vec<_>>(),
            [0., 0., 0.25]
        );
        assert_eq!(springs.colliders[1].tail, Vec3::Y);
        Ok(())
    }
}
