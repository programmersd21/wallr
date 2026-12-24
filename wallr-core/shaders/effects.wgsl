// transition shader: blends the old wallpaper (group 0) with the new one
// (group 1) according to `effect_type`. the arm numbering must match
// wallr-common's effect.rs - `compute_effect_uniforms` assigns it.

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@group(0) @binding(0) var t_diffuse1: texture_2d<f32>;
@group(0) @binding(1) var s_diffuse1: sampler;
@group(1) @binding(0) var t_diffuse2: texture_2d<f32>;
@group(1) @binding(1) var s_diffuse2: sampler;

// mirrors `Uniforms` in renderer/mod.rs: same fields, same order, same
// padding. changing one side without the other gives garbage, not an error.
struct Uniforms {
    time: f32,
    progress: f32, // 0.0 to 1.0
    effect_type: u32,
    padding: u32,
    resolution: vec2<f32>,
    image_resolution: vec2<f32>,
    old_image_resolution: vec2<f32>,
    param_a: f32,
    param_b: f32,
    param_c: f32,
    param_d: f32,
    origin: vec2<f32>,
    direction: vec2<f32>,
    easing: u32,
    scaling_mode: u32, // 0=Fill, 1=Fit, 2=Stretch, 3=Center, 4=Tile
    fx_brightness: f32,
    fx_contrast: f32,
    fx_saturation: f32,
    fx_gamma: f32,
    fx_blur: f32,
    fx_grayscale: f32,
    fx_sepia: f32,
    fx_vignette: f32,
};

@group(2) @binding(0) var<uniform> uniforms: Uniforms;

// fullscreen triangle from vertex_index, no buffers needed.
@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    var out: VertexOutput;
    let u = f32((vertex_index << 1u) & 2u);
    let v = f32(vertex_index & 2u);
    out.uv = vec2<f32>(u, 1.0 - v);
    out.clip_position = vec4<f32>(u * 2.0 - 1.0, v * 2.0 - 1.0, 0.0, 1.0);
    return out;
}

// ---------------------------------------------------------------------------
// easing functions (mirrors the Easing enum in wallr-common)
// 0 = linear, 1 = ease_in, 2 = ease_out, 3 = ease_in_out
// bezier isn't here: it's pre-baked into `progress` on the cpu.
// ---------------------------------------------------------------------------

// quintic smootherstep (C2 continuous): zero velocity and acceleration at ends
fn ease_in_out(t: f32) -> f32 {
    return t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
}

fn ease_in(t: f32) -> f32 {
    return t * t * t;
}

fn ease_out(t: f32) -> f32 {
    let u = 1.0 - t;
    return 1.0 - u * u * u;
}

fn apply_easing(t: f32, mode: u32) -> f32 {
    if (mode == 0u) {
        return t;
    }
    if (mode == 1u) {
        return ease_in(t);
    }
    if (mode == 2u) {
        return ease_out(t);
    }
    return ease_in_out(t);
}

// ---------------------------------------------------------------------------
// wallpaper uv scaling - maps screen uv into image uv for each ScalingMode
// ---------------------------------------------------------------------------

// fill: cover the screen, cropping the overflowing axis.
fn cover_uv(uv: vec2<f32>, image_resolution: vec2<f32>, screen_resolution: vec2<f32>) -> vec2<f32> {
    let screen_ratio = screen_resolution.x / max(screen_resolution.y, 1.0);
    let image_ratio = image_resolution.x / max(image_resolution.y, 1.0);
    var result = uv;
    if (screen_ratio > image_ratio) {
        result.y = (uv.y - 0.5) * (image_ratio / screen_ratio) + 0.5;
    } else {
        result.x = (uv.x - 0.5) * (screen_ratio / image_ratio) + 0.5;
    }
    return result;
}

// fit: whole image visible, with the remaining screen area letterboxed.
fn fit_uv(uv: vec2<f32>, image_resolution: vec2<f32>, screen_resolution: vec2<f32>) -> vec2<f32> {
    let screen_ratio = screen_resolution.x / max(screen_resolution.y, 1.0);
    let image_ratio = image_resolution.x / max(image_resolution.y, 1.0);
    var result = uv;
    if (screen_ratio > image_ratio) {
        let scale = screen_ratio / image_ratio;
        result.x = (uv.x - 0.5) * scale + 0.5;
    } else {
        let scale = image_ratio / screen_ratio;
        result.y = (uv.y - 0.5) * scale + 0.5;
    }
    return result;
}

// stretch: just squash the image onto the screen.
fn stretch_uv(uv: vec2<f32>) -> vec2<f32> {
    return uv;
}

