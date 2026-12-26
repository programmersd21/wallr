/// how big the uploaded texture should be: never larger than the source
/// (no upscaling) and never larger than the gpu can sample. `scaling_mode`
/// uses the same numbering as `FrameRequest`.
pub(super) fn prepared_image_dimensions(
    image_width: u32,
    image_height: u32,
    output_width: u32,
    output_height: u32,
    scaling_mode: u32,
    texture_limit: u32,
) -> (u32, u32) {
    // degenerate image: nothing to reason about, let the caller fail on it.
    if image_width == 0 || image_height == 0 {
        return (image_width, image_height);
    }

    let limit_scale = (texture_limit as f64 / image_width as f64)
        .min(texture_limit as f64 / image_height as f64)
        .min(1.0);
    let output_scale = match scaling_mode {
        // fill retains enough pixels to cover the output; fit retains enough
        // to fit inside it. the shader still owns the final crop/letterbox.
        0 if output_width > 0 && output_height > 0 => (output_width as f64 / image_width as f64)
            .max(output_height as f64 / image_height as f64)
            .min(1.0),
        1 if output_width > 0 && output_height > 0 => (output_width as f64 / image_width as f64)
            .min(output_height as f64 / image_height as f64)
            .min(1.0),
        // stretch only needs to be as big as the output (it's scaled to it anyway).
        2 if output_width > 0 && output_height > 0 => {
            return (
                image_width.min(output_width).min(texture_limit).max(1),
                image_height.min(output_height).min(texture_limit).max(1),
            );
        }
        // center and tile have pixel-sensitive semantics. reject an impossible
        // native texture later rather than silently changing its apparent size.
        _ => return (image_width, image_height),
    };
    let scale = limit_scale.min(output_scale);

    (
        ((image_width as f64 * scale).round() as u32).max(1),
        ((image_height as f64 * scale).round() as u32).max(1),
    )
}
