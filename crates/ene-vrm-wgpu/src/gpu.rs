//! A wgpu device shared by the overlay surfaces on one renderer thread.

mod model;
mod particles;
mod pipeline;
mod surface;

pub(crate) use model::GpuModel;
pub use particles::check_shader;
pub(crate) use particles::{GpuParticles, ParticleInstance};
pub use surface::Target;

use crate::asset::Slot;
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use wgpu::*;

const SHADER: &str = concat!(
    include_str!("gpu/stage.wgsl"),
    include_str!("gpu/shader.wgsl")
);

#[derive(Debug)]
pub struct Graphics {
    pub device: Device,
    pub queue: Queue,
    pub adapter: Adapter,
    view: BindGroupLayout,
    avatar: BindGroupLayout,
    shape: BindGroupLayout,
    material: BindGroupLayout,
    particles: BindGroupLayout,
    shader: ShaderModule,
    pipeline_layout: PipelineLayout,
    particle_layout: PipelineLayout,
    white: Texture,
    /// Samplers are immutable GPU objects, so one per distinct glTF sampler
    /// description is enough for every material in the scene.
    samplers: Mutex<HashMap<[u32; 4], Sampler>>,
    lost: Arc<AtomicBool>,
}

pub fn instance() -> Instance {
    let mut desc = InstanceDescriptor::new_without_display_handle();
    #[cfg(windows)]
    {
        desc.backends = Backends::DX12;
        desc.backend_options.dx12.presentation_system = Dx12SwapchainKind::DxgiFromVisual;
    }
    #[cfg(target_os = "linux")]
    {
        // Both native window routes can present on Vulkan. EGL needs the
        // display at instance creation, which the layer shell owns separately.
        desc.backends = Backends::VULKAN;
    }
    Instance::new(desc.with_env())
}

impl Graphics {
    pub fn open(instance: &Instance, surface: Option<&Surface<'_>>) -> Result<Self> {
        // Vulkan and DX12 resolve wgpu's initialization and error scopes during
        // the native call, so blocking on these futures returns at once.
        let adapter = pollster::block_on(instance.request_adapter(&RequestAdapterOptions {
            compatible_surface: surface,
            power_preference: PowerPreference::LowPower,
            ..Default::default()
        }))
        .context("no wgpu adapter for the avatar overlay")?;
        let available = adapter.limits();
        let limits = Limits {
            max_texture_dimension_2d: available.max_texture_dimension_2d.min(8192),
            max_buffer_size: available.max_buffer_size.min(512 * 1024 * 1024),
            max_storage_buffer_binding_size: available
                .max_storage_buffer_binding_size
                .min(256 * 1024 * 1024),
            ..Limits::default().using_resolution(available)
        };
        // Some adapters expose a smaller 3D/array texture budget than the
        // defaults. This renderer only creates 2D textures.
        let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
            label: Some("avatar"),
            required_limits: limits,
            memory_hints: MemoryHints::MemoryUsage,
            ..Default::default()
        }))?;
        let lost = Arc::new(AtomicBool::new(false));
        let flag = lost.clone();
        device.set_device_lost_callback(move |reason, message| {
            if reason != DeviceLostReason::Destroyed {
                tracing::warn!(?reason, %message, "avatar graphics device lost");
                flag.store(true, Ordering::Relaxed);
            }
        });
        checked(&device.clone(), ErrorFilter::Validation, || {
            Self::new(adapter, device, queue, lost)
        })
    }

    fn new(adapter: Adapter, device: Device, queue: Queue, lost: Arc<AtomicBool>) -> Self {
        let vertex = ShaderStages::VERTEX;
        let both = vertex | ShaderStages::FRAGMENT;
        let view = layout(&device, "overlay camera", &[buffer(0, both, false)]);
        let avatar = layout(
            &device,
            "avatar pose",
            &[
                buffer(0, vertex, true),
                buffer(1, vertex, true),
                buffer(2, vertex, false),
            ],
        );
        let shape = layout(
            &device,
            "avatar morph targets",
            &[buffer(0, vertex, true), buffer(1, vertex, false)],
        );
        let mut entries = vec![buffer(0, both, false)];
        for (i, slot) in (0..).zip(Slot::ALL) {
            let visibility = match slot {
                Slot::ScrollMask => both,
                Slot::OutlineWidth => vertex,
                _ => ShaderStages::FRAGMENT,
            };
            entries.extend([
                BindGroupLayoutEntry {
                    binding: i * 2 + 1,
                    visibility,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: true },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: i * 2 + 2,
                    visibility,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                    count: None,
                },
            ]);
        }
        let material = layout(&device, "avatar material", &entries);
        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("avatar"),
            bind_group_layouts: &[Some(&view), Some(&avatar), Some(&shape), Some(&material)],
            immediate_size: 0,
        });
        let particles = layout(
            &device,
            "particles",
            &[buffer(0, vertex, true), buffer(1, vertex, false)],
        );
        let particle_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("particles"),
            bind_group_layouts: &[Some(&view), Some(&particles)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("VRM skinning and materials"),
            source: ShaderSource::Wgsl(SHADER.into()),
        });
        let white = model::texture(&device, &queue, 1, 1, &[255; 4]);
        Self {
            device,
            queue,
            adapter,
            view,
            avatar,
            shape,
            material,
            particles,
            shader,
            pipeline_layout,
            particle_layout,
            white,
            samplers: Mutex::new(HashMap::new()),
            lost,
        }
    }

    pub fn available(&self) -> Result<()> {
        anyhow::ensure!(
            !self.lost.load(Ordering::Relaxed),
            "avatar graphics device was lost"
        );
        Ok(())
    }
}

/// What `create` made, unless the GPU found an error of this kind in it.
fn checked<T>(device: &Device, kind: ErrorFilter, create: impl FnOnce() -> T) -> Result<T> {
    let scope = device.push_error_scope(kind);
    let created = create();
    // Vulkan and DX12 report errors during the call, so this returns at once.
    match pollster::block_on(scope.pop()) {
        Some(error) => anyhow::bail!("{error}"),
        None => Ok(created),
    }
}

fn buffer(binding: u32, visibility: ShaderStages, storage: bool) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility,
        count: None,
        ty: BindingType::Buffer {
            ty: if storage {
                BufferBindingType::Storage { read_only: true }
            } else {
                BufferBindingType::Uniform
            },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
    }
}

fn layout(device: &Device, label: &str, entries: &[BindGroupLayoutEntry]) -> BindGroupLayout {
    device.create_bind_group_layout(&BindGroupLayoutDescriptor {
        label: Some(label),
        entries,
    })
}

fn group(device: &Device, layout: &BindGroupLayout, entries: &[BindGroupEntry<'_>]) -> BindGroup {
    device.create_bind_group(&BindGroupDescriptor {
        label: None,
        layout,
        entries,
    })
}

fn binding(binding: u32, buffer: &Buffer) -> BindGroupEntry<'_> {
    BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}