// center: native size, centered, aspect preserved.
fn center_uv(uv: vec2<f32>, image_resolution: vec2<f32>, screen_resolution: vec2<f32>) -> vec2<f32> {
    let img_w = image_resolution.x / max(screen_resolution.x, 1.0);
    let img_h = image_resolution.y / max(screen_resolution.y, 1.0);
    let offset_x = (1.0 - img_w) * 0.5;
    let offset_y = (1.0 - img_h) * 0.5;
    let result = (uv - vec2<f32>(offset_x, offset_y)) / vec2<f32>(max(img_w, 0.001), max(img_h, 0.001));
    return result;
}

fn sample_wallpaper(tex: texture_2d<f32>, samp: sampler, uv: vec2<f32>) -> vec4<f32> {
    if (any(uv < vec2<f32>(0.0)) || any(uv > vec2<f32>(1.0))) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    return textureSample(tex, samp, uv);
}

// tile: repeat the image at native size across the screen.
fn tile_uv(uv: vec2<f32>, image_resolution: vec2<f32>, screen_resolution: vec2<f32>) -> vec2<f32> {
    let scale_x = screen_resolution.x / max(image_resolution.x, 1.0);
    let scale_y = screen_resolution.y / max(image_resolution.y, 1.0);
    let tiled = uv * vec2<f32>(scale_x, scale_y);
    return fract(tiled);
}

// dispatch on the numeric mode (see the Uniforms comment). fill is the
// fallthrough, deliberately: it's the default.
fn scale_uv(uv: vec2<f32>, image_resolution: vec2<f32>, screen_resolution: vec2<f32>, mode: u32) -> vec2<f32> {
    if (mode == 1u) {
        return fit_uv(uv, image_resolution, screen_resolution);
    }
    if (mode == 2u) {
        return stretch_uv(uv);
    }
    if (mode == 3u) {
        return center_uv(uv, image_resolution, screen_resolution);
    }
    if (mode == 4u) {
        return tile_uv(uv, image_resolution, screen_resolution);
    }
    return cover_uv(uv, image_resolution, screen_resolution);
}

// ---------------------------------------------------------------------------
// transition geometry & reveal math
// ---------------------------------------------------------------------------

// quintic smootherstep: zero edge velocity and acceleration at both ends.
fn smootherstep(edge0: f32, edge1: f32, value: f32) -> f32 {
    let width = max(edge1 - edge0, 0.0001);
    let t = clamp((value - edge0) / width, 0.0, 1.0);
    return t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
}

// x is aspect-corrected so a "circle" is round on a 16:9 screen, not an
// ellipse.
fn circular_distance(uv: vec2<f32>, origin: vec2<f32>, resolution: vec2<f32>) -> f32 {
    let aspect = resolution.x / max(resolution.y, 1.0);
    return distance(vec2<f32>(uv.x * aspect, uv.y), vec2<f32>(origin.x * aspect, origin.y));
}

// distance from origin to the farthest corner, so a reveal at progress 1.0
// has covered the whole screen no matter where the origin sits.
fn circular_max_radius(origin: vec2<f32>, resolution: vec2<f32>) -> f32 {
    let aspect = resolution.x / max(resolution.y, 1.0);
    let far = vec2<f32>(
        select(0.0, aspect, origin.x < 0.5),
        select(0.0, 1.0, origin.y < 0.5)
    );
    return distance(far, vec2<f32>(origin.x * aspect, origin.y));
}

// 1 = show new image, 0 = show old. the smootherstep band is the soft edge,
// `edge_offset` lets callers wobble the radius (the wave effect does).
fn circular_reveal(
    uv: vec2<f32>,
    origin: vec2<f32>,
    resolution: vec2<f32>,
    progress: f32,
    feather: f32,
    edge_offset: f32,
) -> f32 {
    let max_radius = circular_max_radius(origin, resolution);
    let radius = progress * (max_radius + feather) + edge_offset;
    let distance_from_origin = circular_distance(uv, origin, resolution);
    return 1.0 - smootherstep(radius - feather, radius + feather, distance_from_origin);
}

// the same circle, shrinking instead of growing: everything outside the
// radius is revealed.
fn circular_outer_reveal(
    uv: vec2<f32>,
    origin: vec2<f32>,
    resolution: vec2<f32>,
    progress: f32,
    feather: f32,
) -> f32 {
    let max_radius = circular_max_radius(origin, resolution);
    let radius = (1.0 - progress) * (max_radius + feather);
    let distance_from_origin = circular_distance(uv, origin, resolution);
    return smootherstep(radius - feather, radius + feather, distance_from_origin);
}

