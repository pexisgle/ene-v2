//! The meshes of a character and the joints that move them.

use super::{Gltf, JOINT_MATRIX_BYTES, SKIN_MATRIX_BYTES};
use anyhow::{Context, Result, ensure};
use bytemuck::{Pod, Zeroable};
use glam::{Mat3, Mat4, Vec3};
use gltf::mesh::util::{ReadColors, ReadJoints, ReadTexCoords, ReadWeights};
use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    ops::Range,
};

// Every morph target expands to every vertex, so both the target count and the
// expanded size need a ceiling.
const MORPH_TARGETS: usize = 64;
const MORPH_BYTES: u64 = 256 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Vertex {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub uv0: [f32; 2],
    pub uv1: [f32; 2],
    pub color: [f32; 4],
    pub joints: [u32; 4],
    pub weights: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Morph {
    pub position: [f32; 4],
    pub normal: [f32; 4],
}

#[derive(Clone, Copy)]
pub(crate) struct Bounds {
    pub min: Vec3,
    pub max: Vec3,
}

impl Bounds {
    /// The bounds of nothing, which any point or other bounds widen.
    pub(crate) const EMPTY: Self = Self {
        min: Vec3::INFINITY,
        max: Vec3::NEG_INFINITY,
    };

    fn add(&mut self, point: Vec3) {
        self.min = self.min.min(point);
        self.max = self.max.max(point);
    }

    pub(crate) fn transformed(self, matrix: Mat4, padding: Vec3) -> Self {
        let center = matrix.transform_point3((self.min + self.max) * 0.5);
        let extent = Mat3::from_mat4(matrix).abs() * ((self.max - self.min) * 0.5 + padding);
        Self {
            min: center - extent,
            max: center + extent,
        }
    }

    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }
}

pub(crate) struct Mesh {
    pub node: usize,
    pub material: usize,
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub morphs: Vec<Morph>,
    pub weights: Vec<f32>,
    pub joint_bounds: Vec<(usize, Bounds)>,
    pub morph_extent: Vec<Vec3>,
}

/// The joints that move the vertices of a mesh.
#[derive(Clone)]
enum Joints {
    /// Every vertex follows this one, which is the mesh's own node.
    Rigid(usize),
    /// Each vertex names up to four of these.
    Skin(Range<usize>),
}

type Geometry = (Vec<Mesh>, Vec<(usize, Mat4)>);

pub(super) fn read(gltf: &Gltf) -> Result<Geometry> {
    let scene = gltf
        .doc
        .default_scene()
        .or_else(|| gltf.doc.scenes().next())
        .context("VRM has no scene")?;
    let mut nodes: Vec<_> = scene.nodes().collect();
    let mut meshes = Vec::new();
    let mut joints = Vec::new();
    let mut skins = HashMap::<usize, Range<usize>>::new();
    let default_material = gltf.doc.materials().len();
    while let Some(node) = nodes.pop() {
        nodes.extend(node.children());
        let Some(mesh) = node.mesh() else { continue };
        let first = joints.len();
        let bound = if let Some(skin) = node.skin() {
            Joints::Skin(match skins.entry(skin.index()) {
                Entry::Occupied(read) => read.get().clone(),
                Entry::Vacant(unread) => {
                    joints.extend(read_skin(gltf, &skin)?);
                    unread.insert(first..joints.len()).clone()
                }
            })
        } else {
            joints.push((node.index(), Mat4::IDENTITY));
            Joints::Rigid(first)
        };
        for primitive in mesh.primitives() {
            let mode = primitive.mode();
            if !matches!(
                mode,
                gltf::mesh::Mode::Triangles
                    | gltf::mesh::Mode::TriangleStrip
                    | gltf::mesh::Mode::TriangleFan
            ) {
                continue;
            }
            meshes.push(read_mesh(
                gltf,
                &primitive,
                node.index(),
                &bound,
                default_material,
                node.weights().or(mesh.weights()).unwrap_or_default(),
            )?);
        }
    }
    ensure!(!meshes.is_empty(), "VRM has no drawable triangles");
    ensure!(
        joints.len() as u64 * SKIN_MATRIX_BYTES <= JOINT_MATRIX_BYTES,
        "VRM skin exceeds the joint matrix limit"
    );
    Ok((meshes, joints))
}

