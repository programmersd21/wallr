/// how big the uploaded texture should be: never larger than the source
/// (no upscaling) and never larger than the gpu can sample. `scaling_mode`
/// uses the same numbering as `FrameRequest`.
pub(super) const MAX_TEXTURE_BYTES: u64 = 256 * 1024 * 1024;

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

pub(super) fn validate_texture_dimensions(
    width: u32,
    height: u32,
    limit: u32,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        width > 0 && height > 0,
        "texture dimensions must be non-zero, got {width}x{height}"
    );
    anyhow::ensure!(
        width <= limit && height <= limit,
        "texture dimensions {width}x{height} exceed the GPU limit of {limit}"
    );
    Ok(())
}

pub(super) fn validate_texture_memory(
    width: u32,
    height: u32,
    bytes_per_pixel: u64,
) -> anyhow::Result<()> {
    validate_image_memory(
        width,
        height,
        bytes_per_pixel,
        MAX_TEXTURE_BYTES,
        "texture allocation",
    )
}

pub(super) fn validate_image_memory(
    width: u32,
    height: u32,
    bytes_per_pixel: u64,
    limit: u64,
    label: &str,
) -> anyhow::Result<()> {
    // checked math on purpose: width*height*bpp can overflow u64 for hostile
    // dimensions, and an overflowed value would pass the limit check.
    let bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(bytes_per_pixel))
        .ok_or_else(|| anyhow::anyhow!("{label} size overflow for {width}x{height}"))?;
    anyhow::ensure!(
        bytes <= limit,
        "{label} for {width}x{height} requires approximately {:.1} MiB, exceeding the {:.0} MiB safety limit",
        bytes as f64 / (1024.0 * 1024.0),
        limit as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}
