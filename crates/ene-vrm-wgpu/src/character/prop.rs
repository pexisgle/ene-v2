//! Static glTF models that follow one of a character's bones.
use super::loader::{Load, Loader, asset_path, poll};
use crate::{
    PropConfig,
    asset::{Bounds, Model},
    gpu::{GpuModel, Graphics},
};
use anyhow::Result;
use glam::{Mat4, Vec3};
use std::sync::atomic::{AtomicU64, Ordering};

/// Draw keys for props, apart from character keys so bind groups never mix.
static NEXT_KEY: AtomicU64 = AtomicU64::new(1 << 62);

/// At most this many props per character.
pub const MAX_PROPS: usize = 32;

pub struct Prop {
    pub id: String,
    pub config: PropConfig,
    pub(crate) key: u64,
    pub(crate) model: Option<Model>,
    pub(crate) gpu: Option<GpuModel>,
    pub(crate) bounds: Vec<Bounds>,
    loading: Option<Load<Model>>,
    joints: Vec<Mat4>,
}

impl std::fmt::Debug for Prop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prop")
            .field("id", &self.id)
            .field("loaded", &self.model.is_some())
            .finish_non_exhaustive()
    }
}

impl Prop {
    pub(super) fn load(loader: &Loader, id: String, config: PropConfig) -> Result<Self> {
        let loading = loader.prop(asset_path(&config.model)?)?;
        Ok(Self {
            id,
            config,
            key: NEXT_KEY.fetch_add(1, Ordering::Relaxed),
            model: None,
            gpu: None,
            bounds: Vec::new(),
            loading: Some(loading),
            joints: Vec::new(),
        })
    }

    /// Takes the decoded model once it is ready; `Err` drops the prop.
    pub(super) fn poll(&mut self) -> Result<()> {
        if let Some(result) = self.loading.as_ref().and_then(poll) {
            self.loading = None;
            let model = result?;
            self.joints = vec![Mat4::IDENTITY; model.joints.len()];
            self.model = Some(model);
        }
        Ok(())
    }

    /// Moves the prop to `bone`, a matrix in the character's model space.
    pub(super) fn update(&mut self, bone: Mat4, gpu: Option<&Graphics>) -> Result<()> {
        let Some(model) = self.model.as_mut() else {
            return Ok(());
        };
        let attach = bone * self.config.transform();
        for (matrix, &(node, inverse)) in self.joints.iter_mut().zip(&model.joints) {
            *matrix = attach * model.rig.rest[node] * inverse;
        }
        self.bounds.clear();
        self.bounds.extend(model.meshes.iter().filter_map(|mesh| {
            mesh.joint_bounds
                .iter()
                .map(|&(joint, bounds)| bounds.transformed(self.joints[joint], Vec3::ZERO))
                .reduce(Bounds::union)
        }));
        let Some(gpu) = gpu else { return Ok(()) };
        if self.gpu.is_none() {
            self.gpu = Some(GpuModel::upload(gpu, model)?);
            for mesh in &mut model.meshes {
                mesh.vertices = Vec::new();
                mesh.indices = Vec::new();
                mesh.morphs = Vec::new();
            }
        }
        if let Some(data) = &mut self.gpu {
            let morphs: Vec<_> = model
                .meshes
                .iter()
                .map(|mesh| mesh.weights.clone())
                .collect();
            data.update(&gpu.queue, &self.joints, &morphs, &model.materials);
        }
        Ok(())
    }
}
