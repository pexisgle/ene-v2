//! glTF geometry and the VRM runtime data shared by animation and rendering.

mod animation;
mod expressions;
mod geometry;
mod material;
mod physics;

pub(crate) use animation::{Clip, Pose};
pub(crate) use expressions::{Expressions, Face};
pub(crate) use geometry::{Bounds, Mesh, Vertex};
pub(crate) use material::{Material, SLOTS, Sampler};
pub(crate) use physics::{Constraints, Springs};

use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use glam::{Mat4, Quat, Vec3};
use serde::Deserialize;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    io::{Cursor, Read},
    path::Path,
};

// The bundled ENE.vrm contains 939 MiB of decoded RGBA8 textures.
const MODEL_TEXTURE_BYTES: u64 = 1024 * 1024 * 1024;
// The bundled ENE.vrm is 22 MiB; motion clips are well under 1 MiB.
const MODEL_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MOTION_FILE_BYTES: u64 = 32 * 1024 * 1024;
// A single glTF buffer, whether it arrives as the binary chunk, an embedded
// data URI or a sibling file.
const BUFFER_BYTES: u64 = 256 * 1024 * 1024;
// One encoded texture image, before it is decoded to RGBA8.
const TEXTURE_BYTES: u64 = 64 * 1024 * 1024;
const TEXTURE_DIMENSION: u32 = 8192;
// Mirrors `gpu::model::SkinMatrix`: a `mat4x4<f32>` position and a `mat3x3<f32>`
// normal matrix. The joint buffer is uploaded as one storage binding.
const SKIN_MATRIX_BYTES: u64 = (16 + 12) * std::mem::size_of::<f32>() as u64;
const JOINT_MATRIX_BYTES: u64 = 64 * 1024 * 1024;

type Bones = BTreeMap<String, NodeRef>;

#[derive(Clone, Copy, Deserialize)]
struct NodeRef {
    node: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Humanoid {
    human_bones: Bones,
}

#[derive(Clone, Copy)]
pub(crate) struct Transform {
    pub scale: Vec3,
    pub rotation: Quat,
    pub translation: Vec3,
}

impl Transform {
    fn matrix(self) -> Mat4 {
        Mat4::from_scale_rotation_translation(self.scale, self.rotation, self.translation)
    }
}

pub(crate) struct Rig {
    pub local: Vec<Transform>,
    pub rest: Vec<Mat4>,
    pub parent: Vec<Option<usize>>,
    order: Vec<usize>,
    bones: Bones,
    pub hips_height: f32,
}

impl Rig {
    fn read(document: &gltf::Document, bones: Bones) -> Result<Self> {
        let local: Vec<_> = document
            .nodes()
            .map(|node| {
                let (t, r, s) = node.transform().decomposed();
                Transform {
                    scale: Vec3::from_array(s),
                    rotation: Quat::from_array(r).normalize(),
                    translation: Vec3::from_array(t),
                }
            })
            .collect();
        let mut parent = vec![None; local.len()];
        for node in document.nodes() {
            for child in node.children() {
                ensure!(
                    parent[child.index()].replace(node.index()).is_none(),
                    "multiple parents for glTF node"
                );
            }
        }
        let mut order = Vec::with_capacity(local.len());
        let mut pending: Vec<_> = document
            .nodes()
            .filter(|node| parent[node.index()].is_none())
            .collect();
        while let Some(node) = pending.pop() {
            order.push(node.index());
            pending.extend(node.children());
        }
        ensure!(
            order.len() == local.len(),
            "glTF node hierarchy has a cycle"
        );
        ensure!(
            bones.values().all(|bone| bone.node < local.len()),
            "VRM humanoid node is out of range"
        );
        let mut rig = Self {
            rest: vec![Mat4::IDENTITY; local.len()],
            local,
            parent,
            order,
            bones,
            hips_height: 1.,
        };
        let mut rest = std::mem::take(&mut rig.rest);
        rig.propagate(&rig.local, &mut rest);
        rig.rest = rest;
        rig.hips_height = rig
            .bone("hips")
            .map(|node| rig.rest[node].w_axis.y.abs())
            .filter(|&height| height >= f32::EPSILON)
            .unwrap_or(1.);
        Ok(rig)
    }

