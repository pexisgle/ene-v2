//! GPU state and pipelines for particles.

use super::{Graphics, binding, checked, group, model::init, pipeline::DEPTH};
use crate::character::MAX_PARTICLES;
use bytemuck::{Pod, Zeroable, cast_slice};
use std::collections::HashMap;
use wgpu::*;

const PRELUDE: &str = concat!(include_str!("stage.wgsl"), include_str!("particles.wgsl"));
const ROUND: &str = "fn shade(p: Particle) -> vec4f {
    let edge = 1.0 - smoothstep(0.0, 1.0, length(p.uv * 2.0 - 1.0));
    return vec4f(p.color.rgb, p.color.a * edge);
}";

/// One particle as the shader reads it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct ParticleInstance {
    pub position: [f32; 3],
    pub size: f32,
    pub color: [f32; 4],
    pub age: f32,
    pub seed: f32,
    pub _padding: [f32; 2],
}

/// The buffers of one emitter.
#[derive(Debug)]
pub(crate) struct GpuParticles {
    instances: Buffer,
    pub(super) placement: Buffer,
    pub(super) group: BindGroup,
}

impl GpuParticles {
    pub(crate) fn new(gpu: &Graphics) -> Self {
        let instances = gpu.device.create_buffer(&BufferDescriptor {
            label: Some("particles"),
            size: (MAX_PARTICLES * size_of::<ParticleInstance>()) as u64,
            usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let placement = init(
            &gpu.device,
            "particle placement",
            BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            &[0; 16],
        );
        let group = group(
            &gpu.device,
            &gpu.particles,
            &[binding(0, &instances), binding(1, &placement)],
        );
        Self {
            instances,
            placement,
            group,
        }
    }

    pub(crate) fn write(&self, queue: &Queue, instances: &[ParticleInstance]) {
        if !instances.is_empty() {
            queue.write_buffer(&self.instances, 0, cast_slice(instances));
        }
    }
}

/// Checks that `shade` defines a particle shader that compiles, so a plugin
/// learns of a mistake when it asks for the emitter.
pub fn check_shader(shade: &str) -> Result<(), String> {
    let source = format!("{PRELUDE}\n{shade}\n");
    let module =
        naga::front::wgsl::parse_str(&source).map_err(|error| error.emit_to_string(&source))?;
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::default(),
    )
    .validate(&module)
    .map_err(|error| error.emit_to_string(&source))?;
    Ok(())
}

/// Particle pipelines by the code that shades them; `None` failed to compile.
#[derive(Debug)]
pub(super) struct ParticlePipelines {
    format: TextureFormat,
    pipelines: HashMap<String, Option<RenderPipeline>>,
}

impl ParticlePipelines {
    pub(super) fn new(format: TextureFormat) -> Self {
        Self {
            format,
            pipelines: HashMap::new(),
        }
    }

    /// The pipeline for `shader`. Round dots stand in for one that is not given
    /// or does not compile.
    pub(super) fn get(&mut self, gpu: &Graphics, shader: Option<&str>) -> Option<RenderPipeline> {
        let mut compiled = |shade: &str| {
            let known = self.pipelines.entry(shade.to_owned());
            known
                .or_insert_with(|| compile(gpu, self.format, shade))
                .clone()
        };
        shader.and_then(&mut compiled).or_else(|| compiled(ROUND))
    }
}

/// Builds a pipeline for the prelude and `shade`, or `None` with a warning
/// when the WGSL does not compile.
fn compile(gpu: &Graphics, format: TextureFormat, shade: &str) -> Option<RenderPipeline> {
    let built = checked(&gpu.device, ErrorFilter::Validation, || {
        pipeline(gpu, format, shade)
    });
    built
        .inspect_err(|error| tracing::warn!(%error, "a particle shader does not compile"))
        .ok()
}

fn pipeline(gpu: &Graphics, format: TextureFormat, shade: &str) -> RenderPipeline {
    let module = gpu.device.create_shader_module(ShaderModuleDescriptor {
        label: Some("particles"),
        source: ShaderSource::Wgsl(format!("{PRELUDE}\n{shade}\n").into()),
    });
    gpu.device
        .create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("particles"),
            layout: Some(&gpu.particle_layout),
            vertex: VertexState {
                module: &module,
                entry_point: Some("vertex"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(FragmentState {
                module: &module,
                entry_point: Some("fragment"),
                targets: &[Some(ColorTargetState {
                    format,
                    blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: PrimitiveState::default(),
            depth_stencil: Some(DepthStencilState {
                format: DEPTH,
                depth_write_enabled: Some(false),
                depth_compare: Some(CompareFunction::LessEqual),
                stencil: StencilState::default(),
                bias: DepthBiasState::default(),
            }),
            multisample: MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::graphics;

    #[test]
    fn the_round_dot_and_a_plugin_shader_compile_and_a_typo_does_not() {
        assert_eq!(check_shader(ROUND), Ok(()));
        let twinkle = "fn shade(p: Particle) -> vec4f {
            let star = max(0.0, 1.0 - abs(p.uv.x - 0.5) * abs(p.uv.y - 0.5) * 40.0);
            let blink = 0.5 + 0.5 * sin(p.time * 8.0 + p.seed * 6.28);
            return vec4f(p.color.rgb, p.color.a * star * blink * (1.0 - p.age));
        }";
        assert_eq!(check_shader(twinkle), Ok(()));
        assert!(check_shader("fn shade(p: Particle) -> vec4f { return p.colour; }").is_err());
        assert!(check_shader("fn other() {}").is_err(), "shade must exist");
    }

    #[test]
    fn pipelines_build_and_a_broken_shader_falls_back_to_round_dots() {
        let Some(gpu) = graphics() else { return };
        let mut pipelines = ParticlePipelines::new(TextureFormat::Bgra8Unorm);
        assert!(pipelines.get(&gpu, None).is_some());
        let custom = "fn shade(p: Particle) -> vec4f { return p.color; }";
        assert!(pipelines.get(&gpu, Some(custom)).is_some());
        assert!(pipelines.pipelines[custom].is_some());
        assert!(pipelines.get(&gpu, Some("fn nope() {}")).is_some());
        assert!(pipelines.pipelines["fn nope() {}"].is_none());
        let particles = GpuParticles::new(&gpu);
        particles.write(&gpu.queue, &[ParticleInstance::zeroed(); 4]);
    }
}
