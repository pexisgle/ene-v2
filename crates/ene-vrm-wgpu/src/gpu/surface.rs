use super::{
    Graphics, binding, group,
    model::init,
    pipeline::{DEPTH, Key, Pipelines},
};
use crate::{
    character::Character,
    desktop::{Output, Placement},
};
use anyhow::{Context, Result, ensure};
use bytemuck::cast_slice;
use gltf::material::AlphaMode;
use wgpu::*;

pub(crate) struct Target {
    surface: Surface<'static>,
    config: SurfaceConfiguration,
    frame: DrawPass,
    depth: Option<TextureView>,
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
            depth: None,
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
        if frame.draws.is_empty() && !self.drawn && !resized {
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
        let texture = match self.surface.get_current_texture() {
            CurrentSurfaceTexture::Success(texture)
            | CurrentSurfaceTexture::Suboptimal(texture) => texture,
            CurrentSurfaceTexture::Outdated => {
                self.configure(gpu);
                return Ok(());
            }
            CurrentSurfaceTexture::Occluded | CurrentSurfaceTexture::Timeout => return Ok(()),
            CurrentSurfaceTexture::Lost | CurrentSurfaceTexture::Validation => {
                anyhow::bail!("avatar surface was lost")
            }
        };

        let view = texture
            .texture
            .create_view(&TextureViewDescriptor::default());
        let attachments = Attachments {
            color: &view,
            depth: self.depth.as_ref(),
        };
        self.frame.draw(gpu, attachments, &mut frame, time);
        self.drawn = !frame.draws.is_empty();
        gpu.queue.present(texture);
        Ok(())
    }

    fn configure(&mut self, gpu: &Graphics) {
        self.surface.configure(&gpu.device, &self.config);
        self.depth = Some(depth(&gpu.device, self.config.width, self.config.height));
        self.drawn = true;
    }
}

struct DrawPass {
    pipelines: Pipelines,
    camera: Buffer,
    camera_group: BindGroup,
    encode_srgb: f32,
}

#[derive(Clone, Copy)]
struct Attachments<'a> {
    color: &'a TextureView,
    depth: Option<&'a TextureView>,
}

impl DrawPass {
    fn new(gpu: &Graphics, format: TextureFormat) -> Self {
        let camera = init(
            &gpu.device,
            "overlay camera",
            BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            &[0; 32],
        );
        let camera_group = group(&gpu.device, &gpu.view, &[binding(0, &camera)]);
        Self {
            pipelines: Pipelines::new(format),
            camera,
            camera_group,
            encode_srgb: f32::from(!format.is_srgb()),
        }
    }

    fn draw(&mut self, gpu: &Graphics, target: Attachments<'_>, frame: &mut Frame<'_>, time: f32) {
        gpu.queue.write_buffer(
            &self.camera,
            0,
            cast_slice(&[
                frame.output.size.x,
                frame.output.size.y,
                time,
                frame.front,
                self.encode_srgb,
                0.,
                0.,
                0.,
            ]),
        );
        for (actor, placement) in &frame.placements {
            let origin = placement.origin - frame.output.origin;
            gpu.queue.write_buffer(
                &actor.placement,
                0,
                cast_slice(&[origin.x, origin.y, placement.scale, placement.depth]),
            );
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
            depth_stencil_attachment: target.depth.map(|view| RenderPassDepthStencilAttachment {
                view,
                depth_ops: Some(Operations {
                    load: LoadOp::Clear(1.),
                    store: StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        pass.set_bind_group(0, &self.camera_group, &[]);
        let mut avatar = None;
        for draw in &frame.draws {
            if avatar != Some(draw.actor) {
                pass.set_bind_group(1, &draw.gpu.pose, &[]);
                avatar = Some(draw.actor);
            }
            let shape = &draw.gpu.meshes[draw.index];
            let material = &draw.gpu.materials[draw.slot];
            pass.set_bind_group(2, &shape.group, &[]);
            pass.set_bind_group(3, &material.group, &[]);
            pass.set_vertex_buffer(0, shape.vertices.slice(..));
            pass.set_index_buffer(shape.indices.slice(..), IndexFormat::Uint32);
            pass.set_pipeline(self.pipelines.get(gpu, Key::new(draw.material, false)));
            pass.draw_indexed(0..shape.index_count, 0, 0..1);
            if draw.material.outline_width > 0. {
                pass.set_pipeline(self.pipelines.get(gpu, Key::new(draw.material, true)));
                pass.draw_indexed(0..shape.index_count, 0, 0..1);
            }
        }
        drop(pass);
        let _submission = gpu.queue.submit([encoder.finish()]);
    }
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

struct Frame<'a> {
    output: &'a Output,
    draws: Vec<Draw<'a>>,
    placements: Vec<(&'a super::GpuModel, Placement)>,
    front: f32,
}

impl<'a> Frame<'a> {
    fn new(output: &'a Output, characters: &'a [Character], active: bool) -> Self {
        let mut frame = Self {
            output,
            draws: Vec::new(),
            placements: Vec::new(),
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
        })
        .create_view(&TextureViewDescriptor::default())
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