    pub fn bone(&self, name: &str) -> Option<usize> {
        self.bones.get(name).map(|bone| bone.node)
    }

    pub fn propagate(&self, local: &[Transform], world: &mut [Mat4]) {
        for &node in &self.order {
            world[node] =
                self.parent[node].map_or(Mat4::IDENTITY, |p| world[p]) * local[node].matrix();
        }
    }

    /// Used during ordered constraints and spring chains, before full
    /// propagation. The solvers invert the result, so a zero-scaled node must
    /// not make the frame singular.
    fn global(&self, local: &[Transform], node: usize) -> Mat4 {
        self.ancestors(node)
            .fold(frame(local[node]), |world, parent| {
                frame(local[parent]) * world
            })
    }

    fn ancestors(&self, node: usize) -> impl Iterator<Item = usize> {
        std::iter::successors(self.parent[node], |&parent| self.parent[parent])
    }

    /// Pose retargeting inverts this frame, so a zero-scaled parent must not
    /// make it singular.
    fn rest_parent(&self, node: usize) -> Mat4 {
        self.parent[node]
            .map(|parent| self.rest[parent])
            .filter(|&matrix| invertible(matrix))
            .unwrap_or(Mat4::IDENTITY)
    }
}

/// Builds a node frame, substituting unit scale when the authored scale is
/// zero or non-finite so the frame stays invertible.
fn frame(transform: Transform) -> Mat4 {
    let scale = transform.scale.abs().min_element();
    Mat4::from_scale_rotation_translation(
        if scale > 0. {
            transform.scale
        } else {
            Vec3::ONE
        },
        transform.rotation,
        transform.translation,
    )
}

fn invertible(matrix: Mat4) -> bool {
    matrix.to_cols_array().iter().all(|value| value.is_finite()) && matrix.determinant().abs() > 0.
}

pub(crate) struct Model {
    pub rig: Rig,
    pub meshes: Vec<Mesh>,
    pub joints: Vec<(usize, Mat4)>,
    pub materials: Vec<Material>,
    pub images: Vec<image::RgbaImage>,
    pub expressions: Expressions,
    pub constraints: Constraints,
    pub springs: Springs,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Vrm {
    spec_version: String,
    humanoid: Humanoid,
    #[serde(default)]
    expressions: expressions::Definitions,
    look_at: Option<expressions::LookAt>,
}

impl Model {
    pub fn load(path: &Path) -> Result<Self> {
        ensure_extension(path, "vrm")?;
        let gltf = Gltf::load(path, MODEL_FILE_BYTES)?;
        let vrm: Vrm = extension(gltf.doc.extension_value("VRMC_vrm"), "VRMC_vrm")?;
        version(&vrm.spec_version, "VRMC_vrm")?;
        let rig = Rig::read(&gltf.doc, vrm.humanoid.human_bones)?;
        let (meshes, joints) = geometry::read(&gltf)?;
        let materials = material::read(&gltf.doc)?;
        let expressions = Expressions::new(
            vrm.expressions,
            vrm.look_at,
            &rig,
            &meshes,
            materials.len() - 1,
        )?;
        let constraints = Constraints::read(&gltf.doc, &rig)?;
        let springs = Springs::read(&gltf.doc, &rig)?;
        Ok(Self {
            rig,
            meshes,
            joints,
            materials,
            images: gltf.images(MODEL_TEXTURE_BYTES)?,
            expressions,
            constraints,
            springs,
        })
    }
}

impl Model {
    /// A plain glTF model shown beside a character: no humanoid, expressions
    /// or physics, only its meshes and materials.
    pub fn load_prop(path: &Path) -> Result<Self> {
        ensure!(
            ensure_extension(path, "glb").is_ok() || ensure_extension(path, "gltf").is_ok(),
            "expected a .glb or .gltf path"
        );
        let gltf = Gltf::load(path, MODEL_FILE_BYTES)?;
        let rig = Rig::read(&gltf.doc, Bones::new())?;
        let (meshes, joints) = geometry::read(&gltf)?;
        let materials = material::read(&gltf.doc)?;
        let expressions = Expressions::new(
            expressions::Definitions::default(),
            None,
            &rig,
            &meshes,
            materials.len() - 1,
        )?;
        Ok(Self {
            constraints: Constraints::read(&gltf.doc, &rig)?,
            springs: Springs::read(&gltf.doc, &rig)?,
            rig,
            meshes,
            joints,
            materials,
            images: gltf.images(MODEL_TEXTURE_BYTES)?,
            expressions,
        })
    }
}

struct Gltf {
    doc: gltf::Document,
    buffers: Vec<Vec<u8>>,
    directory: Dir,
}

impl Gltf {
    fn load(path: &Path, max_bytes: u64) -> Result<Self> {
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let directory = Dir::open_ambient_dir(directory, ambient_authority())?;
        let read = || -> gltf::Result<_> {
            let file = std::fs::File::open(path)?;
            let reader = std::io::BufReader::new(file);
            let gltf::Gltf { document, blob } = gltf::Gltf::from_reader_without_validation(reader)?;
            Ok((validate_document(document)?, blob))
        };
        ensure!(
            std::fs::metadata(path)
                .with_context(|| format!("could not inspect {}", path.display()))?
                .len()
                <= max_bytes,
            "VRM file exceeds the size limit"
        );
        let (document, mut blob) =
            read().with_context(|| format!("could not load {}", path.display()))?;
        let buffers = document
            .buffers()
            .map(|buffer| {
                let data = match buffer.source() {
                    gltf::buffer::Source::Bin => {
                        blob.take().context("missing glTF binary buffer")?
                    }
                    gltf::buffer::Source::Uri(uri) => local_data(&directory, uri, BUFFER_BYTES)?,
                };
                ensure!(
                    data.len() as u64 <= BUFFER_BYTES,
                    "glTF buffer exceeds the size limit"
                );
                ensure!(data.len() >= buffer.length(), "glTF buffer is truncated");
                Ok(data)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            doc: document,
            buffers,
            directory,
        })
    }

