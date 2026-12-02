struct View {
    size: vec2f,
    time: f32,
    front: f32,
    encode_srgb: f32,
}

struct SkinMatrix {
    position: mat4x4f,
    normal_x: vec4f,
    normal_y: vec4f,
    normal_z: vec4f,
}

struct Avatar {
    origin: vec2f,
    scale: f32,
    depth: f32,
}

struct Shape {
    vertex_count: u32,
    first_weight: u32,
    morph_count: u32,
    _padding: u32,
}

struct Morph { position: vec4f, normal: vec4f }

struct Uv {
    x: vec4f,
    y: vec4f,
    offset: vec4f,
}

struct Material {
    base: vec4f,
    shade: vec4f,
    emission: vec4f,
    rim: vec4f,
    matcap: vec4f,
    outline: vec4f,
    shading: vec4f,
    details: vec4f,
    scroll: vec4f,
    pbr: vec4f,
    flags: vec4u,
    uv: array<Uv, 11>,
}

@group(0) @binding(0) var<uniform> view: View;
@group(1) @binding(0) var<storage, read> skin: array<SkinMatrix>;
@group(1) @binding(1) var<storage, read> weights: array<f32>;
@group(1) @binding(2) var<uniform> avatar: Avatar;
@group(2) @binding(0) var<storage, read> morphs: array<Morph>;
@group(2) @binding(1) var<uniform> shape: Shape;
@group(3) @binding(0) var<uniform> material: Material;
@group(3) @binding(1) var base_tex: texture_2d<f32>;
@group(3) @binding(2) var base_sampler: sampler;
@group(3) @binding(3) var shade_tex: texture_2d<f32>;
@group(3) @binding(4) var shade_sampler: sampler;
@group(3) @binding(5) var shift_tex: texture_2d<f32>;
@group(3) @binding(6) var shift_sampler: sampler;
@group(3) @binding(7) var rim_tex: texture_2d<f32>;
@group(3) @binding(8) var rim_sampler: sampler;
@group(3) @binding(9) var matcap_tex: texture_2d<f32>;
@group(3) @binding(10) var matcap_sampler: sampler;
@group(3) @binding(11) var mask_tex: texture_2d<f32>;
@group(3) @binding(12) var mask_sampler: sampler;
@group(3) @binding(13) var outline_tex: texture_2d<f32>;
@group(3) @binding(14) var outline_sampler: sampler;
@group(3) @binding(15) var emission_tex: texture_2d<f32>;
@group(3) @binding(16) var emission_sampler: sampler;
@group(3) @binding(17) var pbr_tex: texture_2d<f32>;
@group(3) @binding(18) var pbr_sampler: sampler;
@group(3) @binding(19) var normal_tex: texture_2d<f32>;
@group(3) @binding(20) var normal_sampler: sampler;
@group(3) @binding(21) var occlusion_tex: texture_2d<f32>;
@group(3) @binding(22) var occlusion_sampler: sampler;

struct Vertex {
    @location(0) position: vec3f,
    @location(1) normal: vec3f,
    @location(2) uv0: vec2f,
    @location(3) uv1: vec2f,
    @location(4) color: vec4f,
    @location(5) joints: vec4u,
    @location(6) weights: vec4f,
    @builtin(vertex_index) index: u32,
}

struct Fragment {
    @builtin(position) screen: vec4f,
    @location(0) normal: vec3f,
    @location(1) uv: vec4f,
    @location(2) color: vec4f,
    @location(3) world: vec3f,
}

fn has_texture(slot: u32) -> bool {
    return (material.flags.x & (1u << slot)) != 0u;
}

/// Guards `normalize` against degenerate input, which would otherwise produce
/// NaNs that poison every downstream light calculation.
fn safe_normalize(value: vec3f) -> vec3f {
    return value * inverseSqrt(max(dot(value, value), 1e-16));
}

fn uv_at(uv: vec4f, slot: u32) -> vec2f {
    let input = select(uv.xy, uv.zw, (material.flags.y & (1u << slot)) != 0u);
    let matrix = material.uv[slot];
    return matrix.x.xy * input.x + matrix.y.xy * input.y + matrix.offset.xy;
}

