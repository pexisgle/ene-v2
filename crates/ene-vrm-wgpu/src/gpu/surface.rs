use super::{
    Graphics, binding, group,
    model::init,
    particles::{GpuParticles, ParticlePipelines},
    pipeline::{DEPTH, Key, Pipelines},
};
use crate::{Output, Placement, character::Character};
use anyhow::{Context, Result, ensure};
use bytemuck::{Pod, Zeroable, bytes_of, cast_slice};
use gltf::material::AlphaMode;
use wgpu::*;

#[derive(Debug)]
pub struct Target {
    surface: Surface<'static>,
    config: SurfaceConfiguration,
    frame: DrawPass,
    depth: TextureView,
    drawn: bool,
}

impl Target {
    pub fn new(gpu: &Graphics, surface: Surface<'static>) -> Result<Self> {
        let caps = surface.get_capabilities(&gpu.adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|format| {
                matches!(
                    format,
                    TextureFormat::Bgra8Unorm | TextureFormat::Rgba8Unorm
                )
            })
            .or_else(|| caps.formats.first().copied())
            .context("avatar surface has no supported format")?;
        let alpha_mode = [
            CompositeAlphaMode::PreMultiplied,
            CompositeAlphaMode::Inherit,
            CompositeAlphaMode::Auto,
            CompositeAlphaMode::Opaque,
        ]
        .into_iter()
        .find(|mode| caps.alpha_modes.contains(mode))
        .or_else(|| caps.alpha_modes.first().copied())
        .context("avatar surface has no supported alpha mode")?;
        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format,
            width: 0,
            height: 0,
            alpha_mode,
            present_mode: PresentMode::AutoNoVsync,
            desired_maximum_frame_latency: 2,
            view_formats: Vec::new(),
            color_space: SurfaceColorSpace::Auto,
        };
        Ok(Self {
            surface,
            config,
            frame: DrawPass::new(gpu, format),
            depth: depth(&gpu.device, 1, 1),
            drawn: true,
        })
    }

    pub fn render(
        &mut self,
        gpu: &Graphics,
        output: &Output,
        characters: &[Character],
        active: bool,
        time: f32,
    ) -> Result<()> {
        let Some([width, height]) = output.buffer_size() else {
            return Ok(());
        };
        let resized = self.config.width != width || self.config.height != height;
        let mut frame = Frame::new(output, characters, active);
        if frame.empty() && !self.drawn && !resized {
            return Ok(());
        }
        if resized {
            ensure!(
                width.max(height) <= gpu.device.limits().max_texture_dimension_2d,
                "avatar surface exceeds GPU texture dimensions"
            );
            self.config.width = width;
            self.config.height = height;
            self.configure(gpu);
        }
        let (texture, suboptimal) = match self.surface.get_current_texture() {
            // The presented image is still usable; reconfigure once it is
            // handed back to the swap chain.
            CurrentSurfaceTexture::Success(texture) => (texture, false),
            CurrentSurfaceTexture::Suboptimal(texture) => (texture, true),
            CurrentSurfaceTexture::Outdated | CurrentSurfaceTexture::Lost => {
                self.configure(gpu);
                return Ok(());
            }
            CurrentSurfaceTexture::Occluded | CurrentSurfaceTexture::Timeout => return Ok(()),
            CurrentSurfaceTexture::Validation => {
                anyhow::bail!("avatar surface failed validation")
            }
        };

        let view = texture
            .texture
            .create_view(&TextureViewDescriptor::default());
        let attachments = Attachments {
            color: &view,
            depth: &self.depth,
        };
        self.frame.draw(gpu, attachments, &mut frame, time);
        self.drawn = !frame.empty();
        gpu.queue.present(texture);
        if suboptimal {
            self.configure(gpu);
        }
        Ok(())
    }

    fn configure(&mut self, gpu: &Graphics) {
        self.surface.configure(&gpu.device, &self.config);
        self.depth = depth(&gpu.device, self.config.width, self.config.height);
        self.drawn = true;
    }
}

