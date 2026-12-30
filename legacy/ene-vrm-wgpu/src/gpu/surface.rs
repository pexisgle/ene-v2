//! One output, and the pass that draws the characters on it.

use super::{
    GpuModel, Graphics, binding, group,
    model::init,
    particles::{GpuParticles, ParticlePipelines},
    pipeline::{DEPTH, Key, Pipelines},
};
use crate::{
    Output, Placement,
    asset::Material,
    character::{Character, Figure},
};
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

    /// Draws `characters` on this output. Without any, what was drawn is cleared.
    pub fn render<'a>(
        &mut self,
        gpu: &Graphics,
        output: &'a Output,
        characters: impl Iterator<Item = &'a Character>,
        time: f32,
    ) -> Result<()> {
        let Some([width, height]) = output.buffer_size() else {
            return Ok(());
        };
        let resized = self.config.width != width || self.config.height != height;
        let mut frame = Frame::new(output, characters);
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
    encode_srgb: u32,
}

/// The output that is drawn, as `View` in the shaders reads it.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ViewUniform {
    size: [f32; 2],
    time: f32,
    front: f32,
    encode_srgb: u32,
    _padding: [u32; 3],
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
            encode_srgb: u32::from(!format.has_srgb_suffix()),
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
                _padding: [0; 3],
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
        for (model, placement) in &frame.placements {
            place(&model.placement, placement);
        }
        for sparks in &frame.sparks {
            place(&sparks.gpu.placement, &sparks.placement);
        }
        frame.draws.sort_by(Draw::order);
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
        let outlined = frame.draws.iter().filter(|draw| draw.material.outlined());
        let passes = outlined
            .map(|draw| (draw, true))
            .chain(frame.draws.iter().map(|draw| (draw, false)));
        let mut bound: Option<&GpuModel> = None;
        for (draw, outline) in passes {
            if !bound.is_some_and(|bound| std::ptr::eq(bound, draw.model)) {
                pass.set_bind_group(1, &draw.model.pose, &[]);
                bound = Some(draw.model);
            }
            let shape = &draw.model.meshes[draw.mesh];
            pass.set_bind_group(2, &shape.group, &[]);
            pass.set_bind_group(3, &draw.model.materials[draw.slot].group, &[]);
            pass.set_vertex_buffer(0, shape.vertices.slice(..));
            pass.set_index_buffer(shape.indices.slice(..), IndexFormat::Uint32);
            pass.set_pipeline(self.pipelines.get(gpu, Key::new(draw.material, outline)));
            pass.draw_indexed(0..shape.index_count, 0, 0..1);
        }
        // Particles blend over everything and write no depth, so they come last.
        for sparks in &frame.sparks {
            let Some(pipeline) = self.particles.get(gpu, sparks.shader) else {
                continue;
            };
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(1, &sparks.gpu.group, &[]);
            pass.draw(0..6, 0..sparks.count);
        }
        drop(pass);
        let _submission = gpu.queue.submit([encoder.finish()]);
    }
}

/// One mesh to draw, by its place among the meshes and materials of its model.
struct Draw<'a> {
    model: &'a GpuModel,
    mesh: usize,
    slot: usize,
    material: &'a Material,
    z: f32,
}

impl Draw<'_> {
    /// What blends comes after what does not, then the author's own order, then
    /// from back to front.
    fn order(&self, other: &Self) -> std::cmp::Ordering {
        let key = |material: &Material| (material.alpha == AlphaMode::Blend, material.toon.queue);
        key(self.material)
            .cmp(&key(other.material))
            .then(self.z.total_cmp(&other.z))
    }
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
    placements: Vec<(&'a GpuModel, Placement)>,
    sparks: Vec<Sparks<'a>>,
    front: f32,
}

