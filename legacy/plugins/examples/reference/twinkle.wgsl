// Star-shaped particles that blink, each at its own pace.
fn shade(p: Particle) -> vec4f {
    let star = max(0.0, 1.0 - abs(p.uv.x - 0.5) * abs(p.uv.y - 0.5) * 40.0);
    let blink = 0.5 + 0.5 * sin(p.time * 8.0 + p.seed * 6.28);
    return vec4f(p.color.rgb, p.color.a * star * blink);
}
