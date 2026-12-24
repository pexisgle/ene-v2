//! How the surfaces of a character look, with the toon shading VRM adds.

use super::version;
use anyhow::{Context, Result, ensure};
use glam::{Mat3, Vec2, Vec3, Vec4};
use gltf::json::extensions::texture::{
    Info as TextureExtensions, TextureTransform, TextureTransformOffset, TextureTransformRotation,
    TextureTransformScale,
};
use gltf::{
    Document,
    material::AlphaMode,
    texture::{MagFilter, MinFilter, WrappingMode},
};
use serde::Deserialize;

/// What a material samples a texture for. The shader binds and numbers its
/// textures in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    Base,
    Shade,
    ShadingShift,
    Rim,
    Matcap,
    ScrollMask,
    OutlineWidth,
    Emission,
    MetallicRoughness,
    Normal,
    Occlusion,
}

impl Slot {
    pub(crate) const ALL: [Self; 11] = [
        Self::Base,
        Self::Shade,
        Self::ShadingShift,
        Self::Rim,
        Self::Matcap,
        Self::ScrollMask,
        Self::OutlineWidth,
        Self::Emission,
        Self::MetallicRoughness,
        Self::Normal,
        Self::Occlusion,
    ];

    /// Whether the texture holds sRGB colors rather than plain numbers.
    pub(crate) fn holds_color(self) -> bool {
        matches!(
            self,
            Self::Base | Self::Shade | Self::Rim | Self::Matcap | Self::Emission
        )
    }
}

/// The texture in one slot, if any, and where on it a vertex falls.
#[derive(Clone, Copy, Default)]
pub(crate) struct Map {
    pub texture: Option<Texture>,
    pub uv: u32,
    pub transform: Mat3,
    /// How much its numbers count, in the slots that have a strength.
    pub scale: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct Texture {
    pub image: usize,
    pub sampler: Sampler,
}

#[derive(Clone, Copy)]
pub(crate) struct Sampler {
    pub mag: MagFilter,
    pub min: MinFilter,
    pub u: WrappingMode,
    pub v: WrappingMode,
}

impl Default for Sampler {
    fn default() -> Self {
        Self {
            mag: MagFilter::Linear,
            min: MinFilter::Linear,
            u: WrappingMode::Repeat,
            v: WrappingMode::Repeat,
        }
    }
}

/// How light falls on a material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shading {
    /// As on the metals and plastics of glTF.
    Standard,
    /// Not at all: its colors are shown as they are.
    Unlit,
    /// In the steps of a drawing, as its [`Toon`] says.
    Toon,
}

#[derive(Clone)]
pub(crate) struct Material {
    pub base: Vec4,
    pub emission: Vec3,
    pub emission_strength: f32,
    pub metallic: f32,
    pub roughness: f32,
    pub alpha: AlphaMode,
    pub cutoff: f32,
    pub double_sided: bool,
    pub depth_write: bool,
    pub shading: Shading,
    pub toon: Toon,
    pub maps: [Map; Slot::ALL.len()],
}

impl Default for Material {
    fn default() -> Self {
        Self {
            base: Vec4::ONE,
            emission: Vec3::ZERO,
            emission_strength: 1.,
            metallic: 1.,
            roughness: 1.,
            alpha: AlphaMode::Opaque,
            cutoff: 0.5,
            double_sided: false,
            depth_write: true,
            shading: Shading::Standard,
            toon: Toon::default(),
            maps: [Map::default(); Slot::ALL.len()],
        }
    }
}

