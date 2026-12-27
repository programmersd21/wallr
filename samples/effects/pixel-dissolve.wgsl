// pixel-dissolve: the new wallpaper appears cell by cell in a pseudo-random
// order, the way a mosaic dissolves into place. copy this file into
// ~/.config/wallr/effects/ and select it with `--effect pixel-dissolve`.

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

fn hash(cell: vec2<f32>) -> f32 {
    return fract(sin(dot(cell, vec2<f32>(12.9898, 78.233))) * 43758.5453);
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let prev = textureSample(prev_tex, prev_sampler, in.uv);
    let next = textureSample(next_tex, next_sampler, in.uv);

    if (uniforms.progress <= 0.0) {
        return prev;
    }
    if (uniforms.progress >= 1.0) {
        return next;
    }

    // ~90px cells at 1080p, scaled by the actual output size
    let cells = max(uniforms.resolution / 90.0, vec2<f32>(1.0));
    let cell = floor(in.uv * cells);
    let threshold = hash(cell);
    let reveal = smoothstep(threshold - 0.08, threshold + 0.08, uniforms.progress);
    return mix(prev, next, reveal);
}
