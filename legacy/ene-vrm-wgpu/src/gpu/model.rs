//! A character's meshes, materials and textures on the GPU.

use super::{Graphics, binding, checked, group};
use crate::asset::{Face, Map, Material, Mesh, Model, OutlineMode, Sampler, Shading, Slot};
use anyhow::{Result, ensure};
use bytemuck::{Pod, Zeroable, bytes_of, cast_slice};
use glam::{Mat3, Mat4, Vec3};
use gltf::{
    material::AlphaMode,
    texture::{MagFilter, MinFilter, WrappingMode},
};
use std::sync::PoisonError;
use wgpu::{
    util::{BufferInitDescriptor, DeviceExt, TextureDataOrder},
    *,
};

pub(crate) struct GpuModel {
    pub(super) meshes: Vec<Shape>,
    pub(super) materials: Vec<GpuMaterial>,
    pub pose: BindGroup,
    pub placement: Buffer,
    joints: Buffer,
    weights: Buffer,
    joint_data: Vec<SkinMatrix>,
    weight_data: Vec<f32>,
}

pub(super) struct Shape {
    pub vertices: Buffer,
    pub indices: Buffer,
    pub group: BindGroup,
    pub index_count: u32,
}

pub(super) struct GpuMaterial {
    pub group: BindGroup,
    data: Buffer,
    previous: MaterialData,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SkinMatrix {
    position: [[f32; 4]; 4],
    normal: [[f32; 4]; 3],
}

/// A material as `Material` in the shader reads it.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct MaterialData {
    base: [f32; 4],
    emission: [f32; 3],
    cutoff: f32,
    shade: [f32; 3],
    shift: f32,
    matcap: [f32; 3],
    toony: f32,
    rim: [f32; 3],
    rim_power: f32,
    outline: [f32; 3],
    outline_width: f32,
    rim_lift: f32,
    rim_mix: f32,
    outline_mix: f32,
    outline_on_screen: u32,
    scroll: [f32; 2],
    spin: f32,
    shift_scale: f32,
    metallic: f32,
    roughness: f32,
    normal_scale: f32,
    occlusion_strength: f32,
    shading: u32,
    alpha: u32,
    textures: u32,
    second_uv: u32,
    uv: [[[f32; 4]; 3]; Slot::ALL.len()],
}

impl GpuModel {
    /// Moves the geometry and the textures of `model` to the GPU, which draws
    /// them from there.
    pub(crate) fn upload(gpu: &Graphics, model: &mut Model) -> Result<Self> {
        let device = &gpu.device;
        let limits = device.limits();
        let total_weights: usize = model.meshes.iter().map(|mesh| mesh.weights.len()).sum();
        ensure!(
            total_weights as u64 * 4 <= limits.max_storage_buffer_binding_size
                && std::mem::size_of_val(model.joints.as_slice()) as u64 <= limits.max_buffer_size
                && model.joints.len() as u64 * std::mem::size_of::<SkinMatrix>() as u64
                    <= limits.max_storage_buffer_binding_size,
            "VRM pose exceeds GPU buffer limits"
        );
        for mesh in &model.meshes {
            ensure!(
                std::mem::size_of_val(mesh.vertices.as_slice()) as u64 <= limits.max_buffer_size
                    && std::mem::size_of_val(mesh.indices.as_slice()) as u64
                        <= limits.max_buffer_size
                    && std::mem::size_of_val(mesh.morphs.as_slice()) as u64
                        <= limits.max_storage_buffer_binding_size,
                "VRM mesh exceeds GPU buffer limits"
            );
        }
        ensure!(
            model
                .images
                .iter()
                .all(|image| image.width().max(image.height()) <= limits.max_texture_dimension_2d),
            "VRM texture exceeds GPU dimensions"
        );

        checked(device, ErrorFilter::Validation, || {
            checked(device, ErrorFilter::OutOfMemory, || {
                Self::create(gpu, model, total_weights)
            })
        })?
    }