/// What `VRMC_materials_mtoon` says of a material, or what the extension has it
/// be where it says nothing.
#[derive(Clone, Copy, Deserialize)]
#[serde(default)]
pub(crate) struct Toon {
    #[serde(rename = "shadeColorFactor")]
    pub shade: Vec3,
    #[serde(rename = "shadingShiftFactor")]
    pub shift: f32,
    #[serde(rename = "shadingToonyFactor")]
    pub toony: f32,
    #[serde(rename = "matcapFactor")]
    pub matcap: Vec3,
    #[serde(rename = "parametricRimColorFactor")]
    pub rim: Vec3,
    #[serde(rename = "parametricRimFresnelPowerFactor")]
    pub rim_power: f32,
    #[serde(rename = "parametricRimLiftFactor")]
    pub rim_lift: f32,
    #[serde(rename = "rimLightingMixFactor")]
    pub rim_mix: f32,
    #[serde(rename = "outlineWidthMode")]
    pub outline_mode: OutlineMode,
    #[serde(rename = "outlineWidthFactor")]
    pub outline_width: f32,
    #[serde(rename = "outlineColorFactor")]
    pub outline: Vec3,
    #[serde(rename = "outlineLightingMixFactor")]
    pub outline_mix: f32,
    #[serde(rename = "uvAnimationScrollXSpeedFactor")]
    pub scroll_x: f32,
    #[serde(rename = "uvAnimationScrollYSpeedFactor")]
    pub scroll_y: f32,
    #[serde(rename = "uvAnimationRotationSpeedFactor")]
    pub spin: f32,
    #[serde(rename = "renderQueueOffsetNumber")]
    pub queue: i32,
    #[serde(rename = "transparentWithZWrite")]
    depth_write: bool,
}

/// What the width of an outline is measured in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum OutlineMode {
    #[default]
    None,
    WorldCoordinates,
    ScreenCoordinates,
}

impl Default for Toon {
    fn default() -> Self {
        Self {
            shade: Vec3::ZERO,
            shift: 0.,
            toony: 0.9,
            matcap: Vec3::ONE,
            rim: Vec3::ZERO,
            rim_power: 5.,
            rim_lift: 0.,
            rim_mix: 1.,
            outline_mode: OutlineMode::None,
            outline_width: 0.,
            outline: Vec3::ZERO,
            outline_mix: 1.,
            scroll_x: 0.,
            scroll_y: 0.,
            spin: 0.,
            queue: 0,
            depth_write: false,
        }
    }
}

/// The textures `VRMC_materials_mtoon` adds to a material.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToonTextures {
    spec_version: String,
    shade_multiply_texture: Option<TextureInfo>,
    shading_shift_texture: Option<TextureInfo>,
    rim_multiply_texture: Option<TextureInfo>,
    matcap_texture: Option<TextureInfo>,
    uv_animation_mask_texture: Option<TextureInfo>,
    outline_width_multiply_texture: Option<TextureInfo>,
}

impl Material {
    /// Whether a line is drawn around it.
    pub(crate) fn outlined(&self) -> bool {
        self.toon.outline_mode != OutlineMode::None && self.toon.outline_width > 0.
    }

    pub(crate) fn map(&self, slot: Slot) -> &Map {
        &self.maps[slot as usize]
    }

