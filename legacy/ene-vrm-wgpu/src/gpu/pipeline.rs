//! One render pipeline per way a material is drawn.

use super::Graphics;
use crate::asset::{Material, Vertex};
use gltf::material::AlphaMode;
use std::collections::HashMap;
use wgpu::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Key {
    outline: bool,
    blend: bool,
    depth: bool,
    /// The side of its triangles that is not drawn.
    cull: Option<Face>,
}

impl Key {
    pub(super) fn new(material: &Material, outline: bool) -> Self {
        Self {
            outline,
            blend: material.alpha == AlphaMode::Blend,
            depth: material.depth_write,
            cull: if outline {
                Some(Face::Front)
            } else {
                (!material.double_sided).then_some(Face::Back)
            },
        }
    }
}

#[derive(Debug)]
pub(super) struct Pipelines {
    format: TextureFormat,
    pipelines: HashMap<Key, RenderPipeline>,
}

impl Pipelines {
    pub(super) fn new(format: TextureFormat) -> Self {
        Self {
            format,
            pipelines: HashMap::new(),
        }
    }

    pub(super) fn get(&mut self, gpu: &Graphics, key: Key) -> &RenderPipeline {
        self.pipelines
            .entry(key)
            .or_insert_with(|| pipeline(gpu, self.format, key))
    }
}

pub(super) const DEPTH: TextureFormat = TextureFormat::Depth24Plus;
const ATTRIBUTES: [VertexAttribute; 7] = vertex_attr_array![
    0 => Float32x3, 1 => Float32x3, 2 => Float32x2, 3 => Float32x2, 4 => Float32x4,
    5 => Uint32x4, 6 => Float32x4
];

fn pipeline(gpu: &Graphics, format: TextureFormat, key: Key) -> RenderPipeline {
    let color = ColorTargetState {
        format,
        blend: key
            .blend
            .then_some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
        write_mask: ColorWrites::ALL,
    };
    gpu.device
        .create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("VRM"),
            layout: Some(&gpu.pipeline_layout),
            vertex: VertexState {
                module: &gpu.shader,
                entry_point: Some(if key.outline {
                    "vertex_outline"
                } else {
                    "vertex"
                }),
                buffers: &[Some(VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex>() as u64,
                    step_mode: VertexStepMode::Vertex,
                    attributes: &ATTRIBUTES,
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(FragmentState {
                module: &gpu.shader,
                entry_point: Some(if key.outline {
                    "fragment_outline"
                } else {
                    "fragment"
                }),
                targets: &[Some(color)],
                compilation_options: Default::default(),
            }),
            primitive: PrimitiveState {
                cull_mode: key.cull,
                ..Default::default()
            },
            depth_stencil: Some(DepthStencilState {
                format: DEPTH,
                depth_write_enabled: Some(key.depth),
                depth_compare: Some(CompareFunction::LessEqual),
                stencil: StencilState::default(),
                bias: if key.outline {
                    DepthBiasState {
                        constant: 1,
                        ..Default::default()
                    }
                } else {
                    DepthBiasState::default()
                },
            }),
            multisample: MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        })
}