// directional linear wipe: standard linear sweep matching awww / swww wipe
fn linear_wipe_reveal(
    uv: vec2<f32>,
    direction: vec2<f32>,
    progress: f32,
    feather: f32,
) -> f32 {
    let dir_len = length(direction);
    var d = vec2<f32>(1.0, 0.0);
    if (dir_len > 0.001) {
        d = direction / dir_len;
    }
    // coord is positive on the side the new image enters from (the
    // direction points toward the entry edge). the sweep edge starts at
    // the entry side and travels to the far side, so by progress 1.0 the
    // whole screen shows the new image.
    let half_span = 0.5 * (abs(d.x) + abs(d.y));
    let coord = dot(uv - vec2<f32>(0.5, 0.5), d);
    let f = max(feather, 0.001);
    let threshold = mix(half_span + f, -half_span - f, progress);
    return smootherstep(threshold - f, threshold + f, coord);
}

// ---------------------------------------------------------------------------
// fragment entry point
// ---------------------------------------------------------------------------

// the order matters (a gamma after contrast looks different from before), and
// it's the order the config docs promise. each step is skipped when neutral.
fn apply_image_effects(color: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
    var rgb = color.rgb;

    // 1. Brightness (additive)
    rgb = rgb + vec3<f32>(uniforms.fx_brightness);

    // 2. Contrast (around mid-grey 0.5)
    rgb = (rgb - vec3<f32>(0.5)) * uniforms.fx_contrast + vec3<f32>(0.5);

    // 3. Saturation (Rec. 709 luma)
    let luma = dot(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(0.2126, 0.7152, 0.0722));
    rgb = mix(vec3<f32>(luma), rgb, uniforms.fx_saturation);

    // 4. Gamma
    rgb = pow(max(rgb, vec3<f32>(0.0)), vec3<f32>(1.0 / max(uniforms.fx_gamma, 0.05)));

    // 5. Grayscale
    if (uniforms.fx_grayscale > 0.0) {
        let g = dot(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(0.2126, 0.7152, 0.0722));
        rgb = mix(rgb, vec3<f32>(g), clamp(uniforms.fx_grayscale, 0.0, 1.0));
    }

    // 6. Sepia
    if (uniforms.fx_sepia > 0.0) {
        let sepia_r = dot(rgb, vec3<f32>(0.393, 0.769, 0.189));
        let sepia_g = dot(rgb, vec3<f32>(0.349, 0.686, 0.168));
        let sepia_b = dot(rgb, vec3<f32>(0.272, 0.534, 0.131));
        rgb = mix(rgb, vec3<f32>(sepia_r, sepia_g, sepia_b), clamp(uniforms.fx_sepia, 0.0, 1.0));
    }

    // 7. Vignette
    if (uniforms.fx_vignette > 0.0) {
        let d = distance(uv, vec2<f32>(0.5, 0.5));
        let vig = smoothstep(0.35, 0.85, d) * clamp(uniforms.fx_vignette, 0.0, 1.0);
        rgb = rgb * (1.0 - vig);
    }

    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), color.a);
}

