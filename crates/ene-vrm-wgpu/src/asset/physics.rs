use super::{Rig, Transform, extension, version};
use anyhow::{Context, Result, ensure};
use glam::{Mat4, Quat, Vec3};
use petgraph::{algo::toposort, graphmap::DiGraphMap};
use serde::Deserialize;
use std::collections::HashMap;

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
    weight: Option<f32>,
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
                    let axis = axis(input.roll_axis.as_deref(), true)?;
                    (input, Rule::Roll(axis))
                }
                (None, Some(input), None) => {
                    let axis = axis(input.aim_axis.as_deref(), false)?;
                    (input, Rule::Aim(axis))
                }
                (None, None, Some(input)) => (input, Rule::Rotation),
                _ => anyhow::bail!("VRM node constraint must have one rule"),
            };
            let target = node.index();
            let weight = input.weight.unwrap_or(1.);
            ensure!(
                input.source < rig.local.len()
                    && input.source != target
                    && (0. ..=1.).contains(&weight),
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
                    weight,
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

    pub fn apply(&self, rig: &Rig, local: &mut [Transform]) {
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
                    let projection = axis * axis.dot(in_target.xyz());
                    let twist =
                        Quat::from_xyzw(projection.x, projection.y, projection.z, in_target.w);
                    rest * if twist.length_squared() > f32::EPSILON {
                        twist.normalize()
                    } else {
                        Quat::IDENTITY
                    }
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

fn axis(name: Option<&str>, roll: bool) -> Result<Vec3> {
    Ok(match (roll, name) {
        (true, Some("X")) | (false, Some("PositiveX")) => Vec3::X,
        (true, Some("Y")) | (false, Some("PositiveY")) => Vec3::Y,
        (true, Some("Z")) | (false, Some("PositiveZ")) => Vec3::Z,
        (false, Some("NegativeX")) => Vec3::NEG_X,
        (false, Some("NegativeY")) => Vec3::NEG_Y,
        (false, Some("NegativeZ")) => Vec3::NEG_Z,
        _ => anyhow::bail!("invalid VRM node constraint axis"),
    })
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
    offset: [f32; 3],
    #[serde(default)]
    tail: [f32; 3],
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
    gravity_dir: [f32; 3],
    #[serde(default)]
    gravity_power: f32,
    #[serde(default = "stiffness")]
    stiffness: f32,
    #[serde(default = "drag")]
    drag_force: f32,
    #[serde(default)]
    hit_radius: f32,
}

fn down() -> [f32; 3] {
    [0., -1., 0.]
}
fn stiffness() -> f32 {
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
}

#[derive(Default)]
pub(crate) struct Springs {
    colliders: Vec<Bound>,
    chains: Vec<Chain>,
    remaining: f32,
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
            let (shape, capsule) = match (collider.shape.sphere, collider.shape.capsule) {
                (Some(shape), None) => (shape, false),
                (None, Some(shape)) => (shape, true),
                _ => anyhow::bail!("invalid VRM spring collider shape"),
            };
            ensure!(
                shape.radius >= 0. && shape.radius.is_finite(),
                "invalid VRM collider radius"
            );
            let head = Vec3::from_array(shape.offset);
            let tail = if capsule {
                Vec3::from_array(shape.tail)
            } else {
                head
            };
            springs.colliders.push(Bound {
                node: collider.node,
                head,
                tail,
                radius: shape.radius,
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
        let mut iter = chain.joints.into_iter().peekable();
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
        });
        Ok(())
    }

    pub fn apply(&mut self, rig: &Rig, local: &mut [Transform], dt: f32) {
        const STEP: f32 = 1. / 60.;
        self.remaining += dt.min(STEP * 15.);
        let steps = (self.remaining / STEP) as usize;
        self.remaining -= steps as f32 * STEP;
        if steps == 0 {
            for joint in self.chains.iter().flat_map(|chain| &chain.joints) {
                if let Some(rotation) = joint.applied {
                    local[joint.props.node].rotation = rotation;
                }
            }
        }
        for _ in 0..steps {
            for chain in &mut self.chains {
                chain.step(rig, local, &self.colliders, STEP);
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
        let bounds: Vec<_> = self
            .colliders
            .iter()
            .map(|&index| {
                let bound = &colliders[index];
                let world = rig.global(local, bound.node);
                let radius =
                    bound.radius * world.to_scale_rotation_translation().0.abs().max_element();
                (
                    world.transform_point3(bound.head),
                    world.transform_point3(bound.tail),
                    radius,
                )
            })
            .collect();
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
            let [current, previous] = swing.motion.map_or([tail; 2], |state| {
                state.map(|point| center.transform_point3(point))
            });
            let restoring = axis / length * (props.stiffness * dt);
            let gravity = Vec3::from_array(props.gravity_dir) * (props.gravity_power * dt);
            let proposed = current
                + (current - previous) * (1. - props.drag_force.clamp(0., 1.))
                + restoring
                + gravity;
            let mut next = on_sphere(proposed, head, length, axis / length);
            for &(from, to, radius) in &bounds {
                let segment = to - from;
                let t = ((next - from).dot(segment) / segment.length_squared().max(f32::EPSILON))
                    .clamp(0., 1.);
                let nearest = from + segment * t;
                let away = next - nearest;
                let clearance = radius + props.hit_radius.max(0.);
                if away.length_squared() < clearance * clearance {
                    let direction = away
                        .try_normalize()
                        .or_else(|| (head - nearest).try_normalize())
                        .unwrap_or(Vec3::Y);
                    next = on_sphere(nearest + direction * clearance, head, length, axis / length);
                }
            }
            let source = swing.tail.try_normalize();
            let direction = posed
                .inverse()
                .transform_vector3(next - head)
                .try_normalize();
            if let (Some(source), Some(direction)) = (source, direction) {
                let rotation = rest.rotation * Quat::from_rotation_arc(source, direction);
                local[props.node].rotation = rotation;
                swing.applied = Some(rotation);
                swing.motion =
                    Some([next, current].map(|point| inverse_center.transform_point3(point)));
            }
        }
    }
}

fn on_sphere(point: Vec3, center: Vec3, radius: f32, fallback: Vec3) -> Vec3 {
    center + (point - center).normalize_or(fallback) * radius
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aiming_at_a_descendant_would_read_the_constraints_own_output() -> Result<()> {
        let doc = gltf::Document::from_json(serde_json::from_value(serde_json::json!({
            "asset": {"version":"2.0"},
            "nodes": [{"children":[1], "extensions":{"VRMC_node_constraint":{
                "specVersion":"1.0", "constraint":{"aim":{"source":1, "aimAxis":"PositiveY"}}
            }}}, {}]
        }))?)?;
        let rig = Rig::read(&doc, Default::default())?;
        assert!(
            Constraints::read(&doc, &rig).is_err_and(|error| error.to_string().contains("cycle"))
        );
        Ok(())
    }

    #[test]
    fn sphere_and_capsule_default_to_zero_radius() -> Result<()> {
        let doc = gltf::Document::from_json(serde_json::from_value(serde_json::json!({
            "asset":{"version":"2.0"}, "nodes":[{}], "extensions":{"VRMC_springBone":{
                "specVersion":"1.0", "colliders":[
                    {"node":0,"shape":{"sphere":{}}},
                    {"node":0,"shape":{"capsule":{"tail":[0,1,0]}}},
                    {"node":0,"shape":{"sphere":{"radius":0.25}}}
                ]
            }}
        }))?)?;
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