    fn create(gpu: &Graphics, model: &mut Model, total_weights: usize) -> Self {
        let device = &gpu.device;
        let dynamic = BufferUsages::COPY_DST;
        let storage = BufferUsages::STORAGE;
        let joint_data = vec![SkinMatrix::zeroed(); model.joints.len()];
        let weight_data = vec![0.; total_weights.max(1)];
        let joints = init(
            device,
            "joint matrices",
            storage | dynamic,
            cast_slice(&joint_data),
        );
        let weights = init(
            device,
            "expression morph weights",
            storage | dynamic,
            cast_slice(&weight_data),
        );
        let placement = init(
            device,
            "avatar placement",
            BufferUsages::UNIFORM | dynamic,
            &[0; 16],
        );
        let pose = group(
            device,
            &gpu.avatar,
            &[
                binding(0, &joints),
                binding(1, &weights),
                binding(2, &placement),
            ],
        );
        let mut first_weight = 0;
        let meshes = model
            .meshes
            .iter_mut()
            .map(|mesh| {
                let shape = Shape::upload(gpu, mesh, first_weight);
                first_weight += mesh.weights.len() as u32;
                mesh.vertices = Vec::new();
                mesh.indices = Vec::new();
                mesh.morphs = Vec::new();
                shape
            })
            .collect();
        let textures: Vec<_> = model
            .images
            .drain(..)
            .map(|image| {
                texture(
                    device,
                    &gpu.queue,
                    image.width(),
                    image.height(),
                    image.as_raw(),
                )
            })
            .collect();
        let materials = model
            .materials
            .iter()
            .map(|material| GpuMaterial::upload(gpu, material, &textures))
            .collect();
        Self {
            meshes,
            materials,
            pose,
            placement,
            joints,
            weights,
            joint_data,
            weight_data,
        }
    }

    pub(crate) fn update(&mut self, queue: &Queue, joints: &[Mat4], face: &Face) {
        for (dst, &position) in self.joint_data.iter_mut().zip(joints) {
            let linear = Mat3::from_mat4(position);
            let normal = if linear.determinant().abs() > f32::EPSILON {
                linear.inverse().transpose()
            } else {
                linear
            };
            *dst = SkinMatrix {
                position: position.to_cols_array_2d(),
                normal: columns(normal),
            };
        }
        for (dst, &weight) in self
            .weight_data
            .iter_mut()
            .zip(face.morphs.iter().flatten())
        {
            *dst = weight;
        }
        queue.write_buffer(&self.joints, 0, cast_slice(&self.joint_data));
        queue.write_buffer(&self.weights, 0, cast_slice(&self.weight_data));
        for (gpu, material) in self.materials.iter_mut().zip(&face.materials) {
            let data = MaterialData::from(material);
            if data != gpu.previous {
                queue.write_buffer(&gpu.data, 0, bytes_of(&data));
                gpu.previous = data;
            }
        }
    }
}

impl Shape {
    fn upload(gpu: &Graphics, mesh: &Mesh, first_weight: u32) -> Self {
        let device = &gpu.device;
        let vertices = init(
            device,
            "VRM vertices",
            BufferUsages::VERTEX,
            cast_slice(&mesh.vertices),
        );
        let indices = init(
            device,
            "VRM indices",
            BufferUsages::INDEX,
            cast_slice(&mesh.indices),
        );
        let morphs = init(
            device,
            "VRM morph deltas",
            BufferUsages::STORAGE,
            if mesh.morphs.is_empty() {
                &[0; 32]
            } else {
                cast_slice(&mesh.morphs)
            },
        );
        let shape = [
            mesh.vertices.len() as u32,
            first_weight,
            mesh.weights.len() as u32,
            0,
        ];
        let settings = init(
            device,
            "VRM morph range",
            BufferUsages::UNIFORM,
            bytes_of(&shape),
        );
        let group = group(
            device,
            &gpu.shape,
            &[binding(0, &morphs), binding(1, &settings)],
        );
        Self {
            vertices,
            indices,
            group,
            index_count: mesh.indices.len() as u32,
        }
    }
}

impl GpuMaterial {
    fn upload(gpu: &Graphics, material: &Material, textures: &[Texture]) -> Self {
        let device = &gpu.device;
        let previous = MaterialData::from(material);
        let data = init(
            device,
            "VRM material parameters",
            BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            bytes_of(&previous),
        );
        let bound = Slot::ALL.map(|slot| {
            let source = material.map(slot).texture;
            let texture = source.map_or(&gpu.white, |texture| &textures[texture.image]);
            let view = texture.create_view(&TextureViewDescriptor {
                format: Some(if slot.holds_color() {
                    TextureFormat::Rgba8UnormSrgb
                } else {
                    TextureFormat::Rgba8Unorm
                }),
                ..Default::default()
            });
            let sampler = source.map_or_else(Sampler::default, |texture| texture.sampler);
            (view, gpu.sampler(sampler))
        });
        let mut entries = vec![binding(0, &data)];
        for (i, (view, sampler)) in (0..).zip(&bound) {
            entries.extend([
                BindGroupEntry {
                    binding: i * 2 + 1,
                    resource: BindingResource::TextureView(view),
                },
                BindGroupEntry {
                    binding: i * 2 + 2,
                    resource: BindingResource::Sampler(sampler),
                },
            ]);
        }
        Self {
            group: group(device, &gpu.material, &entries),
            data,
            previous,
        }
    }
}