fn read_skin(gltf: &Gltf, skin: &gltf::Skin<'_>) -> Result<Vec<(usize, Mat4)>> {
    let joints: Vec<_> = skin.joints().collect();
    ensure!(!joints.is_empty(), "VRM skin has no joints");
    let reader = skin.reader(|buffer| gltf.buffer(&buffer));
    let inverse: Vec<_> = reader
        .read_inverse_bind_matrices()
        .into_iter()
        .flatten()
        .collect();
    ensure!(
        inverse.is_empty() || inverse.len() == joints.len(),
        "VRM skin inverse bind matrices do not match its joints"
    );
    Ok(joints
        .into_iter()
        .enumerate()
        .map(|(index, node)| {
            let matrix = inverse
                .get(index)
                .map_or(Mat4::IDENTITY, Mat4::from_cols_array_2d);
            (node.index(), matrix)
        })
        .collect())
}

fn read_mesh(
    gltf: &Gltf,
    primitive: &gltf::Primitive<'_>,
    node: usize,
    bound: &Joints,
    default_material: usize,
    initial_weights: &[f32],
) -> Result<Mesh> {
    let read = primitive.reader(|buffer| gltf.buffer(&buffer));
    let positions: Vec<_> = read
        .read_positions()
        .context("VRM primitive is missing positions")?
        .collect();
    ensure!(
        !positions.is_empty() && positions.iter().flatten().all(|p| p.is_finite()),
        "invalid VRM vertex positions"
    );
    let indices = triangles(
        primitive.mode(),
        read.read_indices().map_or_else(
            || (0..positions.len() as u32).collect(),
            |indices| indices.into_u32().collect(),
        ),
    );
    ensure!(
        !indices.is_empty()
            && indices
                .iter()
                .all(|&index| (index as usize) < positions.len()),
        "invalid VRM triangle indices"
    );

    let mut normals = read.read_normals();
    let generated = normals
        .is_none()
        .then(|| generate_normals(&positions, &indices));
    let mut uv0 = read.read_tex_coords(0).map(ReadTexCoords::into_f32);
    let mut uv1 = read.read_tex_coords(1).map(ReadTexCoords::into_f32);
    let mut colors = read.read_colors(0).map(ReadColors::into_rgba_f32);
    let mut joints = read.read_joints(0).map(ReadJoints::into_u16);
    let mut weights = read.read_weights(0).map(ReadWeights::into_f32);
    let mut bounds = BTreeMap::new();
    let mut vertices = Vec::with_capacity(positions.len());
    for (index, &position) in positions.iter().enumerate() {
        let (ids, influences) = match bound {
            Joints::Rigid(joint) => ([*joint as u32; 4], [1., 0., 0., 0.]),
            Joints::Skin(skin) => {
                let ids = joints.as_mut().and_then(Iterator::next);
                let weights = weights.as_mut().and_then(Iterator::next);
                let (ids, weights) = ids
                    .zip(weights)
                    .context("VRM skinned primitive is missing vertex weights")?;
                influences(skin, ids, weights)?
            }
        };
        for (joint, weight) in ids.into_iter().zip(influences) {
            if weight > 0. {
                bounds
                    .entry(joint as usize)
                    .or_insert(Bounds::EMPTY)
                    .add(Vec3::from_array(position));
            }
        }
        let uv0 = uv0.as_mut().and_then(Iterator::next).unwrap_or_default();
        vertices.push(Vertex {
            position,
            joints: ids,
            weights: influences,
            normal: normals
                .as_mut()
                .and_then(Iterator::next)
                .or_else(|| generated.as_ref().map(|normals| normals[index]))
                .unwrap_or([0., 0., 1.]),
            uv0,
            uv1: uv1.as_mut().and_then(Iterator::next).unwrap_or(uv0),
            color: colors.as_mut().and_then(Iterator::next).unwrap_or([1.; 4]),
        });
    }

    let mut morphs = Vec::new();
    let mut morph_extent = Vec::new();
    let targets = primitive.morph_targets().count();
    ensure!(
        targets <= MORPH_TARGETS
            && (targets.saturating_mul(vertices.len()) as u64)
                .saturating_mul(std::mem::size_of::<Morph>() as u64)
                <= MORPH_BYTES,
        "VRM morph targets exceed the size limit"
    );
    for (positions, normals, _) in read.read_morph_targets() {
        let mut extent = Vec3::ZERO;
        let mut positions = positions.into_iter().flatten();
        let mut normals = normals.into_iter().flatten();
        morphs.extend((0..vertices.len()).map(|_| {
            let position = Vec3::from_array(positions.next().unwrap_or_default());
            let normal = Vec3::from_array(normals.next().unwrap_or_default());
            extent = extent.max(position.abs());
            Morph {
                position: position.extend(0.).to_array(),
                normal: normal.extend(0.).to_array(),
            }
        }));
        morph_extent.push(extent);
    }
    let mut weights = initial_weights.to_vec();
    weights.resize(morph_extent.len(), 0.);
    Ok(Mesh {
        node,
        material: primitive.material().index().unwrap_or(default_material),
        vertices,
        indices,
        morphs,
        weights,
        joint_bounds: bounds.into_iter().collect(),
        morph_extent,
    })
}