fn animated(uv: vec4f) -> vec4f {
    // The material flags live in a uniform, so this branch is uniform across the
    // draw and the sample only happens for materials that own the mask.
    var mask = 1.0;
    if has_texture(5u) {
        mask = textureSampleLevel(mask_tex, mask_sampler, uv_at(uv, 5u), 0.0).b;
    }
    let t = mask * view.time;
    let angle = t * material.scroll.z;
    let c = cos(angle);
    let s = sin(angle);
    let rotation = mat2x2f(c, -s, s, c);
    let shift = t * material.scroll.xy + vec2f(0.5);
    return vec4f(rotation * (uv.xy - 0.5) + shift, rotation * (uv.zw - 0.5) + shift);
}

fn transformed(vertex: Vertex, outline: bool) -> Fragment {
    var point = vertex.position;
    var normal = vertex.normal;
    for (var morph_index = 0u; morph_index < shape.morph_count; morph_index++) {
        let weight = weights[shape.first_weight + morph_index];
        if weight != 0.0 {
            let morph = morphs[morph_index * shape.vertex_count + vertex.index];
            point += morph.position.xyz * weight;
            normal += morph.normal.xyz * weight;
        }
    }
    var position = vec3f(0.0);
    var direction = vec3f(0.0);
    for (var i = 0u; i < 4u; i++) {
        let joint = skin[vertex.joints[i]];
        position += (joint.position * vec4f(point, 1.0)).xyz * vertex.weights[i];
        let normals = mat3x3f(joint.normal_x.xyz, joint.normal_y.xyz, joint.normal_z.xyz);
        direction += normals * normal * vertex.weights[i];
    }
    let n = safe_normalize(direction);
    let uv = vec4f(vertex.uv0, vertex.uv1);
    var xy = position.xy * avatar.scale;
    if outline {
        var width = material.details.y;
        if has_texture(6u) {
            width *= textureSampleLevel(outline_tex, outline_sampler, uv_at(animated(uv), 6u), 0.0).g;
        }
        let pixels = select(avatar.scale, view.size.y, (material.flags.z & 8u) != 0u);
        xy += n.xy * width * pixels;
    }
    let local = vec2f(xy.x, -xy.y) + avatar.origin;
    let clip = (local / view.size * 2.0 - 1.0) * vec2f(1.0, -1.0);
    // Placements are stacked in thousand-unit slots, so the front-most depth
    // gives the number of avatars on screen. Every avatar owns one band of the
    // depth range and only its own geometry varies inside that band, which keeps
    // stacked avatars from interleaving however many are shown.
    let band = 1.0 / (max(view.front, 0.0) + 1.0);
    let slot = max(view.front - avatar.depth, 0.0);
    let within = clamp(0.5 - position.z * 2.0, 0.0, 1.0);
    let depth = (slot + within) * band;
    return Fragment(vec4f(clip, depth, 1.0), n, uv, vertex.color, position);
}

@vertex fn vertex(input: Vertex) -> Fragment { return transformed(input, false); }
@vertex fn vertex_outline(input: Vertex) -> Fragment { return transformed(input, true); }

fn normal_at(input: Fragment, front: bool, uv: vec4f) -> vec3f {
    let normal = safe_normalize(input.normal) * select(-1.0, 1.0, front);
    if !has_texture(9u) {
        return normal;
    }
    let coordinates = uv_at(uv, 9u);
    // wgpu measures `dpdy` downwards in the framebuffer while the model space is
    // y-up, so both screen derivatives are flipped before building the
    // cotangent frame; otherwise the tangent and bitangent point backwards.
    let dx = dpdx(input.world);
    let dy = -dpdy(input.world);
    let du = dpdx(coordinates);
    let dv = -dpdy(coordinates);
    let dy_perp = cross(dy, normal);
    let dx_perp = cross(normal, dx);
    let t = dy_perp * du.x + dx_perp * dv.x;
    let b = dy_perp * du.y + dx_perp * dv.y;
    let length_squared = max(dot(t, t), dot(b, b));
    if length_squared <= 1e-16 {
        return normal;
    }
    let inv = inverseSqrt(length_squared);
    let mapped = textureSample(normal_tex, normal_sampler, coordinates).xyz * 2.0 - 1.0;
    let scale = vec3f(material.pbr.z, material.pbr.z, 1.0);
    return safe_normalize(mat3x3f(t * inv, b * inv, normal) * (mapped * scale));
}

const light = vec3f(-0.29552, 0.37203, 0.87992);
const ambient = 0.2;
const direct = 0.8;