impl From<&Material> for MaterialData {
    fn from(material: &Material) -> Self {
        let toon = &material.toon;
        let slots = |holds: fn(&Map) -> bool| {
            let held = Slot::ALL.map(|slot| u32::from(holds(material.map(slot))) << slot as u32);
            held.into_iter().sum()
        };
        Self {
            base: material.base.to_array(),
            emission: (material.emission * material.emission_strength).to_array(),
            cutoff: material.cutoff,
            shade: toon.shade.to_array(),
            shift: toon.shift,
            matcap: toon.matcap.to_array(),
            toony: toon.toony,
            rim: toon.rim.to_array(),
            rim_power: toon.rim_power,
            outline: toon.outline.to_array(),
            outline_width: toon.outline_width,
            rim_lift: toon.rim_lift,
            rim_mix: toon.rim_mix,
            outline_mix: toon.outline_mix,
            outline_on_screen: u32::from(toon.outline_mode == OutlineMode::ScreenCoordinates),
            scroll: [toon.scroll_x, toon.scroll_y],
            spin: toon.spin,
            shift_scale: material.map(Slot::ShadingShift).scale,
            metallic: material.metallic,
            roughness: material.roughness,
            normal_scale: material.map(Slot::Normal).scale,
            occlusion_strength: material.map(Slot::Occlusion).scale,
            shading: match material.shading {
                Shading::Standard => 0,
                Shading::Unlit => 1,
                Shading::Toon => 2,
            },
            alpha: match material.alpha {
                AlphaMode::Opaque => 0,
                AlphaMode::Mask => 1,
                AlphaMode::Blend => 2,
            },
            textures: slots(|map| map.texture.is_some()),
            second_uv: slots(|map| map.uv == 1),
            uv: Slot::ALL.map(|slot| columns(material.map(slot).transform)),
        }
    }
}

fn columns(matrix: Mat3) -> [[f32; 4]; 3] {
    [matrix.x_axis, matrix.y_axis, matrix.z_axis].map(|column: Vec3| column.extend(0.).to_array())
}

pub(super) fn init(device: &Device, label: &str, usage: BufferUsages, contents: &[u8]) -> Buffer {
    device.create_buffer_init(&BufferInitDescriptor {
        label: Some(label),
        contents,
        usage,
    })
}

pub(super) fn texture(
    device: &Device,
    queue: &Queue,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> Texture {
    device.create_texture_with_data(
        queue,
        &TextureDescriptor {
            label: Some("VRM texture"),
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[TextureFormat::Rgba8UnormSrgb],
            texture_binding_view_dimension: None,
        },
        TextureDataOrder::LayerMajor,
        pixels,
    )
}

impl Graphics {
    /// Returns the cached sampler for `sampler`, creating it on first use.
    pub(super) fn sampler(&self, sampler: Sampler) -> wgpu::Sampler {
        let mut samplers = self.samplers.lock().unwrap_or_else(PoisonError::into_inner);
        let device = &self.device;
        samplers
            .entry([
                sampler.mag as u32,
                sampler.min as u32,
                sampler.u as u32,
                sampler.v as u32,
            ])
            .or_insert_with(|| create_sampler(device, sampler))
            .clone()
    }
}

fn create_sampler(device: &Device, sampler: Sampler) -> wgpu::Sampler {
    let address = |mode| match mode {
        WrappingMode::ClampToEdge => AddressMode::ClampToEdge,
        WrappingMode::MirroredRepeat => AddressMode::MirrorRepeat,
        WrappingMode::Repeat => AddressMode::Repeat,
    };
    let min_filter = match sampler.min {
        MinFilter::Nearest | MinFilter::NearestMipmapNearest | MinFilter::NearestMipmapLinear => {
            FilterMode::Nearest
        }
        _ => FilterMode::Linear,
    };
    let mipmap_filter = match sampler.min {
        MinFilter::NearestMipmapLinear | MinFilter::LinearMipmapLinear => MipmapFilterMode::Linear,
        _ => MipmapFilterMode::Nearest,
    };
    device.create_sampler(&SamplerDescriptor {
        address_mode_u: address(sampler.u),
        address_mode_v: address(sampler.v),
        mag_filter: if sampler.mag == MagFilter::Nearest {
            FilterMode::Nearest
        } else {
            FilterMode::Linear
        },
        min_filter,
        mipmap_filter,
        ..Default::default()
    })
}