fn influences(
    skin: &Range<usize>,
    ids: [u16; 4],
    mut weights: [f32; 4],
) -> Result<([u32; 4], [f32; 4])> {
    ensure!(
        ids.iter().all(|&joint| usize::from(joint) < skin.len()),
        "VRM vertex joint out of range"
    );
    let sum: f32 = weights.iter().sum();
    ensure!(
        sum.is_finite() && weights.iter().all(|&weight| weight >= 0.),
        "invalid VRM skin weights"
    );
    if sum > 0. {
        weights = weights.map(|weight| weight / sum);
    } else {
        weights = [1., 0., 0., 0.];
    }
    Ok((
        ids.map(|joint| (skin.start + usize::from(joint)) as u32),
        weights,
    ))
}

fn generate_normals(positions: &[[f32; 3]], indices: &[u32]) -> Vec<[f32; 3]> {
    let mut normals = vec![Vec3::ZERO; positions.len()];
    for &triangle in indices.as_chunks::<3>().0 {
        let [a, b, c] = triangle.map(|index| index as usize);
        let [p, q, r] = [a, b, c].map(|index| Vec3::from_array(positions[index]));
        let normal = (q - p).cross(r - p);
        for index in [a, b, c] {
            normals[index] += normal;
        }
    }
    normals
        .into_iter()
        .map(|normal| normal.try_normalize().unwrap_or(Vec3::Z).to_array())
        .collect()
}

fn triangles(mode: gltf::mesh::Mode, indices: Vec<u32>) -> Vec<u32> {
    match mode {
        gltf::mesh::Mode::TriangleStrip => indices
            .windows(3)
            .enumerate()
            .flat_map(|(i, t)| {
                if i % 2 == 0 {
                    [t[0], t[1], t[2]]
                } else {
                    [t[1], t[0], t[2]]
                }
            })
            .collect(),
        gltf::mesh::Mode::TriangleFan => indices[indices.len().min(1)..]
            .windows(2)
            .flat_map(|t| [indices[0], t[0], t[1]])
            .collect(),
        _ => indices,
    }
}