fn toon(normal: vec3f, base: vec3f, uv: vec4f, occlusion: f32) -> vec3f {
    var shade = material.shade.rgb;
    if has_texture(1u) {
        shade *= textureSample(shade_tex, shade_sampler, uv_at(uv, 1u)).rgb;
    }
    var shift = material.shading.x;
    if has_texture(2u) {
        shift += textureSample(shift_tex, shift_sampler, uv_at(uv, 2u)).r * material.scroll.w;
    }
    let feather = max(1.0 - material.shading.y, 0.00001);
    let ramp = saturate((dot(normal, light) + shift + feather) / (2.0 * feather));
    let fresnel = pow(saturate(1.0 - normal.z + material.shading.w), max(material.shading.z, 0.0001));
    var cap = vec3f(0.0);
    if has_texture(4u) {
        let matcap_uv = normal.xy * vec2f(0.495, -0.495) + 0.5;
        cap = textureSample(matcap_tex, matcap_sampler, matcap_uv).rgb * material.matcap.rgb;
    }
    var rim = fresnel * material.rim.rgb + cap;
    if has_texture(3u) {
        rim *= textureSample(rim_tex, rim_sampler, uv_at(uv, 3u)).rgb;
    }
    return mix(shade, base, ramp) * direct + base * ambient * occlusion +
        rim * mix(1.0, direct * ramp + ambient, material.details.x);
}

fn standard(normal: vec3f, base: vec3f, uv: vec4f, occlusion: f32) -> vec3f {
    let sampled = textureSample(pbr_tex, pbr_sampler, uv_at(uv, 8u));
    let rough = max(material.pbr.y * sampled.g, 0.045);
    let metal = material.pbr.x * sampled.b;
    let halfway = normalize(light + vec3f(0.0, 0.0, 1.0));
    let nl = saturate(dot(normal, light));
    let nv = saturate(normal.z);
    let nh = saturate(dot(normal, halfway));
    let vh = saturate(halfway.z);
    let a2 = pow(rough, 4.0);
    let d = a2 / max(pow(nh * nh * (a2 - 1.0) + 1.0, 2.0), 1e-6);
    let k = pow(rough + 1.0, 2.0) / 8.0;
    let visibility = 0.25 / max((nl * (1.0 - k) + k) * (nv * (1.0 - k) + k), 1e-6);
    let f0 = mix(vec3f(0.04), base, metal);
    let fresnel = f0 + (1.0 - f0) * pow(1.0 - vh, 5.0);
    let diffuse = base * (1.0 - metal);
    return direct * nl * (diffuse * (1.0 - fresnel) + d * visibility * fresnel) + ambient * occlusion * diffuse;
}

fn srgb(color: vec3f) -> vec3f {
    let value = max(color, vec3f(0.0));
    return select(12.92 * value, 1.055 * pow(value, vec3f(1.0 / 2.4)) - 0.055, value > vec3f(0.0031308));
}

fn shade(input: Fragment, front: bool, outline: bool) -> vec4f {
    let uv = animated(input.uv);
    let toon_material = (material.flags.z & 1u) != 0u;
    let unlit = (material.flags.z & 2u) != 0u;
    var albedo = material.base * textureSample(base_tex, base_sampler, uv_at(uv, 0u));
    // MToon defines its base color as factor * texture and ignores COLOR_0; only
    // the glTF core materials, which require it, multiply the vertex color in.
    if !toon_material {
        albedo *= input.color;
    }
    let alpha_mode = material.flags.w;
    let alpha = select(1.0, saturate(albedo.a), alpha_mode == 2u);
    let normal = normal_at(input, front || outline, uv);
    var occlusion = 1.0;
    if has_texture(10u) {
        occlusion = mix(1.0, textureSample(occlusion_tex, occlusion_sampler, uv_at(uv, 10u)).r, material.pbr.w);
    }
    var color = albedo.rgb;
    if toon_material {
        color = toon(normal, albedo.rgb, uv, occlusion);
    } else if !unlit {
        color = standard(normal, albedo.rgb, uv, occlusion);
    }
    if toon_material || !unlit {
        var emission = material.emission.rgb;
        if has_texture(7u) {
            emission *= textureSample(emission_tex, emission_sampler, uv_at(uv, 7u)).rgb;
        }
        color += emission;
    }
    if outline {
        color = material.outline.rgb * mix(vec3f(1.0), color, material.details.z);
    }
    if view.encode_srgb > 0.0 {
        color = srgb(color);
    }
    if alpha_mode == 1u && albedo.a < material.details.w { discard; }
    return vec4f(saturate(color) * alpha, alpha);
}

@fragment fn fragment(input: Fragment, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return shade(input, front, false);
}
@fragment fn fragment_outline(input: Fragment) -> @location(0) vec4f {
    return shade(input, true, true);
}