// 9-tap blur: center quad + 4 edge taps + 4 corner taps with gaussian-ish
// weights. only used when fx_blur is on; the plain sample is the fast path.
fn sample_with_blur(tex: texture_2d<f32>, samp: sampler, uv: vec2<f32>, res: vec2<f32>) -> vec4<f32> {
    if (uniforms.fx_blur <= 0.01) {
        return textureSample(tex, samp, uv);
    }
    let step_uv = vec2<f32>(uniforms.fx_blur) / max(res, vec2<f32>(1.0));
    // 9-tap Gaussian-weighted kernel
    var acc = textureSample(tex, samp, uv) * 0.25;
    acc += textureSample(tex, samp, clamp(uv + vec2<f32>(step_uv.x, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))) * 0.125;
    acc += textureSample(tex, samp, clamp(uv - vec2<f32>(step_uv.x, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))) * 0.125;
    acc += textureSample(tex, samp, clamp(uv + vec2<f32>(0.0, step_uv.y), vec2<f32>(0.0), vec2<f32>(1.0))) * 0.125;
    acc += textureSample(tex, samp, clamp(uv - vec2<f32>(0.0, step_uv.y), vec2<f32>(0.0), vec2<f32>(1.0))) * 0.125;
    acc += textureSample(tex, samp, clamp(uv + vec2<f32>(step_uv.x, step_uv.y), vec2<f32>(0.0), vec2<f32>(1.0))) * 0.0625;
    acc += textureSample(tex, samp, clamp(uv + vec2<f32>(-step_uv.x, step_uv.y), vec2<f32>(0.0), vec2<f32>(1.0))) * 0.0625;
    acc += textureSample(tex, samp, clamp(uv + vec2<f32>(step_uv.x, -step_uv.y), vec2<f32>(0.0), vec2<f32>(1.0))) * 0.0625;
    acc += textureSample(tex, samp, clamp(uv + vec2<f32>(-step_uv.x, -step_uv.y), vec2<f32>(0.0), vec2<f32>(1.0))) * 0.0625;
    return acc;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let uv = in.uv;
    let raw_p = clamp(uniforms.progress, 0.0, 1.0);
    let p = apply_easing(raw_p, uniforms.easing);

    // both images are sampled through their own scaling mode - the two
    // wallpapers can have different resolutions.
    let uv_old = scale_uv(uv, uniforms.old_image_resolution, uniforms.resolution, uniforms.scaling_mode);
    let uv_new = scale_uv(uv, uniforms.image_resolution, uniforms.resolution, uniforms.scaling_mode);

    // exact endpoint frames guarantee zero blending artifacts at start/end
    if (uniforms.progress <= 0.0) {
        return apply_image_effects(sample_with_blur(t_diffuse1, s_diffuse1, uv_old, uniforms.old_image_resolution), uv);
    }
    if (uniforms.progress >= 1.0) {
        return apply_image_effects(sample_with_blur(t_diffuse2, s_diffuse2, uv_new, uniforms.image_resolution), uv);
    }

    // 0: Fade / Simple (pure smooth crossfade)
    if (uniforms.effect_type == 0u) {
        let color1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old);
        let color2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new);
        let opacity = mix(uniforms.param_a, uniforms.param_b, p);
        return mix(color1, color2, clamp(opacity, 0.0, 1.0));
    }

    // 1: Directional Linear Wipe (awww / swww style linear angled sweep)
    else if (uniforms.effect_type == 1u) {
        // Tight feather: awww-style reveals are pixel-sharp, not soft bands.
        let softness = clamp(max(uniforms.param_a, 0.002), 0.002, 0.25);
        let reveal = linear_wipe_reveal(uv, uniforms.direction, p, softness);
        let color1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old);
        let color2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new);
        return mix(color1, color2, reveal);
    }

    // 2: Slide (Smooth directional translation wipe without cropping artifacts)
    else if (uniforms.effect_type == 2u) {
        let softness = 0.004;
        let reveal = linear_wipe_reveal(uv, uniforms.direction, p, softness);
        let color1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old);
        let color2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new);
        return mix(color1, color2, reveal);
    }

    // 3: Wave reveal (organic oscillating border)
    else if (uniforms.effect_type == 3u) {
        let wave_freq = max(uniforms.param_a, 0.1);
        let wave_amp = max(uniforms.param_b, 0.0);
        let dist = circular_distance(uv, uniforms.origin, uniforms.resolution);
        let envelope = sin(raw_p * 3.14159265);
        let wave = sin(dist * wave_freq * 6.2831853 - raw_p * 6.2831853) * wave_amp * envelope;
        let edge = circular_reveal(uv, uniforms.origin, uniforms.resolution, p, 0.004, wave);
        let color1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old);
        let color2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new);
        return mix(color1, color2, edge);
    }

    // 4: Grow / Center (expanding circle from origin, swww-style)
    else if (uniforms.effect_type == 4u) {
        let edge = circular_reveal(uv, uniforms.origin, uniforms.resolution, p, 0.004, 0.0);
        let color1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old);
        let color2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new);
        return mix(color1, color2, edge);
    }

    // 5: Outer (shrinking circle toward origin, swww-style)
    else if (uniforms.effect_type == 5u) {
        let edge = circular_outer_reveal(uv, uniforms.origin, uniforms.resolution, p, 0.004);
        let color1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old);
        let color2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new);
        return mix(color1, color2, edge);
    }

    // 6: Liquid Glass (smooth organic refraction displacement)
    else if (uniforms.effect_type == 6u) {
        let intensity = max(uniforms.param_a, 0.1);
        let env = sin(p * 3.14159265);
        let d = uv - vec2<f32>(0.5, 0.5);
        let r = length(d);
        let ripple = sin(r * 18.0 - p * 8.0) * 0.025 * env * intensity;
        let offset = vec2<f32>(
            cos(uv.y * 12.0 + p * 6.0) * 0.015 * env * intensity,
            sin(uv.x * 12.0 - p * 6.0) * 0.015 * env * intensity
        ) + normalize(d + vec2<f32>(0.0001, 0.0001)) * ripple;
        let c1 = sample_wallpaper(t_diffuse1, s_diffuse1, clamp(uv_old + offset * p, vec2<f32>(0.0), vec2<f32>(1.0)));
        let c2 = sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new - offset * (1.0 - p), vec2<f32>(0.0), vec2<f32>(1.0)));
        let reveal = smoothstep(0.0, 1.0, p + (sin(uv.x * 7.0 + uv.y * 5.0) * 0.12) * env);
        return mix(c1, c2, reveal);
    }

    // 7: Cross Zoom (radial zoom + lightweight 5-tap blur)
    else if (uniforms.effect_type == 7u) {
        let intensity = max(uniforms.param_a, 0.1);
        let env = sin(p * 3.14159265);
        let center = vec2<f32>(0.5, 0.5);
        let to_center = center - uv;
        let zoom_out = 1.0 + p * 0.35 * intensity;
        let zoom_in = 1.0 + (1.0 - p) * 0.35 * intensity;
        let z_old = (uv_old - center) / zoom_out + center;
        let z_new = (uv_new - center) / zoom_in + center;
        let blur_dir = to_center * 0.06 * env * intensity;
        var acc1 = vec4<f32>(0.0);
        var acc2 = vec4<f32>(0.0);
        for (var i: i32 = -2; i <= 2; i = i + 1) {
            let s = f32(i) * 0.5;
            acc1 += sample_wallpaper(t_diffuse1, s_diffuse1, clamp(z_old + blur_dir * s, vec2<f32>(0.0), vec2<f32>(1.0)));
            acc2 += sample_wallpaper(t_diffuse2, s_diffuse2, clamp(z_new + blur_dir * s, vec2<f32>(0.0), vec2<f32>(1.0)));
        }
        return mix(acc1 * 0.2, acc2 * 0.2, p);
    }

    // 8: RGB Glitch (independent RGB channel displacement)
    else if (uniforms.effect_type == 8u) {
        let intensity = max(uniforms.param_a, 0.1);
        let env = sin(p * 3.14159265);
        let band = floor(uv.y * 24.0);
        let jitter = fract(sin(band * 12.9898 + floor(p * 12.0) * 78.233) * 43758.5453) * 2.0 - 1.0;
        let shift = (0.03 * intensity * env) * (0.5 + 0.5 * jitter);
        let r1 = sample_wallpaper(t_diffuse1, s_diffuse1, clamp(uv_old + vec2<f32>(shift, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))).r;
        let g1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old).g;
        let b1 = sample_wallpaper(t_diffuse1, s_diffuse1, clamp(uv_old - vec2<f32>(shift, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))).b;
        let r2 = sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new - vec2<f32>(shift, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))).r;
        let g2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new).g;
        let b2 = sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new + vec2<f32>(shift, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))).b;
        let c1 = vec4<f32>(r1, g1, b1, 1.0);
        let c2 = vec4<f32>(r2, g2, b2, 1.0);
        return mix(c1, c2, p);
    }

    // 9: Liquid Warp (smooth noise-based organic UV displacement)
    else if (uniforms.effect_type == 9u) {
        let intensity = max(uniforms.param_a, 0.1);
        let env = sin(p * 3.14159265);
        let n1 = sin(uv.x * 9.0 + p * 4.0) * cos(uv.y * 7.0 - p * 3.0);
        let n2 = cos(uv.x * 6.0 - p * 3.5) * sin(uv.y * 11.0 + p * 4.5);
        let warp = vec2<f32>(n1, n2) * 0.045 * env * intensity;
        let c1 = sample_wallpaper(t_diffuse1, s_diffuse1, clamp(uv_old + warp * p, vec2<f32>(0.0), vec2<f32>(1.0)));
        let c2 = sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new - warp * (1.0 - p), vec2<f32>(0.0), vec2<f32>(1.0)));
        return mix(c1, c2, p);
    }

    // 10: Light Sweep (diagonal moving light beam + luminance reveal)
    else if (uniforms.effect_type == 10u) {
        let intensity = max(uniforms.param_a, 0.1);
        let sweep = uv.x * 0.7 + uv.y * 0.3;
        let beam_pos = mix(-0.25, 1.25, p);
        let reveal = smoothstep(beam_pos - 0.12, beam_pos + 0.08, sweep);
        let beam = exp(-pow((sweep - beam_pos) / 0.12, 2.0)) * 0.35 * intensity * sin(p * 3.14159265);
        let c1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old);
        let c2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new);
        let base = mix(c2, c1, reveal);
        return vec4<f32>(clamp(base.rgb + vec3<f32>(beam), vec3<f32>(0.0), vec3<f32>(1.0)), base.a);
    }

    // 11: Mosaic Dissolve (procedural geometric tile reveal)
    else if (uniforms.effect_type == 11u) {
        let tiles = max(12.0, 20.0 * max(uniforms.param_a, 0.5));
        let cell = floor(uv * vec2<f32>(tiles, tiles * (uniforms.resolution.y / max(uniforms.resolution.x, 1.0))));
        let rnd = fract(sin(dot(cell, vec2<f32>(12.9898, 78.233))) * 43758.5453);
        let reveal = smoothstep(rnd * 0.75, rnd * 0.75 + 0.25, p);
        let c1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old);
        let c2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new);
        return mix(c1, c2, reveal);
    }

    // 12: Ripple Wipe (concentric water-like ripple distortion)
    else if (uniforms.effect_type == 12u) {
        let intensity = max(uniforms.param_a, 0.1);
        let d = uv - vec2<f32>(0.5, 0.5);
        let dist = length(d);
        let env = sin(p * 3.14159265);
        let ripple = sin(dist * 32.0 - p * 14.0) * 0.028 * env * intensity;
        let offset = normalize(d + vec2<f32>(0.0001, 0.0001)) * ripple;
        let c1 = sample_wallpaper(t_diffuse1, s_diffuse1, clamp(uv_old + offset, vec2<f32>(0.0), vec2<f32>(1.0)));
        let c2 = sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new - offset, vec2<f32>(0.0), vec2<f32>(1.0)));
        let reveal = smoothstep(dist - 0.12, dist + 0.02, p * 0.82);
        return mix(c1, c2, reveal);
    }

    // 13: Doorway (double-door split opening to reveal incoming wallpaper)
    else if (uniforms.effect_type == 13u) {
        let half_open = p * 0.5;
        let dist_from_mid = abs(uv.x - 0.5);
        if (dist_from_mid < half_open) {
            let scale = mix(0.88, 1.0, p);
            let inner_uv = (uv_new - vec2<f32>(0.5, 0.5)) / max(scale, 0.001) + vec2<f32>(0.5, 0.5);
            return sample_wallpaper(t_diffuse2, s_diffuse2, clamp(inner_uv, vec2<f32>(0.0), vec2<f32>(1.0)));
        }
        let side = select(-1.0, 1.0, uv.x >= 0.5);
        let shifted = vec2<f32>(uv_old.x - side * half_open, uv_old.y);
        return sample_wallpaper(t_diffuse1, s_diffuse1, clamp(shifted, vec2<f32>(0.0), vec2<f32>(1.0)));
    }

    // 14: Swirl (smooth rotational vortex from center)
    else if (uniforms.effect_type == 14u) {
        let intensity = max(uniforms.param_a, 0.1);
        let center = vec2<f32>(0.5, 0.5);
        let d = uv - center;
        let radius = length(d);
        let env = sin(p * 3.14159265);
        let max_r = 0.72;
        var angle = 0.0;
        if (radius < max_r) {
            let pct = (max_r - radius) / max_r;
            angle = pct * pct * 4.5 * env * intensity;
        }
        let s = sin(angle);
        let c = cos(angle);
        let rot = vec2<f32>(d.x * c - d.y * s, d.x * s + d.y * c);
        let uv1 = clamp(uv_old + (rot - d), vec2<f32>(0.0), vec2<f32>(1.0));
        let uv2 = clamp(uv_new + (rot - d) * 0.5, vec2<f32>(0.0), vec2<f32>(1.0));
        return mix(
            sample_wallpaper(t_diffuse1, s_diffuse1, uv1),
            sample_wallpaper(t_diffuse2, s_diffuse2, uv2),
            p
        );
    }

    // 15: Pixelize (progressive pixelation dissolve)
    else if (uniforms.effect_type == 15u) {
        let intensity = max(uniforms.param_a, 0.25);
        let env = sin(p * 3.14159265);
        let blocks = max(6.0, mix(240.0, 14.0 / intensity, env));
        let grid = vec2<f32>(blocks, blocks * (uniforms.resolution.y / max(uniforms.resolution.x, 1.0)));
        let p_old = (floor(uv_old * grid) + 0.5) / grid;
        let p_new = (floor(uv_new * grid) + 0.5) / grid;
        return mix(
            sample_wallpaper(t_diffuse1, s_diffuse1, clamp(p_old, vec2<f32>(0.0), vec2<f32>(1.0))),
            sample_wallpaper(t_diffuse2, s_diffuse2, clamp(p_new, vec2<f32>(0.0), vec2<f32>(1.0))),
            p
        );
    }

    // 16: Tracing / Sketch (calm, non-blazing Sobel pen-stroke -> fill -> reveal)
    else if (uniforms.effect_type == 16u) {
        let intensity = clamp(uniforms.param_a, 0.25, 2.0);
        let t = p;
        let texel = 1.0 / max(uniforms.image_resolution, vec2<f32>(1.0));
        let luma_w = vec3<f32>(0.2126, 0.7152, 0.0722);

        // Aspect-ratio-corrected sweep distance from top-to-bottom (smooth linear motion)
        let aspect = uniforms.resolution.x / max(uniforms.resolution.y, 1.0);
        let orig = uniforms.origin;
        let sweep_d = length((uv - orig) * vec2<f32>(aspect, 1.0)) / max(length(vec2<f32>(aspect, 1.0)), 0.001);

        // 3x3 Sobel edge detection with calm threshold (only primary silhouettes, no clutter)
        let tl = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new + vec2<f32>(-texel.x, -texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let tc = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new + vec2<f32>(0.0, -texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let tr = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new + vec2<f32>(texel.x, -texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let ml = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new + vec2<f32>(-texel.x, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let mr = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new + vec2<f32>(texel.x, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let bl = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new + vec2<f32>(-texel.x, texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let bc = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new + vec2<f32>(0.0, texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let br = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_new + vec2<f32>(texel.x, texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);

        let gx = -tl - 2.0 * ml - bl + tr + 2.0 * mr + br;
        let gy = -tl - 2.0 * tc - tr + bl + 2.0 * bc + br;
        let edge_mag = sqrt(gx * gx + gy * gy) * 1.15 * intensity;
        let edge = smoothstep(0.32, 0.85, edge_mag);

        let c1 = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old).rgb;
        let c2 = sample_wallpaper(t_diffuse2, s_diffuse2, uv_new).rgb;

        // Soft dimmed stage so the subtle stroke reads cleanly without flashing white
        let dim = smoothstep(0.0, 0.20, t) * (1.0 - smoothstep(0.75, 1.0, t));
        let stage = c1 * (1.0 - 0.22 * dim);

        // Moving drawing front (0.0 -> 0.55)
        let draw_pos = smoothstep(0.0, 0.55, t) * 1.15;
        let already_drawn = 1.0 - smoothstep(draw_pos - 0.06, draw_pos + 0.01, sweep_d);
        let active_tip = exp(-pow((sweep_d - draw_pos) / 0.025, 2.0)) * sin(3.14159265 * clamp(t / 0.60, 0.0, 1.0));

        // Muted, tasteful ink derived from incoming wallpaper (never pure white)
        let ink = mix(vec3<f32>(0.18, 0.20, 0.24), c2 * 0.85, 0.65);
        let tip_col = mix(c2 * 0.9, vec3<f32>(0.68, 0.72, 0.76), 0.35);
        let line_fade = 1.0 - smoothstep(0.60, 0.95, t);
        var col = mix(stage, ink, edge * already_drawn * 0.78 * line_fade);
        col = mix(col, tip_col, edge * active_tip * 0.65);

        // Smooth color fill follows gently behind the drawing front (0.28 -> 1.0)
        let fill_pos = smoothstep(0.28, 1.0, t) * 1.18;
        let fill_mask = 1.0 - smoothstep(fill_pos - 0.18, fill_pos + 0.06, sweep_d);
        col = mix(col, c2, fill_mask);

        return vec4<f32>(clamp(col, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
    }

    // 17: Character Trace (nonchalant outline + stage step-back + 4px cell fill & world spread)
    else if (uniforms.effect_type == 17u) {
        let intensity = max(uniforms.param_a, 0.25);
        let t = p;
        let z_ch = 1.0 + 0.03 * (1.0 - smoothstep(0.0, 1.0, t));
        let z_bg = 1.0 + 0.015 * (1.0 - smoothstep(0.0, 1.0, t));

        let uv_ch = clamp(vec2<f32>(0.5, 0.5) + (uv_new - vec2<f32>(0.5, 0.5)) / z_ch, vec2<f32>(0.0), vec2<f32>(1.0));
        let uv_bg = clamp(vec2<f32>(0.5, 0.5) + (uv_new - vec2<f32>(0.5, 0.5)) / z_bg, vec2<f32>(0.0), vec2<f32>(1.0));

        // Stage steps back: 25% greyer, 20% darker
        let back = smoothstep(0.0, 0.18, t);
        let st_raw = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old).rgb;
        let st_luma = dot(st_raw, vec3<f32>(0.299, 0.587, 0.114));
        let st = mix(st_raw, vec3<f32>(st_luma), 0.25 * back) * (1.0 - 0.2 * back);

        // 4px crisp cells
        let grid = max(uniforms.resolution / 4.0, vec2<f32>(1.0));
        let cuv = (floor(uv_new * grid) + 0.5) / grid;
        let cuv_ch = clamp(vec2<f32>(0.5, 0.5) + (cuv - vec2<f32>(0.5, 0.5)) / z_ch, vec2<f32>(0.0), vec2<f32>(1.0));

        // Sobel contour on incoming image
        let texel = 1.5 / max(uniforms.image_resolution, vec2<f32>(1.0));
        let luma_w = vec3<f32>(0.2126, 0.7152, 0.0722);
        let tl = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_ch + vec2<f32>(-texel.x, -texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let tr = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_ch + vec2<f32>(texel.x, -texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let bl = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_ch + vec2<f32>(-texel.x, texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let br = dot(sample_wallpaper(t_diffuse2, s_diffuse2, clamp(uv_ch + vec2<f32>(texel.x, texel.y), vec2<f32>(0.0), vec2<f32>(1.0))).rgb, luma_w);
        let edge = clamp(length(vec2<f32>(tr - bl, tl - br)) * 2.8 * intensity, 0.0, 1.0);

        // Character fills in from outline, then world spreads outward in 4px cells
        let ti = smoothstep(0.32, 0.64, t);
        let to_out = smoothstep(0.45, 0.95, t);
        let cell_noise = fract(sin(dot(floor(cuv_ch * grid), vec2<f32>(127.1, 311.7))) * 43758.5453);
        let dist_center = length(cuv - vec2<f32>(0.5, 0.48)) * 1.3 + cell_noise * 0.18;

        let new_ch = sample_wallpaper(t_diffuse2, s_diffuse2, uv_ch).rgb;
        let new_bg = sample_wallpaper(t_diffuse2, s_diffuse2, uv_bg).rgb;
        let c_in = select(st, new_ch, dist_center <= ti * 1.15);
        let c_out = select(st, new_bg, dist_center <= to_out * 1.25);
        var col = mix(c_out, c_in, smoothstep(0.2, 0.6, edge + (1.0 - dist_center) * 0.35));

        // Thin quiet ink line drawn from top of every contour, fading out as character fills
        let draw_p = smoothstep(0.02, 0.35, t);
        let fade_line = 1.0 - smoothstep(0.45, 0.70, t);
        if (uv.y <= draw_p && fade_line > 0.0) {
            let ink = vec3<f32>(0.92, 0.94, 0.97);
            col = mix(col, ink, edge * 0.75 * fade_line);
        }

        return vec4<f32>(clamp(col, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
    }

    // 18: Organic Colony / Contagion (4px crisp cells, ragged organic fronts, ember burn + sparks)
    else if (uniforms.effect_type == 18u) {
        let life = 0.05;
        let energy = sin(3.14159265 * p);
        let T = p * (1.0 + life + 0.01) - 0.01;

        let grid = max(uniforms.resolution / 4.0, vec2<f32>(1.0));
        let cell = floor(uv * grid);
        let flick = fract(sin(dot(cell, vec2<f32>(127.1, 311.7))) * 43758.5453);

        // Multi-octave organic arrival time per 4px cell
        let aspect = uniforms.resolution.x / max(uniforms.resolution.y, 1.0);
        let q = vec2<f32>((cell.x / grid.x) * aspect, cell.y / grid.y) * 6.5;
        let i0 = floor(q);
        let f0 = fract(q);
        let u0 = f0 * f0 * (3.0 - 2.0 * f0);
        let n00 = fract(sin(dot(i0, vec2<f32>(127.1, 311.7))) * 43758.5453);
        let n10 = fract(sin(dot(i0 + vec2<f32>(1.0, 0.0), vec2<f32>(127.1, 311.7))) * 43758.5453);
        let n01 = fract(sin(dot(i0 + vec2<f32>(0.0, 1.0), vec2<f32>(127.1, 311.7))) * 43758.5453);
        let n11 = fract(sin(dot(i0 + vec2<f32>(1.0, 1.0), vec2<f32>(127.1, 311.7))) * 43758.5453);
        let base_n = mix(mix(n00, n10, u0.x), mix(n01, n11, u0.x), u0.y);
        let a = clamp(base_n * 0.82 + flick * 0.18, 0.0, 1.0);

        let ember = vec3<f32>(1.0, 0.52, 0.22);
        let hot = mix(ember, vec3<f32>(1.0), 0.18);
        var c: vec3<f32>;
        if (a > T) {
            c = sample_wallpaper(t_diffuse1, s_diffuse1, uv_old).rgb;
            let ahead = a - T;
            if (flick > 0.985 && ahead < 0.02) {
                c = mix(c, hot, (1.0 - ahead / 0.02) * 0.8 * step(0.0, T));
            }
        } else {
            let z = 1.0 + 0.025 * (1.0 - p);
            let z_uv = clamp(vec2<f32>(0.5, 0.5) + (uv_new - vec2<f32>(0.5, 0.5)) / z, vec2<f32>(0.0), vec2<f32>(1.0));
            c = sample_wallpaper(t_diffuse2, s_diffuse2, z_uv).rgb;
            let life_t = clamp((T - a) / life, 0.0, 1.0);
            let burn = (1.0 - life_t) * (1.0 - life_t) * 0.85;
            c = mix(c, hot, burn * (0.55 + 0.45 * flick) * 0.85);
        }

        let front_glow = ember * 0.22 * energy * exp(-abs(base_n - T) / 0.012);
        return vec4<f32>(clamp(c + front_glow, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
    }

    return sample_wallpaper(t_diffuse1, s_diffuse1, uv_old);
}