impl<'a> Frame<'a> {
    fn new(output: &'a Output, characters: impl Iterator<Item = &'a Character>) -> Self {
        let mut frame = Self {
            output,
            draws: Vec::new(),
            placements: Vec::new(),
            sparks: Vec::new(),
            front: 0.,
        };
        for character in characters {
            if let Some(placement) = character.placement {
                frame.front = frame.front.max(placement.depth);
                frame.add(character, placement);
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
        self.figure(&avatar.figure, placement);
        for figure in character.props.iter().flat_map(|prop| &prop.figure) {
            self.figure(figure, placement);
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

    /// Adds the meshes of `figure` that fall on this output.
    fn figure(&mut self, figure: &'a Figure, placement: Placement) {
        let Some(model) = &figure.gpu else { return };
        let before = self.draws.len();
        for (index, (mesh, bounds)) in figure.model.meshes.iter().zip(&figure.bounds).enumerate() {
            if placement.region(self.output, *bounds).is_some() {
                self.draws.push(Draw {
                    model,
                    mesh: index,
                    slot: mesh.material,
                    material: &figure.face.materials[mesh.material],
                    z: placement.depth + (bounds.min.z + bounds.max.z) * 0.5 * placement.scale,
                });
            }
        }
        if self.draws.len() != before {
            self.placements.push((model, placement));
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
            texture_binding_view_dimension: None,
        })
        .create_view(&TextureViewDescriptor::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        character::Loader,
        testing::{assets, graphics, motion, settle, square},
    };
    use glam::Vec2;

    const SIDE: u32 = 256;

    /// What `draw` leaves of `frame`, as rows of RGBA pixels.
    fn drawn(gpu: &Graphics, mut frame: Frame<'_>) -> Result<Vec<[u8; 4]>> {
        let format = TextureFormat::Rgba8Unorm;
        let texture = gpu.device.create_texture(&TextureDescriptor {
            label: None,
            size: Extent3d {
                width: SIDE,
                height: SIDE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let target = Attachments {
            color: &texture.create_view(&TextureViewDescriptor::default()),
            depth: &depth(&gpu.device, SIDE, SIDE),
        };
        DrawPass::new(gpu, format).draw(gpu, target, &mut frame, 0.);
        let pixels = gpu.device.create_buffer(&BufferDescriptor {
            label: None,
            size: u64::from(SIDE * SIDE * 4),
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let copy = TexelCopyBufferInfo {
            buffer: &pixels,
            layout: TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(SIDE * 4),
                rows_per_image: None,
            },
        };
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(texture.as_image_copy(), copy, texture.size());
        gpu.queue.submit([encoder.finish()]);
        pixels.slice(..).map_async(MapMode::Read, |_| ());
        gpu.device.poll(PollType::wait_indefinitely())?;
        let rows = pixels.slice(..).get_mapped_range()?;
        Ok(rows.as_chunks::<4>().0.to_vec())
    }

    #[test]
    fn the_bundled_avatar_is_drawn_where_it_stands() -> Result<()> {
        let Some(gpu) = graphics() else { return Ok(()) };
        let loader = Loader::new()?;
        let mut ene = Character::default();
        ene.wear(&loader, assets().join("characters/ene/ENE.vrm"));
        ene.play(&loader, Some(motion("idle-breath.vrma", true)));
        settle(&mut ene)?;
        let output = square(SIDE as f32);
        ene.placement = Placement::new(&ene.place, 35., std::slice::from_ref(&output), 0.);
        ene.frame(0., Some(&gpu));
        let pixels = drawn(&gpu, Frame::new(&output, std::iter::once(&ene)))?;
        let at = |point: Vec2| pixels[point.y as usize * SIDE as usize + point.x as usize];
        let head = ene.head().context("a head")?;
        let [red, green, blue, alpha] = at(head);
        assert_eq!(alpha, 255, "the head is opaque");
        assert!(red.max(green).max(blue) > 100, "and lit");
        assert_eq!(at(Vec2::ZERO), [0; 4], "nothing is drawn beside it");
        Ok(())
    }
}
