// What every shader knows: the output that is drawn, and where on it a character
// stands.

struct View {
    size: vec2f,
    /// Seconds since the renderer started.
    time: f32,
    /// The depth of the character in front of all others.
    front: f32,
    /// Whether the surface stores what is written as it is, so that the shader has
    /// to encode it as sRGB.
    encode_srgb: u32,
}

struct Placement {
    /// Where its feet are, in pixels.
    origin: vec2f,
    /// Pixels per meter.
    scale: f32,
    depth: f32,
}

@group(0) @binding(0) var<uniform> view: View;

/// Where a point falls on the output. `at` is its distance from the feet in
/// pixels, with y upwards, and `z` how far it is in front of them in meters.
///
/// Every character owns one band of the depth range, and only its own shapes vary
/// inside that band, so characters never cut into each other however many there
/// are.
fn on_output(placement: Placement, at: vec2f, z: f32) -> vec4f {
    let pixels = vec2f(at.x, -at.y) + placement.origin;
    let clip = (pixels / view.size * 2.0 - 1.0) * vec2f(1.0, -1.0);
    let band = 1.0 / (max(view.front, 0.0) + 1.0);
    let slot = max(view.front - placement.depth, 0.0);
    let within = clamp(0.5 - z * 2.0, 0.0, 1.0);
    return vec4f(clip, (slot + within) * band, 1.0);
}

