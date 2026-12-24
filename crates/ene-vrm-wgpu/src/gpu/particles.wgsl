// Camera-facing particle quads, on top of `stage.wgsl`. A plugin may replace
// `shade` (appended after this) to color each particle; it returns straight-alpha
// sRGB.

struct Instance {
    position: vec3f,
    size: f32,
    color: vec4f,
    age: f32,
    seed: f32,
    _padding: vec2f,
}

/// What `shade` gets: `uv` spans the quad from (0, 0) to (1, 1), `color` is
/// the emitter's color for this age, `age` runs from 0 at birth to 1 at
/// death, `seed` is a random number in 0..1 fixed per particle, and `time`
/// is seconds since the renderer started.
struct Particle {
    uv: vec2f,
    color: vec4f,
    age: f32,
    seed: f32,
    time: f32,
}

@group(1) @binding(0) var<storage, read> instances: array<Instance>;
@group(1) @binding(1) var<uniform> placement: Placement;

struct Out {
    @builtin(position) clip: vec4f,
    @location(0) uv: vec2f,
    @location(1) color: vec4f,
    @location(2) age: f32,
    @location(3) seed: f32,
}

@vertex fn vertex(@builtin(vertex_index) corner: u32, @builtin(instance_index) index: u32) -> Out {
    var corners = array<vec2f, 6>(
        vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(-1.0, 1.0),
        vec2f(-1.0, 1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
    );
    let at = corners[corner];
    let particle = instances[index];
    let xy = particle.position.xy + at * particle.size * 0.5;
    return Out(
        on_output(placement, xy * placement.scale, particle.position.z),
        vec2f(at.x, -at.y) * 0.5 + 0.5,
        particle.color,
        particle.age,
        particle.seed,
    );
}

fn linear(color: vec3f) -> vec3f {
    let low = color / 12.92;
    let high = pow((color + 0.055) / 1.055, vec3f(2.4));
    return select(high, low, color <= vec3f(0.04045));
}

@fragment fn fragment(input: Out) -> @location(0) vec4f {
    let shaded = shade(Particle(input.uv, input.color, input.age, input.seed, view.time));
    var color = saturate(shaded.rgb);
    // Surfaces that store sRGB take linear color and encode it themselves.
    if view.encode_srgb == 0u {
        color = linear(color);
    }
    let alpha = saturate(shaded.a);
    return vec4f(color * alpha, alpha);
}
