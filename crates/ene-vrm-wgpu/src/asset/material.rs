use super::version;
use anyhow::{Context, Result, ensure};
use glam::{Mat3, Vec2, Vec3, Vec4};
use gltf::json::extensions::texture::{Info as TextureExtensions, TextureTransform};
use gltf::{
    Document,
    material::AlphaMode,
    texture::{MagFilter, MinFilter, WrappingMode},
};
use serde::Deserialize;

pub(crate) const SLOTS: usize = 11;

#[derive(Clone, Copy, Default)]
pub(crate) struct Slot {
    pub texture: Option<Texture>,
    pub uv: u32,
    pub transform: Mat3,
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

#[derive(Clone)]
pub(crate) struct Material {
    pub base: Vec4,
    pub shade: Vec3,
    pub emission: Vec3,
    pub rim: Vec3,
    pub matcap: Vec3,
    pub outline: Vec3,
    pub shift: f32,
    pub toony: f32,
    pub rim_power: f32,
    pub rim_lift: f32,
    pub rim_mix: f32,
    pub outline_width: f32,
    pub outline_mix: f32,
    pub outline_screen: bool,
    pub scroll: Vec3,
    pub shift_tex_scale: f32,
    pub slots: [Slot; SLOTS],
    pub alpha: AlphaMode,
    pub cutoff: f32,
    pub double_sided: bool,
    pub depth_write: bool,
    pub queue: i32,
    pub toon: bool,
    pub unlit: bool,
    pub emission_strength: f32,
    pub metallic: f32,
    pub roughness: f32,
    pub normal_scale: f32,
    pub occlusion_strength: f32,
}

impl Default for Material {
    fn default() -> Self {
        Self {
            base: Vec4::ONE,
            shade: Vec3::ZERO,
            emission: Vec3::ZERO,
            rim: Vec3::ZERO,
            matcap: Vec3::ONE,
            outline: Vec3::ZERO,
            shift: 0.,
            toony: 0.9,
            rim_power: 1.,
            rim_lift: 0.,
            rim_mix: 1.,
            outline_width: 0.,
            outline_mix: 1.,
            outline_screen: false,
            scroll: Vec3::ZERO,
            shift_tex_scale: 1.,
            slots: [Slot::default(); SLOTS],
            alpha: AlphaMode::Opaque,
            cutoff: 0.5,
            double_sided: false,
            depth_write: true,
            queue: 0,
            toon: false,
            unlit: false,
            emission_strength: 1.,
            metallic: 1.,
            roughness: 1.,
            normal_scale: 1.,
            occlusion_strength: 1.,
        }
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Toon {
    spec_version: String,
    shade_color_factor: Option<[f32; 3]>,
    parametric_rim_color_factor: Option<[f32; 3]>,
    matcap_factor: Option<[f32; 3]>,
    outline_color_factor: Option<[f32; 3]>,
    shading_shift_factor: Option<f32>,
    shading_toony_factor: Option<f32>,
    parametric_rim_fresnel_power_factor: Option<f32>,
    parametric_rim_lift_factor: Option<f32>,
    rim_lighting_mix_factor: Option<f32>,
    outline_width_mode: Option<String>,
    outline_width_factor: Option<f32>,
    outline_lighting_mix_factor: Option<f32>,
    uv_animation_scroll_x_speed_factor: Option<f32>,
    uv_animation_scroll_y_speed_factor: Option<f32>,
    uv_animation_rotation_speed_factor: Option<f32>,
    transparent_with_z_write: Option<bool>,
    render_queue_offset_number: Option<i32>,
    shade_multiply_texture: Option<TextureInfo>,
    shading_shift_texture: Option<TextureInfo>,
    rim_multiply_texture: Option<TextureInfo>,
    matcap_texture: Option<TextureInfo>,
    uv_animation_mask_texture: Option<TextureInfo>,
    outline_width_multiply_texture: Option<TextureInfo>,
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
        unlit: gltf.unlit(),
        metallic: pbr.metallic_factor(),
        roughness: pbr.roughness_factor(),
        ..Material::default()
    };
    material.slots[0] = slot(pbr.base_color_texture())?;
    material.slots[7] = slot(gltf.emissive_texture())?;
    material.slots[8] = slot(pbr.metallic_roughness_texture())?;
    if let Some(normal) = gltf.normal_texture() {
        material.normal_scale = normal.scale();
        material.slots[9] = transformed_slot(
            &normal.texture(),
            normal.tex_coord(),
            normal
                .extension_value("KHR_texture_transform")
                .map(TextureTransform::deserialize)
                .transpose()?,
        )?;
    }
    if let Some(occlusion) = gltf.occlusion_texture() {
        material.occlusion_strength = occlusion.strength();
        material.slots[10] = transformed_slot(
            &occlusion.texture(),
            occlusion.tex_coord(),
            occlusion
                .extension_value("KHR_texture_transform")
                .map(TextureTransform::deserialize)
                .transpose()?,
        )?;
    }
    if let Some(value) = gltf.extension_value("VRMC_materials_mtoon") {
        apply_toon(
            doc,
            &mut material,
            Toon::deserialize(value).context("invalid MToon material")?,
        )?;
    }
    Ok(material)
}

fn apply_toon(doc: &Document, material: &mut Material, toon: Toon) -> Result<()> {
    version(&toon.spec_version, "VRMC_materials_mtoon")?;
    material.toon = true;
    material.shade = toon
        .shade_color_factor
        .map_or(material.shade, Vec3::from_array);
    material.rim = toon
        .parametric_rim_color_factor
        .map_or(material.rim, Vec3::from_array);
    material.matcap = toon.matcap_factor.map_or(material.matcap, Vec3::from_array);
    material.outline = toon
        .outline_color_factor
        .map_or(material.outline, Vec3::from_array);
    material.shift = toon.shading_shift_factor.unwrap_or(material.shift);
    material.toony = toon.shading_toony_factor.unwrap_or(material.toony);
    material.rim_power = toon.parametric_rim_fresnel_power_factor.unwrap_or(5.);
    material.rim_lift = toon.parametric_rim_lift_factor.unwrap_or(material.rim_lift);
    material.rim_mix = toon.rim_lighting_mix_factor.unwrap_or(material.rim_mix);
    material.outline_screen = toon.outline_width_mode.as_deref() == Some("screenCoordinates");
    if matches!(
        toon.outline_width_mode.as_deref(),
        Some("screenCoordinates" | "worldCoordinates")
    ) {
        material.outline_width = toon.outline_width_factor.unwrap_or(0.);
    }
    material.outline_mix = toon
        .outline_lighting_mix_factor
        .unwrap_or(material.outline_mix);
    material.scroll = Vec3::new(
        toon.uv_animation_scroll_x_speed_factor.unwrap_or(0.),
        toon.uv_animation_scroll_y_speed_factor.unwrap_or(0.),
        toon.uv_animation_rotation_speed_factor.unwrap_or(0.),
    );
    material.depth_write |= toon.transparent_with_z_write.unwrap_or(false);
    material.queue = toon.render_queue_offset_number.unwrap_or(0).clamp(-9, 9);
    material.shift_tex_scale = toon
        .shading_shift_texture
        .as_ref()
        .map_or(1., |info| info.scale);
    for (index, info) in [
        toon.shade_multiply_texture,
        toon.shading_shift_texture,
        toon.rim_multiply_texture,
        toon.matcap_texture,
        toon.uv_animation_mask_texture,
        toon.outline_width_multiply_texture,
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(info) = info {
            let texture = doc
                .textures()
                .nth(info.index)
                .context("MToon texture index out of range")?;
            material.slots[index + 1] =
                transformed_slot(&texture, info.tex_coord, info.extensions.texture_transform)?;
        }
    }
    Ok(())
}

fn transformed_slot(
    source: &gltf::Texture<'_>,
    uv: u32,
    transform: Option<TextureTransform>,
) -> Result<Slot> {
    let (uv, transform) = match transform {
        Some(transform) => (
            transform.tex_coord.unwrap_or(uv),
            uv_matrix(transform.scale.0, transform.rotation.0, transform.offset.0)?,
        ),
        None => (uv, Mat3::IDENTITY),
    };
    Ok(Slot {
        texture: Some(texture(source)),
        uv,
        transform,
    })
}

fn slot(info: Option<gltf::texture::Info<'_>>) -> Result<Slot> {
    let Some(info) = info else {
        return Ok(Slot::default());
    };
    let mut uv = info.tex_coord();
    let transform = match info.texture_transform() {
        Some(transform) => {
            uv = transform.tex_coord().unwrap_or(uv);
            uv_matrix(transform.scale(), transform.rotation(), transform.offset())?
        }
        None => Mat3::IDENTITY,
    };
    Ok(Slot {
        texture: Some(texture(&info.texture())),
        uv,
        transform,
    })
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
