// converts an nv12 frame (full-res y plane + half-res interleaved uv) into
// rgba, so the effects shader has something ordinary to sample.

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// matches `YuvConversion` in renderer/mod.rs - same fields, same order.
struct Conversion {
    range: vec4<f32>,
    red: vec4<f32>,
    green: vec4<f32>,
    blue: vec4<f32>,
};

@group(0) @binding(0) var luma_texture: texture_2d<f32>;
@group(0) @binding(1) var chroma_texture: texture_2d<f32>;
@group(0) @binding(2) var plane_sampler: sampler;
@group(0) @binding(3) var<uniform> conversion: Conversion;

// one oversized triangle instead of a quad: no vertex buffer, no index
// buffer, and the rasterizer clips the parts that fall outside the viewport.
@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    var out: VertexOutput;
    let u = f32((vertex_index << 1u) & 2u);
    let v = f32(vertex_index & 2u);
    out.uv = vec2<f32>(u, 1.0 - v);
    out.clip_position = vec4<f32>(u * 2.0 - 1.0, v * 2.0 - 1.0, 0.0, 1.0);
    return out;
}

// decodes an sRGB-ish value to linear. the yuv matrix below already produces
// display-encoded values, but the rest of the pipeline blends in linear light,
// so we decode here and let the sRGB target re-encode on store.
fn srgb_to_linear(encoded: f32) -> f32 {
    let value = clamp(encoded, 0.0, 1.0);
    if value <= 0.04045 {
        return value / 12.92;
    }
    return pow((value + 0.055) / 1.055, 2.4);
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // luma is one channel, chroma is two (cb, cr) packed in rg.
    let y_sample = textureSample(luma_texture, plane_sampler, in.uv).r;
    let uv_sample = textureSample(chroma_texture, plane_sampler, in.uv).rg;
    // range correction: limited range squeezes into 16..235 / 16..240, the
    // uniform carries offset and scale for both.
    let y = (y_sample - conversion.range.x) * conversion.range.y;
    let cbcr = (uv_sample - vec2<f32>(conversion.range.z)) * conversion.range.w;
    let yuv = vec4<f32>(y, cbcr.x, cbcr.y, 1.0);
    // three dot products: one row of the conversion matrix per output channel.
    let encoded = vec3<f32>(
        dot(conversion.red, yuv),
        dot(conversion.green, yuv),
        dot(conversion.blue, yuv),
    );

    // the sRGB render target applies its encoding after this linear output.
    return vec4<f32>(
        srgb_to_linear(encoded.r),
        srgb_to_linear(encoded.g),
        srgb_to_linear(encoded.b),
        1.0,
    );
}
