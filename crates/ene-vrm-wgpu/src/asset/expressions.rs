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
    #[serde(default)]
    rotation: f32,
}

fn uv_identity() -> [f32; 2] {
    [1.; 2]
}

fn uv_transform(bind: &UvBind, weight: f32) -> Mat3 {
    let scale = Vec2::ONE.lerp(Vec2::from(bind.scale), weight);
    let offset = Vec2::ZERO.lerp(Vec2::from(bind.offset), weight);
    Mat3::from_scale_angle_translation(scale, bind.rotation * weight, offset)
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
        rig: &Rig,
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
                ensure!(
                    bind.node < rig.local.len()
                        && (0. ..=1.).contains(&bind.weight)
                        && meshes
                            .iter()
                            .any(|mesh| mesh.node == bind.node && bind.index < mesh.weights.len()),
                    "invalid VRM expression morph bind"
                );
                morph_binds.extend(
                    meshes
                        .iter()
                        .enumerate()
                        .filter(|(_, mesh)| {
                            mesh.node == bind.node && bind.index < mesh.weights.len()
                        })
                        .map(|(mesh, _)| (mesh, bind.index)),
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
            for bind in &definition.material_color_binds {
                material_binds.insert(bind.material);
            }
            ensure!(
                definition
                    .texture_transform_binds
                    .iter()
                    .all(|bind| bind.material < materials
                        && bind.rotation.is_finite()
                        && bind
                            .scale
                            .into_iter()
                            .chain(bind.offset)
                            .all(f32::is_finite)),
                "invalid VRM expression texture bind"
            );
            for bind in &definition.texture_transform_binds {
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
            let (current, original) = match bind.property {
                ColorProperty::EmissionColor => (&mut material.emission, base.emission),
                ColorProperty::ShadeColor => (&mut material.shade, base.shade),
                ColorProperty::MatcapColor => (&mut material.matcap, base.matcap),
                ColorProperty::RimColor => (&mut material.rim, base.rim),
                ColorProperty::OutlineColor => (&mut material.outline, base.outline),
                ColorProperty::Color => {
                    material.base += (target - base.base) * weight;
                    continue;
                }
            };
            *current += (target.truncate() - original) * weight;
        }
        for bind in &self.texture_transform_binds {
            let target = uv_transform(bind, weight);
            let material = &mut face.materials[bind.material];
            let base = &model.materials[bind.material];
            for (slot, original) in material.slots.iter_mut().zip(base.slots) {
                slot.transform = target * original.transform;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn bind(scale: [f32; 2], offset: [f32; 2], rotation: f32) -> UvBind {
        UvBind {
            material: 0,
            scale,
            offset,
            rotation,
        }
    }

    fn assert_matrix(actual: Mat3, expected: Mat3) {
        let actual = actual.to_cols_array();
        let expected = expected.to_cols_array();
        for (actual, expected) in actual.into_iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-5, "{actual} != {expected}");
        }
    }

    #[test]
    fn uv_transform_is_identity_when_unweighted() {
        let uv = bind([2., 3.], [0.5, -0.25], 0.6);
        assert_matrix(uv_transform(&uv, 0.), Mat3::IDENTITY);
    }

    #[test]
    fn uv_transform_matches_the_bind_when_fully_weighted() {
        let uv = bind([2., 3.], [0.5, -0.25], 0.6);
        assert_matrix(
            uv_transform(&uv, 1.),
            Mat3::from_scale_angle_translation(Vec2::new(2., 3.), 0.6, Vec2::new(0.5, -0.25)),
        );
    }

    #[test]
    fn uv_transform_lerps_each_field() {
        let uv = bind([2., 3.], [0.5, -0.25], 0.6);
        assert_matrix(
            uv_transform(&uv, 0.5),
            Mat3::from_scale_angle_translation(Vec2::new(1.5, 2.), 0.3, Vec2::new(0.25, -0.125)),
        );
    }

    #[test]
    fn presets_are_grouped_by_category() {
        assert_eq!(category("aa"), Some(0));
        assert_eq!(category("ou"), Some(0));
        assert_eq!(category("blinkLeft"), Some(1));
        assert_eq!(category("lookDown"), Some(2));
        assert_eq!(category("happy"), None);
        assert_eq!(category("AA"), None);
    }
}
