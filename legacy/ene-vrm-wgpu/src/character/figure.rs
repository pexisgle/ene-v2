//! A loaded model as it stands this frame, and the copy of it the GPU draws.

use crate::{
    asset::{Bounds, Face, Model},
    gpu::{GpuModel, Graphics},
};
use anyhow::Result;
use glam::{Mat4, Vec3};

pub(crate) struct Figure {
    pub model: Model,
    pub face: Face,
    /// Where each node is, in the character's model space.
    pub world: Vec<Mat4>,
    /// Where each mesh is, in the same space.
    pub bounds: Vec<Bounds>,
    pub gpu: Option<GpuModel>,
    joints: Vec<Mat4>,
}

impl Figure {
    pub(crate) fn new(model: Model) -> Self {
        Self {
            face: Face {
                morphs: model
                    .meshes
                    .iter()
                    .map(|mesh| mesh.weights.clone())
                    .collect(),
                materials: model.materials.clone(),
            },
            world: model.rig.rest.clone(),
            bounds: Vec::with_capacity(model.meshes.len()),
            gpu: None,
            joints: vec![Mat4::IDENTITY; model.joints.len()],
            model,
        }
    }

    /// Brings the meshes, and the GPU's copy of them, to where the nodes and the
    /// face now are.
    pub(crate) fn update(&mut self, gpu: Option<&Graphics>) -> Result<()> {
        for (matrix, &(node, inverse)) in self.joints.iter_mut().zip(&self.model.joints) {
            *matrix = self.world[node] * inverse;
        }
        self.bounds.clear();
        let meshes = self.model.meshes.iter().zip(&self.face.morphs);
        self.bounds.extend(meshes.map(|(mesh, weights)| {
            let morphed = mesh
                .morph_extent
                .iter()
                .zip(weights)
                .fold(Vec3::ZERO, |sum, (extent, weight)| {
                    sum + *extent * weight.abs()
                });
            mesh.joint_bounds
                .iter()
                .map(|&(joint, bounds)| bounds.transformed(self.joints[joint], morphed))
                .fold(Bounds::EMPTY, Bounds::union)
        }));
        let Some(gpu) = gpu else { return Ok(()) };
        let uploaded = match &mut self.gpu {
            Some(uploaded) => uploaded,
            empty => empty.insert(GpuModel::upload(gpu, &mut self.model)?),
        };
        uploaded.update(&gpu.queue, &self.joints, &self.face);
        Ok(())
    }
}