    fn buffer(&self, buffer: &gltf::Buffer<'_>) -> Option<&[u8]> {
        self.buffers.get(buffer.index()).map(Vec::as_slice)
    }

    fn images(&self, max_bytes: u64) -> Result<Vec<image::RgbaImage>> {
        let mut budget = image::Limits::default();
        budget.max_image_width = Some(TEXTURE_DIMENSION);
        budget.max_image_height = Some(TEXTURE_DIMENSION);
        budget.max_alloc = Some(max_bytes);
        let mut images = Vec::new();
        for image in self.doc.images() {
            let bytes: Cow<'_, [u8]> = match image.source() {
                gltf::image::Source::View { view, .. } => self
                    .buffer(&view.buffer())
                    .and_then(|buffer| {
                        buffer.get(view.offset()..view.offset().checked_add(view.length())?)
                    })
                    .context("glTF image buffer is out of range")?
                    .into(),
                gltf::image::Source::Uri { uri, .. } => {
                    local_data(&self.directory, uri, TEXTURE_BYTES)?.into()
                }
            };
            ensure!(
                !bytes.is_empty() && bytes.len() as u64 <= TEXTURE_BYTES,
                "VRM texture exceeds the size limit"
            );
            let format = image::guess_format(&bytes)?;
            let read = || image::ImageReader::with_format(Cursor::new(&*bytes), format);
            let mut probe = read();
            probe.limits(budget.clone());
            let (width, height) = probe
                .into_dimensions()
                .context("VRM texture has an unreadable image header")?;
            budget
                .reserve_buffer(width, height, image::ColorType::Rgba8)
                .context("VRM images exceed texture memory or dimension limits")?;
            // The decoder accounts for its own output again, so hand back the
            // bytes this image already reserved.
            let mut limits = budget.clone();
            limits.free(u64::from(width).saturating_mul(u64::from(height)) * 4);
            let mut decoder = read();
            decoder.limits(limits);
            images.push(
                decoder
                    .decode()
                    .context("VRM texture exceeds the decode limits")?
                    .into_rgba8(),
            );
        }
        Ok(images)
    }
}

fn validate_document(document: gltf::Document) -> gltf::Result<gltf::Document> {
    let mut json = document.into_json();
    // gltf-json validates the base format and its own extensions. The VRMC
    // extensions are validated by the model, motion, and material loaders here.
    json.extensions_required.retain(|name| {
        !matches!(
            name.as_str(),
            "VRMC_vrm"
                | "VRMC_vrm_animation"
                | "VRMC_springBone"
                | "VRMC_node_constraint"
                | "VRMC_materials_mtoon"
        )
    });
    gltf::Document::from_json(json)
}

fn local_data(directory: &Dir, uri: &str, max_bytes: u64) -> Result<Vec<u8>> {
    if uri.starts_with("data:") {
        // The body of a data URI is at most a third larger than what it
        // decodes to, so bounding the URI bounds the allocation below it.
        ensure!(
            uri.len() as u64 <= max_bytes.saturating_mul(4) / 3 + 4,
            "glTF data URI exceeds the size limit"
        );
        let url = data_url::DataUrl::process(uri).context("invalid data URI")?;
        let (decoded, _fragment) = url.decode_to_vec()?;
        ensure!(
            decoded.len() as u64 <= max_bytes,
            "glTF data URI exceeds the size limit"
        );
        return Ok(decoded);
    }
    let decoded = percent_encoding::percent_decode_str(uri).decode_utf8()?;
    let path = Path::new(decoded.as_ref());
    ensure!(
        !decoded.contains([':', '\\'])
            && path.components().all(|p| matches!(
                p,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )),
        "glTF dependency must be a relative path inside the model directory"
    );
    let mut file = directory.open(path)?;
    let length = file.metadata()?.len();
    ensure!(
        length <= max_bytes,
        "glTF dependency exceeds the size limit"
    );
    let mut data = Vec::with_capacity(length as usize);
    file.read_to_end(&mut data)?;
    Ok(data)
}

/// `.vrm` and `.vrma` names are user supplied, so their extension is matched
/// without regard to case.
fn ensure_extension(path: &Path, extension: &str) -> Result<()> {
    ensure!(
        path.extension()
            .is_some_and(|value| value.eq_ignore_ascii_case(extension)),
        "expected a .{extension} path"
    );
    Ok(())
}

fn extension<T: serde::de::DeserializeOwned>(
    value: Option<&serde_json::Value>,
    name: &str,
) -> Result<T> {
    T::deserialize(value.with_context(|| format!("missing {name}"))?)
        .with_context(|| format!("invalid {name}"))
}

fn version(version: &str, name: &str) -> Result<()> {
    ensure!(version == "1.0", "{name} requires specVersion 1.0");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_gltf_loads_as_a_prop() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut bin = Vec::new();
        for value in [0f32, 0., 0., 1., 0., 0., 0., 1., 0.] {
            bin.extend(value.to_le_bytes());
        }
        for index in [0u16, 1, 2, 0] {
            bin.extend(index.to_le_bytes());
        }
        std::fs::write(dir.path().join("prop.bin"), &bin)?;
        let gltf = serde_json::json!({
            "asset": {"version": "2.0"},
            "scene": 0,
            "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0, "translation": [0.0, 0.5, 0.0]}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "indices": 1}]}],
            "buffers": [{"uri": "prop.bin", "byteLength": bin.len()}],
            "bufferViews": [
                {"buffer": 0, "byteOffset": 0, "byteLength": 36},
                {"buffer": 0, "byteOffset": 36, "byteLength": 6}
            ],
            "accessors": [
                {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                 "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]},
                {"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"}
            ]
        });
        let path = dir.path().join("prop.gltf");
        std::fs::write(&path, gltf.to_string())?;
        let model = Model::load_prop(&path)?;
        assert_eq!(model.meshes.len(), 1);
        assert_eq!(model.rig.rest[0].w_axis.y, 0.5);
        assert!(model.rig.bone("head").is_none());
        assert!(Model::load_prop(&dir.path().join("prop.vrm")).is_err());
        Ok(())
    }

    #[test]
    fn validates_gltf_with_required_vrm_extensions() {
        let document = |extension| {
            let data = serde_json::json!({
                "asset": { "version": "2.0" },
                "extensionsRequired": ["VRMC_vrm", extension],
            });
            gltf::Document::from_json_without_validation(serde_json::from_value(data).unwrap())
        };
        assert!(validate_document(document("VRMC_materials_mtoon")).is_ok());
        assert!(matches!(
            validate_document(document("UNKNOWN_extension")),
            Err(gltf::Error::Validation(_)),
        ));
    }

    #[test]
    fn normal_and_occlusion_use_the_authored_atlas_transform() -> Result<()> {
        let transform = serde_json::json!({"KHR_texture_transform": {
            "scale": [0.5, 0.25], "rotation": std::f32::consts::FRAC_PI_2,
            "offset": [0.25, 0.5], "texCoord": 1
        }});
        let doc = gltf::Document::from_json(serde_json::from_value(serde_json::json!({
            "asset": {"version":"2.0"}, "images":[{"uri":"atlas.png"}], "textures":[{"source":0}],
            "materials": [{
                "normalTexture":{"index":0, "extensions":transform},
                "occlusionTexture":{"index":0, "extensions":transform}
            }, {"normalTexture":{"index":0,"texCoord":1}, "occlusionTexture":{"index":0}}]
        }))?)?;
        let materials = material::read(&doc)?;
        for slot in &materials[0].slots[9..] {
            assert_eq!(slot.uv, 1);
            assert!(
                slot.transform
                    .transform_point2(glam::Vec2::ONE)
                    .abs_diff_eq(glam::Vec2::Y, 1e-6)
            );
        }
        assert_eq!(materials[1].slots[9].uv, 1);
        assert_eq!(materials[1].slots[10].uv, 0);
        assert_eq!(materials[1].slots[9].transform, glam::Mat3::IDENTITY);
        Ok(())
    }

    #[test]
    fn image_budget_counts_rgba_bytes_across_the_model() -> Result<()> {
        let dir = tempfile::tempdir()?;
        image::GrayImage::new(4, 4).save(dir.path().join("mask.png"))?;
        let model = dir.path().join("images.gltf");
        std::fs::write(
            &model,
            br#"{"asset":{"version":"2.0"},"images":[{"uri":"mask.png"},{"uri":"mask.png"}]}"#,
        )?;
        let gltf = Gltf::load(&model, BUFFER_BYTES)?;
        assert_eq!(gltf.images(128)?.len(), 2);
        assert!(
            gltf.images(127)
                .unwrap_err()
                .to_string()
                .contains("texture memory")
        );
        Ok(())
    }

    #[test]
    fn texture_transform_uses_the_authored_rotation_angle() -> Result<()> {
        let transform = material::uv_matrix([1., 1.], std::f32::consts::FRAC_PI_2, [0., 0.])?;
        assert!(
            transform
                .transform_point2(glam::Vec2::X)
                .abs_diff_eq(glam::Vec2::Y, 1e-6)
        );
        assert!(material::uv_matrix([1., 1.], f32::NAN, [0., 0.]).is_err());
        assert!(material::uv_matrix([f32::INFINITY, 1.], 0., [0., 0.]).is_err());
        Ok(())
    }

    #[test]
    fn model_and_motion_extensions_are_case_insensitive() {
        assert!(ensure_extension(Path::new("ENE.vrm"), "vrm").is_ok());
        assert!(ensure_extension(Path::new("ENE.VRM"), "vrm").is_ok());
        assert!(ensure_extension(Path::new("idle.VrMa"), "vrma").is_ok());
        assert!(ensure_extension(Path::new("ENE.glb"), "vrm").is_err());
        assert!(ensure_extension(Path::new("vrma"), "vrma").is_err());
    }

    #[test]
    fn mtoon_rim_power_defaults_to_five_and_respects_an_explicit_value() -> Result<()> {
        let gltf = gltf::Gltf::from_slice(
            br#"{
                "asset": {"version": "2.0"},
                "materials": [
                    {"extensions": {"VRMC_materials_mtoon": {"specVersion": "1.0"}}},
                    {"extensions": {"VRMC_materials_mtoon": {
                        "specVersion": "1.0", "parametricRimFresnelPowerFactor": 2.0
                    }}}
                ]
            }"#,
        )?;
        let materials = material::read(&gltf.document)?;
        assert_eq!([materials[0].rim_power, materials[1].rim_power], [5., 2.]);
        Ok(())
    }
}
