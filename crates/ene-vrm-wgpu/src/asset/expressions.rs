use super::{Material, Mesh, Pose, Rig, Transform};
use anyhow::{Result, ensure};
use glam::{EulerRot, Mat3, Quat, Vec3, Vec4};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Default, Deserialize)]
pub(super) struct Definitions {
    #[serde(default)]
    preset: BTreeMap<String, Expression>,
    #[serde(default)]
    custom: BTreeMap<String, Expression>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Expression {
    #[serde(default)]
    is_binary: bool,
    #[serde(default)]
    override_mouth: Override,
    #[serde(default)]
    override_blink: Override,
    #[serde(default)]
    override_look_at: Override,
    #[serde(default)]
    morph_target_binds: Vec<MorphBind>,
    #[serde(default)]
    material_color_binds: Vec<ColorBind>,
    #[serde(default)]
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
    target_value: [f32; 4],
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
    #[serde(default = "uv_identity")]
    scale: [f32; 2],
    #[serde(default)]
    offset: [f32; 2],
}

fn uv_identity() -> [f32; 2] {
    [1.; 2]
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
}

pub(crate) struct Face {
    pub morphs: Vec<Vec<f32>>,
    pub materials: Vec<Material>,
}

impl Expressions {
    pub(super) fn new(
        definitions: Definitions,
        look_at: Option<LookAt>,
        rig: &Rig,
        meshes: &[Mesh],
        materials: usize,
    ) -> Result<Self> {
        for definition in definitions
            .preset
            .values()
            .chain(definitions.custom.values())
        {
            for bind in &definition.morph_target_binds {
                ensure!(
                    bind.node < rig.local.len()
                        && (0. ..=1.).contains(&bind.weight)
                        && meshes
                            .iter()
                            .any(|mesh| mesh.node == bind.node && bind.index < mesh.weights.len()),
                    "invalid VRM expression morph bind"
                );
            }
            ensure!(
                definition
                    .material_color_binds
                    .iter()
                    .all(|bind| bind.material < materials
                        && Vec4::from_array(bind.target_value).is_finite()),
                "invalid VRM expression color bind"
            );
            ensure!(
                definition
                    .texture_transform_binds
                    .iter()
                    .all(|bind| bind.material < materials
                        && bind
                            .scale
                            .into_iter()
                            .chain(bind.offset)
                            .all(f32::is_finite)),
                "invalid VRM expression texture bind"
            );
        }
        Ok(Self {
            definitions,
            look_at,
        })
    }

    pub fn names(&self) -> Vec<String> {
        self.definitions
            .preset
            .keys()
            .filter(|name| category(name).is_none())
            .map(|name| name.to_ascii_lowercase())
            .chain(self.definitions.custom.keys().cloned())
            .collect()
    }

    pub fn apply(
        &self,
        model: &super::Model,
        pose: &mut Pose,
        local: &mut [Transform],
        gaze: Option<(f32, f32)>,
        face: &mut Face,
    ) {
        if let Some(look_at) = &self.look_at {
            let angles = gaze.or_else(|| {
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
                    1. - self.override_rates(pose)[2],
                );
            }
        }
        let rates = self.override_rates(pose);
        for (weights, mesh) in face.morphs.iter_mut().zip(&model.meshes) {
            weights.clone_from(&mesh.weights);
        }
        face.materials.clone_from(&model.materials);
        for (name, definition, preset) in self.bindings() {
            let mut weight = Self::weight(pose, name, definition, preset);
            if let Some(index) = preset.then(|| category(name)).flatten() {
                let multiplier = 1. - rates[index];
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

    fn override_rates(&self, pose: &Pose) -> [f32; 3] {
        let mut rates = [0.; 3];
        for (name, definition, preset) in self.bindings() {
            let weight = Self::weight(pose, name, definition, preset);
            let own = preset.then(|| category(name)).flatten();
            for (index, (rate, rule)) in rates
                .iter_mut()
                .zip([
                    definition.override_mouth,
                    definition.override_blink,
                    definition.override_look_at,
                ])
                .enumerate()
            {
                if own != Some(index) {
                    *rate = (*rate + rule.rate(weight)).min(1.);
                }
            }
        }
        rates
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

    pub fn normalize(&self, name: &str) -> String {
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
            let target = Vec4::from_array(bind.target_value);
            if matches!(bind.property, ColorProperty::Color) {
                material.base += (target - base.base) * weight;
                continue;
            }
            let (current, original) = match bind.property {
                ColorProperty::EmissionColor => (&mut material.emission, base.emission),
                ColorProperty::ShadeColor => (&mut material.shade, base.shade),
                ColorProperty::MatcapColor => (&mut material.matcap, base.matcap),
                ColorProperty::RimColor => (&mut material.rim, base.rim),
                ColorProperty::OutlineColor => (&mut material.outline, base.outline),
                ColorProperty::Color => continue,
            };
            *current += (target.truncate() - original) * weight;
        }
        for bind in &self.texture_transform_binds {
            let target = Mat3::from_cols(
                Vec3::X * bind.scale[0],
                Vec3::Y * bind.scale[1],
                Vec3::new(bind.offset[0], bind.offset[1], 1.),
            );
            let material = &mut face.materials[bind.material];
            let base = &model.materials[bind.material];
            for (slot, original) in material.slots.iter_mut().zip(base.slots) {
                slot.transform += (target - Mat3::IDENTITY) * original.transform * weight;
            }
        }
    }
}

fn category(name: &str) -> Option<usize> {
    match name {
        "aa" | "ih" | "ou" | "ee" | "oh" => Some(0),
        "blink" | "blinkLeft" | "blinkRight" => Some(1),
        "lookUp" | "lookDown" | "lookLeft" | "lookRight" => Some(2),
        _ => None,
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
