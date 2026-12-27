// smooth-wipe: a soft-edged left-to-right wipe from the old wallpaper to
// the new one. copy this file into ~/.config/wallr/effects/ and select it
// with `--effect smooth-wipe`.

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

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let prev = textureSample(prev_tex, prev_sampler, in.uv);
    let next = textureSample(next_tex, next_sampler, in.uv);

    // exact endpoints: no blending artifacts at the seam
    if (uniforms.progress <= 0.0) {
        return prev;
    }
    if (uniforms.progress >= 1.0) {
        return next;
    }

    let feather = 0.06;
    let edge = uniforms.progress * (1.0 + feather * 2.0) - feather;
    let reveal = 1.0 - smoothstep(edge - feather, edge + feather, in.uv.x);
    return mix(prev, next, reveal);
}
