// aurora-reveal: flowing curtains of displaced light sweep diagonally across
// the screen, carrying the new wallpaper in behind a soft glowing front.
// copy this file into ~/.config/wallr/effects/ and select it with
// `--effect aurora-reveal`.

struct Uniforms {
    progress: f32,
    _padding: f32,
    resolution: vec2<f32>,
    image_resolution: vec2<f32>,
    old_image_resolution: vec2<f32>,
}

@group(0) @binding(0) var prev_tex: texture_2d<f32>;
@group(0) @binding(1) var prev_sampler: sampler;
@group(1) @binding(0) var next_tex: texture_2d<f32>;
@group(1) @binding(1) var next_sampler: sampler;
@group(2) @binding(0) var<uniform> uniforms: Uniforms;

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

fn clamp_uv(u: vec2<f32>) -> vec2<f32> {
    return clamp(u, vec2<f32>(0.001), vec2<f32>(0.999));
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let p = uniforms.progress;
    let prev = textureSample(prev_tex, prev_sampler, in.uv);
    let next = textureSample(next_tex, next_sampler, in.uv);

    if (p <= 0.0) {
        return prev;
    }
    if (p >= 1.0) {
        return next;
    }

    let envelope = sin(p * 3.14159265);

    // curtain displacement: layered sines flowing along the diagonal,
    // strongest mid-transition and gone at both endpoints
    let flow = vec2<f32>(
        sin(in.uv.y * 9.0 + p * 5.0) * 0.018,
        cos(in.uv.x * 7.0 - p * 4.0) * 0.014,
    ) * envelope;
    // diagonal reveal front, wobbled by the same flow so the edge breathes
    let diagonal = in.uv.x * 0.75 + in.uv.y * 0.45;
    let wobble = sin(in.uv.y * 11.0 + p * 6.0) * 0.03 * envelope;
    let front = mix(-0.05, 1.25, p) + wobble;
    let reveal = 1.0 - smoothstep(front - 0.10, front + 0.02, diagonal);

    let old_col = textureSample(prev_tex, prev_sampler, clamp_uv(in.uv + flow * p));
    let new_col = textureSample(next_tex, next_sampler, clamp_uv(in.uv - flow * (1.0 - p)));
    var color = mix(old_col, new_col, reveal);

    // soft aurora glow riding the reveal front
    let glow = exp(-pow((diagonal - front) / 0.09, 2.0)) * envelope;
    let aurora_tint = vec3<f32>(0.25, 0.85, 0.55) * 0.18 + vec3<f32>(0.10, 0.15, 0.35) * 0.10;
    color = vec4<f32>(clamp(color.rgb + aurora_tint * glow, vec3<f32>(0.0), vec3<f32>(1.0)), color.a);
    return color;
}