    fn set(&mut self, slot: Slot, map: Map) {
        self.maps[slot as usize] = map;
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextureInfo {
    index: usize,
    #[serde(default)]
    tex_coord: u32,
    #[serde(default = "one")]
    scale: f32,
    #[serde(default)]
    extensions: TextureExtensions,
}

fn one() -> f32 {
    1.
}

pub(super) fn read(doc: &Document) -> Result<Vec<Material>> {
    let mut values = doc
        .materials()
        .map(|material| read_material(doc, &material))
        .collect::<Result<Vec<_>>>()?;
    values.push(Material::default());
    Ok(values)
}

fn read_material(doc: &Document, gltf: &gltf::Material<'_>) -> Result<Material> {
    let pbr = gltf.pbr_metallic_roughness();
    let mut material = Material {
        base: Vec4::from_array(pbr.base_color_factor()),
        emission: Vec3::from_array(gltf.emissive_factor()),
        emission_strength: gltf.emissive_strength().unwrap_or(1.),
        alpha: gltf.alpha_mode(),
        cutoff: gltf.alpha_cutoff().unwrap_or(0.5),
        double_sided: gltf.double_sided(),
        depth_write: gltf.alpha_mode() != AlphaMode::Blend,
        shading: if gltf.unlit() {
            Shading::Unlit
        } else {
            Shading::Standard
        },
        metallic: pbr.metallic_factor(),
        roughness: pbr.roughness_factor(),
        ..Material::default()
    };
    material.set(Slot::Base, map(pbr.base_color_texture())?);
    material.set(Slot::Emission, map(gltf.emissive_texture())?);
    material.set(
        Slot::MetallicRoughness,
        map(pbr.metallic_roughness_texture())?,
    );
    if let Some(normal) = gltf.normal_texture() {
        let moved = moved(normal.extension_value("KHR_texture_transform"))?;
        let map = map_of(&normal.texture(), normal.tex_coord(), moved, normal.scale())?;
        material.set(Slot::Normal, map);
    }
    if let Some(occlusion) = gltf.occlusion_texture() {
        let moved = moved(occlusion.extension_value("KHR_texture_transform"))?;
        let texture = occlusion.texture();
        let map = map_of(&texture, occlusion.tex_coord(), moved, occlusion.strength())?;
        material.set(Slot::Occlusion, map);
    }
    if let Some(value) = gltf.extension_value("VRMC_materials_mtoon") {
        let toon = Toon::deserialize(value).context("invalid MToon material")?;
        material.shading = Shading::Toon;
        material.depth_write |= toon.depth_write;
        material.toon = toon;
        let textures = ToonTextures::deserialize(value).context("invalid MToon material")?;
        version(&textures.spec_version, "VRMC_materials_mtoon")?;
        for (slot, info) in [
            (Slot::Shade, textures.shade_multiply_texture),
            (Slot::ShadingShift, textures.shading_shift_texture),
            (Slot::Rim, textures.rim_multiply_texture),
            (Slot::Matcap, textures.matcap_texture),
            (Slot::ScrollMask, textures.uv_animation_mask_texture),
            (Slot::OutlineWidth, textures.outline_width_multiply_texture),
        ] {
            if let Some(info) = info {
                let texture = doc
                    .textures()
                    .nth(info.index)
                    .context("MToon texture index out of range")?;
                let moved = info.extensions.texture_transform;
                material.set(slot, map_of(&texture, info.tex_coord, moved, info.scale)?);
            }
        }
    }
    Ok(material)
}

/// The `KHR_texture_transform` of a texture that gltf leaves unread.
fn moved(extension: Option<&serde_json::Value>) -> Result<Option<TextureTransform>> {
    Ok(extension.map(TextureTransform::deserialize).transpose()?)
}

fn map_of(
    source: &gltf::Texture<'_>,
    uv: u32,
    transform: Option<TextureTransform>,
    scale: f32,
) -> Result<Map> {
    let (uv, transform) = match transform {
        Some(transform) => (
            transform.tex_coord.unwrap_or(uv),
            uv_matrix(transform.scale.0, transform.rotation.0, transform.offset.0)?,
        ),
        None => (uv, Mat3::IDENTITY),
    };
    Ok(Map {
        texture: Some(texture(source)),
        uv,
        transform,
        scale,
    })
}

fn map(info: Option<gltf::texture::Info<'_>>) -> Result<Map> {
    let Some(info) = info else {
        return Ok(Map::default());
    };
    let moved = info.texture_transform().map(|moved| TextureTransform {
        offset: TextureTransformOffset(moved.offset()),
        rotation: TextureTransformRotation(moved.rotation()),
        scale: TextureTransformScale(moved.scale()),
        tex_coord: moved.tex_coord(),
        extras: Default::default(),
    });
    map_of(&info.texture(), info.tex_coord(), moved, 1.)
}

/// `KHR_texture_transform` composes `T * R * S` around a counter-clockwise
/// rotation, which is what `from_scale_angle_translation` builds, so the
/// authored angle is applied unchanged. Non-finite inputs make the matrix
/// unusable, and overflow or `NaN` shows up in the result.
pub(super) fn uv_matrix(scale: [f32; 2], rotation: f32, offset: [f32; 2]) -> Result<Mat3> {
    let matrix = Mat3::from_scale_angle_translation(
        Vec2::from_array(scale),
        rotation,
        Vec2::from_array(offset),
    );
    ensure!(matrix.is_finite(), "invalid texture UV transform");
    Ok(matrix)
}

fn texture(texture: &gltf::Texture<'_>) -> Texture {
    let sampler = texture.sampler();
    Texture {
        image: texture.source().index(),
        sampler: Sampler {
            mag: sampler.mag_filter().unwrap_or(MagFilter::Linear),
            min: sampler
                .min_filter()
                .unwrap_or(MinFilter::LinearMipmapLinear),
            u: sampler.wrap_s(),
            v: sampler.wrap_t(),
        },
    }
}