#[derive(Debug)]
struct DrawPass {
    pipelines: Pipelines,
    particles: ParticlePipelines,
    camera: Buffer,
    camera_group: BindGroup,
    encode_srgb: f32,
}

/// Camera state shared by every avatar draw, matching `View` in the shader.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ViewUniform {
    size: [f32; 2],
    time: f32,
    front: f32,
    encode_srgb: f32,
    _padding: [f32; 3],
}

#[derive(Clone, Copy)]
struct Attachments<'a> {
    color: &'a TextureView,
    depth: &'a TextureView,
}

impl DrawPass {
    fn new(gpu: &Graphics, format: TextureFormat) -> Self {
        let camera = init(
            &gpu.device,
            "overlay camera",
            BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            bytes_of(&ViewUniform::zeroed()),
        );
        let camera_group = group(&gpu.device, &gpu.view, &[binding(0, &camera)]);
        Self {
            pipelines: Pipelines::new(format),
            particles: ParticlePipelines::new(format),
            camera,
            camera_group,
            encode_srgb: f32::from(!format.has_srgb_suffix()),
        }
    }

    fn draw(&mut self, gpu: &Graphics, target: Attachments<'_>, frame: &mut Frame<'_>, time: f32) {
        gpu.queue.write_buffer(
            &self.camera,
            0,
            bytes_of(&ViewUniform {
                size: frame.output.size.to_array(),
                time,
                front: frame.front,
                encode_srgb: self.encode_srgb,
                _padding: [0.; 3],
            }),
        );
        let place = |buffer: &Buffer, placement: &Placement| {
            let origin = placement.origin - frame.output.origin;
            gpu.queue.write_buffer(
                buffer,
                0,
                cast_slice(&[origin.x, origin.y, placement.scale, placement.depth]),
            );
        };
        for (actor, placement) in &frame.placements {
            place(&actor.placement, placement);
        }
        for sparks in &frame.sparks {
            place(&sparks.gpu.placement, &sparks.placement);
        }
        frame.draws.sort_by(|a, b| {
            a.blend
                .cmp(&b.blend)
                .then(a.queue.cmp(&b.queue))
                .then(a.z.total_cmp(&b.z))
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&CommandEncoderDescriptor {
                label: Some("avatar overlay"),
            });
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            color_attachments: &[Some(RenderPassColorAttachment {
                view: target.color,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(Color::TRANSPARENT),
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: target.depth,
                depth_ops: Some(Operations {
                    load: LoadOp::Clear(1.),
                    store: StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        pass.set_bind_group(0, &self.camera_group, &[]);
        // Outlines are expanded back faces, so every one of them is drawn
        // before any body. A blended body without depth writes then always
        // covers its own outline instead of racing a later outline draw.
        let mut avatar = None;
        for draw in &frame.draws {
            if draw.material.outline_width <= 0. {
                continue;
            }
            bind(&mut pass, draw, &mut avatar);
            pass.set_pipeline(self.pipelines.get(gpu, Key::new(draw.material, true)));
            pass.draw_indexed(0..draw.gpu.meshes[draw.index].index_count, 0, 0..1);
        }
        for draw in &frame.draws {
            bind(&mut pass, draw, &mut avatar);
            pass.set_pipeline(self.pipelines.get(gpu, Key::new(draw.material, false)));
            pass.draw_indexed(0..draw.gpu.meshes[draw.index].index_count, 0, 0..1);
        }
        // Particles blend over everything and write no depth, so they come last.
        for sparks in &frame.sparks {
            let Some(pipeline) = self.particles.get(gpu, sparks.shader) else {
                continue;
            };
            pass.set_pipeline(pipeline);
            pass.set_bind_group(1, &sparks.gpu.group, &[]);
            pass.draw(0..6, 0..sparks.count);
        }
        drop(pass);
        let _submission = gpu.queue.submit([encoder.finish()]);
    }
}

/// Binds the avatar, morph target and material state of one draw.
fn bind(pass: &mut RenderPass<'_>, draw: &Draw<'_>, avatar: &mut Option<u64>) {
    if *avatar != Some(draw.actor) {
        pass.set_bind_group(1, &draw.gpu.pose, &[]);
        *avatar = Some(draw.actor);
    }
    let shape = &draw.gpu.meshes[draw.index];
    pass.set_bind_group(2, &shape.group, &[]);
    pass.set_bind_group(3, &draw.gpu.materials[draw.slot].group, &[]);
    pass.set_vertex_buffer(0, shape.vertices.slice(..));
    pass.set_index_buffer(shape.indices.slice(..), IndexFormat::Uint32);
}

struct Draw<'a> {
    actor: u64,
    index: usize,
    slot: usize,
    material: &'a crate::asset::Material,
    gpu: &'a super::GpuModel,
    blend: bool,
    queue: i32,
    z: f32,
}

/// The live particles of one emitter.
struct Sparks<'a> {
    gpu: &'a GpuParticles,
    count: u32,
    shader: Option<&'a str>,
    placement: Placement,
}

struct Frame<'a> {
    output: &'a Output,
    draws: Vec<Draw<'a>>,
    placements: Vec<(&'a super::GpuModel, Placement)>,
    sparks: Vec<Sparks<'a>>,
    front: f32,
}

impl<'a> Frame<'a> {
    fn new(output: &'a Output, characters: &'a [Character], active: bool) -> Self {
        let mut frame = Self {
            output,
            draws: Vec::new(),
            placements: Vec::new(),
            sparks: Vec::new(),
            front: 0.,
        };
        if active {
            for character in characters {
                if let Some(placement) = character.placement {
                    frame.front = frame.front.max(placement.depth);
                    frame.add(character, placement);
                }
            }
        }
        frame
    }

    fn empty(&self) -> bool {
        self.draws.is_empty() && self.sparks.is_empty()
    }

    fn add(&mut self, character: &'a Character, placement: Placement) {
        let Some(avatar) = &character.avatar else {
            return;
        };
        let Some(gpu) = &avatar.gpu else { return };
        let previous = self.draws.len();
        for (index, (mesh, bounds)) in avatar.model.meshes.iter().zip(&avatar.bounds).enumerate() {
            if placement.region(self.output, *bounds).is_none() {
                continue;
            }
            let material = &avatar.face.materials[mesh.material];
            self.draws.push(Draw {
                actor: character.key,
                index,
                slot: mesh.material,
                material,
                gpu,
                blend: material.alpha == AlphaMode::Blend,
                queue: material.queue,
                z: placement.depth + (bounds.min.z + bounds.max.z) * 0.5 * placement.scale,
            });
        }
        if self.draws.len() != previous {
            self.placements.push((gpu, placement));
        }
        for prop in &character.props {
            let (Some(model), Some(gpu)) = (&prop.model, &prop.gpu) else {
                continue;
            };
            let previous = self.draws.len();
            for (index, (mesh, bounds)) in model.meshes.iter().zip(&prop.bounds).enumerate() {
                if placement.region(self.output, *bounds).is_none() {
                    continue;
                }
                let material = &model.materials[mesh.material];
                self.draws.push(Draw {
                    actor: prop.key,
                    index,
                    slot: mesh.material,
                    material,
                    gpu,
                    blend: material.alpha == AlphaMode::Blend,
                    queue: material.queue,
                    z: placement.depth + (bounds.min.z + bounds.max.z) * 0.5 * placement.scale,
                });
            }
            if self.draws.len() != previous {
                self.placements.push((gpu, placement));
            }
        }
        self.sparks
            .extend(character.emitters.iter().filter_map(|emitter| {
                Some(Sparks {
                    gpu: emitter.gpu.as_ref()?,
                    count: u32::try_from(emitter.instances.len())
                        .ok()
                        .filter(|&n| n > 0)?,
                    shader: emitter.config.shader.as_deref(),
                    placement,
                })
            }));
    }
}

fn depth(device: &Device, width: u32, height: u32) -> TextureView {
    device
        .create_texture(&TextureDescriptor {
            label: Some("overlay depth"),
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: DEPTH,
            usage: TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
        .create_view(&TextureViewDescriptor::default())
}
