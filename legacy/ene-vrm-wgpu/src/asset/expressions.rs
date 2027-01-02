//! The face of a character: its expressions, its eyes, and what they move.

use super::{Material, Mesh, Pose, Rig, Transform};
use anyhow::{Result, ensure};
use glam::{EulerRot, Mat3, Quat, Vec2, Vec4};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Definitions {
    preset: BTreeMap<String, Expression>,
    custom: BTreeMap<String, Expression>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Expression {
    is_binary: bool,
    override_mouth: Override,
    override_blink: Override,
    override_look_at: Override,
    morph_target_binds: Vec<MorphBind>,
    material_color_binds: Vec<ColorBind>,
    texture_transform_binds: Vec<UvBind>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Override {
    #[default]
    None,
    Block,
    Blend,
}

impl Override {
    fn rate(self, weight: f32) -> f32 {
        match self {
            Self::None => 0.,
            Self::Block => f32::from(weight > 0.),
            Self::Blend => weight,
        }
    }
}

/// The parts of the face that move by themselves, which an expression may hold
/// still.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Automatic {
    Mouth,
    Blink,
    LookAt,
}

impl Automatic {
    /// The part a preset moves, or `None` for one that shows a feeling.
    fn of(preset: &str) -> Option<Self> {
        match preset {
            "aa" | "ih" | "ou" | "ee" | "oh" => Some(Self::Mouth),
            "blink" | "blinkLeft" | "blinkRight" => Some(Self::Blink),
            "lookUp" | "lookDown" | "lookLeft" | "lookRight" => Some(Self::LookAt),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct MorphBind {
    node: usize,
    index: usize,
    weight: f32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColorBind {
    material: usize,
    #[serde(rename = "type")]
    property: ColorProperty,
    target_value: Vec4,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ColorProperty {
    Color,
    EmissionColor,
    ShadeColor,
    MatcapColor,
    RimColor,
    OutlineColor,
}

#[derive(Deserialize)]
struct UvBind {
    material: usize,
    #[serde(default = "unscaled")]
    scale: Vec2,
    #[serde(default)]
    offset: Vec2,
    #[serde(default)]
    rotation: f32,
}

fn unscaled() -> Vec2 {
    Vec2::ONE
}

fn uv_transform(bind: &UvBind, weight: f32) -> Mat3 {
    Mat3::from_scale_angle_translation(
        Vec2::ONE.lerp(bind.scale, weight),
        bind.rotation * weight,
        bind.offset * weight,
    )
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LookAt {
    #[serde(rename = "type", default)]
    kind: LookAtKind,
    range_map_horizontal_inner: Option<Range>,
    range_map_horizontal_outer: Option<Range>,
    range_map_vertical_up: Option<Range>,
    range_map_vertical_down: Option<Range>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum LookAtKind {
    #[default]
    Bone,
    Expression,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Range {
    input_max_value: Option<f32>,
    output_scale: Option<f32>,
}

pub(crate) struct Expressions {
    definitions: Definitions,
    look_at: Option<LookAt>,
    morph_binds: Vec<(usize, usize)>,
    material_binds: Vec<usize>,
}

pub(crate) struct Face {
    pub morphs: Vec<Vec<f32>>,
    pub materials: Vec<Material>,
}

impl Expressions {
    pub(super) fn new(
        definitions: Definitions,
        look_at: Option<LookAt>,
        meshes: &[Mesh],
        materials: usize,
    ) -> Result<Self> {
        let mut morph_binds = Vec::new();
        let mut material_binds = BTreeSet::new();
        for definition in definitions
            .preset
            .values()
            .chain(definitions.custom.values())
        {
            for bind in &definition.morph_target_binds {
                let bound: Vec<_> = meshes
                    .iter()
                    .enumerate()
                    .filter(|(_, mesh)| mesh.node == bind.node && bind.index < mesh.weights.len())
                    .map(|(mesh, _)| (mesh, bind.index))
                    .collect();
                ensure!(
                    !bound.is_empty() && (0. ..=1.).contains(&bind.weight),
                    "invalid VRM expression morph bind"
                );
                morph_binds.extend(bound);
            }
            for bind in &definition.material_color_binds {
                ensure!(
                    bind.material < materials && bind.target_value.is_finite(),
                    "invalid VRM expression color bind"
                );
                material_binds.insert(bind.material);
            }
            for bind in &definition.texture_transform_binds {
                ensure!(
                    bind.material < materials
                        && bind.rotation.is_finite()
                        && bind.scale.is_finite()
                        && bind.offset.is_finite(),
                    "invalid VRM expression texture bind"
                );
                material_binds.insert(bind.material);
            }
        }
        Ok(Self {
            definitions,
            look_at,
            morph_binds,
            material_binds: material_binds.into_iter().collect(),
        })
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.definitions
            .preset
            .keys()
            .filter(|name| Automatic::of(name).is_none())
            .map(|name| name.to_ascii_lowercase())
            .chain(self.definitions.custom.keys().cloned())
            .collect()
    }

    pub(crate) fn apply(
        &self,
        model: &super::Model,
        pose: &mut Pose,
        local: &mut [Transform],
        gaze: Option<[f32; 2]>,
        face: &mut Face,
    ) {
        if let Some(look_at) = &self.look_at {
            let angles = gaze.map(<(f32, f32)>::from).or_else(|| {
                pose.gaze.map(|rotation| {
                    let (yaw, pitch, _) = rotation.to_euler(EulerRot::YXZ);
                    (yaw.to_degrees(), -pitch.to_degrees())
                })
            });
            if let Some((yaw, pitch)) = angles {
                look_at.apply(
                    &model.rig,
                    pose,
                    local,
                    (yaw, pitch),
                    1. - self.held(pose, Automatic::LookAt),
                );
            }
        }
        let held = [Automatic::Mouth, Automatic::Blink, Automatic::LookAt]
            .map(|part| self.held(pose, part));
        for &(mesh, index) in &self.morph_binds {
            if let Some(target) = face
                .morphs
                .get_mut(mesh)
                .and_then(|weights| weights.get_mut(index))
            {
                *target = 0.;
            }
        }
        for &index in &self.material_binds {
            if let (Some(material), Some(base)) =
                (face.materials.get_mut(index), model.materials.get(index))
            {
                material.clone_from(base);
            }
        }
        for (name, definition, preset) in self.bindings() {
            let mut weight = Self::weight(pose, name, definition, preset);
            if let Some(part) = preset.then(|| Automatic::of(name)).flatten() {
                let multiplier = 1. - held[part as usize];
                weight = if definition.is_binary && multiplier < 1. {
                    0.
                } else {
                    weight * multiplier
                };
            }
            if weight > 0. {
                definition.apply(model, face, weight);
            }
        }
    }

    fn bindings(&self) -> impl Iterator<Item = (&String, &Expression, bool)> {
        self.definitions
            .preset
            .iter()
            .map(|(k, v)| (k, v, true))
            .chain(self.definitions.custom.iter().map(|(k, v)| (k, v, false)))
    }

    /// How far the expressions shown hold `part` still, from 0 to 1.
    fn held(&self, pose: &Pose, part: Automatic) -> f32 {
        self.bindings()
            .filter(|(name, _, preset)| !preset || Automatic::of(name) != Some(part))
            .map(|(name, definition, preset)| {
                let rule = match part {
                    Automatic::Mouth => definition.override_mouth,
                    Automatic::Blink => definition.override_blink,
                    Automatic::LookAt => definition.override_look_at,
                };
                rule.rate(Self::weight(pose, name, definition, preset))
            })
            .sum::<f32>()
            .min(1.)
    }

    fn weight(pose: &Pose, name: &str, definition: &Expression, preset: bool) -> f32 {
        let value = if preset {
            pose.expressions
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, &value)| value)
        } else {
            pose.expressions.get(name).copied()
        }
        .unwrap_or(0.)
        .clamp(0., 1.);
        if definition.is_binary {
            f32::from(value > 0.5)
        } else {
            value
        }
    }

    pub(crate) fn normalize(&self, name: &str) -> String {
        let normalized: String = name
            .chars()
            .filter(|c| !matches!(c, '_' | '-'))
            .flat_map(char::to_lowercase)
            .collect();
        self.definitions
            .preset
            .keys()
            .find(|name| name.eq_ignore_ascii_case(&normalized))
            .map_or_else(|| name.to_owned(), ToOwned::to_owned)
    }
}

impl Expression {
    fn apply(&self, model: &super::Model, face: &mut Face, weight: f32) {
        for bind in &self.morph_target_binds {
            for (mesh, weights) in model.meshes.iter().zip(&mut face.morphs) {
                if mesh.node == bind.node
                    && let Some(target) = weights.get_mut(bind.index)
                {
                    *target += bind.weight * weight;
                }
            }
        }
        for bind in &self.material_color_binds {
            let base = &model.materials[bind.material];
            let material = &mut face.materials[bind.material];
            let target = bind.target_value;
            let (current, original) = match bind.property {
                ColorProperty::Color => {
                    material.base += (target - base.base) * weight;
                    continue;
                }
                ColorProperty::EmissionColor => (&mut material.emission, base.emission),
                ColorProperty::ShadeColor => (&mut material.toon.shade, base.toon.shade),
                ColorProperty::MatcapColor => (&mut material.toon.matcap, base.toon.matcap),
                ColorProperty::RimColor => (&mut material.toon.rim, base.toon.rim),
                ColorProperty::OutlineColor => (&mut material.toon.outline, base.toon.outline),
            };
            *current += (target.truncate() - original) * weight;
        }
        for bind in &self.texture_transform_binds {
            let target = uv_transform(bind, weight);
            let material = &mut face.materials[bind.material];
            let base = &model.materials[bind.material];
            for (map, original) in material.maps.iter_mut().zip(base.maps) {
                map.transform = target * original.transform;
            }
        }
    }
}

impl LookAt {
    fn apply(
        &self,
        rig: &Rig,
        pose: &mut Pose,
        local: &mut [Transform],
        (yaw, pitch): (f32, f32),
        scale: f32,
    ) {
        let bone = matches!(self.kind, LookAtKind::Bone);
        let remap = |range: &Option<Range>, angle: f32| {
            let input = range
                .as_ref()
                .and_then(|map| map.input_max_value)
                .unwrap_or(90.);
            let output = range
                .as_ref()
                .and_then(|map| map.output_scale)
                .unwrap_or(if bone { 10. } else { 1. });
            (angle.abs() / input.max(f32::EPSILON)).min(1.) * output * angle.signum()
        };
        let vertical = remap(
            if pitch > 0. {
                &self.range_map_vertical_up
            } else {
                &self.range_map_vertical_down
            },
            pitch,
        );
        if bone {
            for (name, inner) in [("leftEye", yaw < 0.), ("rightEye", yaw > 0.)] {
                if let Some(eye) = rig.bone(name) {
                    let horizontal = remap(
                        if inner {
                            &self.range_map_horizontal_inner
                        } else {
                            &self.range_map_horizontal_outer
                        },
                        yaw,
                    );
                    let rotation = Quat::from_euler(
                        EulerRot::YXZ,
                        (horizontal * scale).to_radians(),
                        (-vertical * scale).to_radians(),
                        0.,
                    );
                    let (_, rest, _) = rig.rest[eye].to_scale_rotation_translation();
                    local[eye].rotation =
                        (rig.local[eye].rotation * rest.inverse() * rotation * rest).normalize();
                }
            }
        } else {
            let horizontal = remap(&self.range_map_horizontal_outer, yaw);
            for (name, weight) in [
                ("lookLeft", horizontal.max(0.)),
                ("lookRight", (-horizontal).max(0.)),
                ("lookUp", vertical.max(0.)),
                ("lookDown", (-vertical).max(0.)),
            ] {
                pose.expressions.insert(name.to_owned(), weight);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The uv transform of a bind goes from nothing to the bind itself as its
    /// weight rises from 0 to 1, lerping scale, angle and offset.
    #[test]
    fn uv_transform_goes_from_nothing_to_the_bind_with_its_weight() {
        let bind = UvBind {
            material: 0,
            scale: Vec2::new(2., 3.),
            offset: Vec2::new(0.5, -0.25),
            rotation: 0.6,
        };
        for (weight, scale, angle, offset) in [
            (0., Vec2::ONE, 0., Vec2::ZERO),
            (1., Vec2::new(2., 3.), 0.6, Vec2::new(0.5, -0.25)),
            (0.5, Vec2::new(1.5, 2.), 0.3, Vec2::new(0.25, -0.125)),
        ] {
            let expected = Mat3::from_scale_angle_translation(scale, angle, offset);
            assert!(
                uv_transform(&bind, weight).abs_diff_eq(expected, 1e-5),
                "weight {weight}"
            );
        }
    }

    #[test]
    fn presets_name_the_part_of_the_face_they_move() {
        assert_eq!(Automatic::of("aa"), Some(Automatic::Mouth));
        assert_eq!(Automatic::of("ou"), Some(Automatic::Mouth));
        assert_eq!(Automatic::of("blinkLeft"), Some(Automatic::Blink));
        assert_eq!(Automatic::of("lookDown"), Some(Automatic::LookAt));
        assert_eq!(Automatic::of("happy"), None);
        assert_eq!(Automatic::of("AA"), None);
    }
}
