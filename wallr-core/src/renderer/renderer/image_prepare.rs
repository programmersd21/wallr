/// prepare compositor-owned static pixels without requiring a live gpu
/// renderer. keeping this operation independent is the first boundary for
/// lazy gpu initialization: `wl_shm` outputs can decode and size static
/// wallpapers before any wgpu device is created.
pub fn prepare_image_rgba(
    image: &DynamicImage,
    output_width: u32,
    output_height: u32,
    scaling_mode: u32,
    max_texture_dimension: u32,
) -> anyhow::Result<(RgbaImage, u32, u32)> {
    let (width, height) = prepared_image_dimensions(
        image.width(),
        image.height(),
        output_width,
        output_height,
        scaling_mode,
        max_texture_dimension,
    );
    let rgba = if (width, height) == image.dimensions() {
        image.to_rgba8()
    } else {
        // use the SIMD-capable resizer for the expensive downscale path. it
        // preserves the existing Lanczos3 quality while avoiding the slower
        // scalar imageops implementation for 4k-to-output conversions.
        let source = image.to_rgba8();
        let source_view = fast_image_resize::images::ImageRef::new(
            source.width(),
            source.height(),
            source.as_raw(),
            fast_image_resize::PixelType::U8x4,
        )?;
        let mut destination = fast_image_resize::images::Image::new(
            width,
            height,
            fast_image_resize::PixelType::U8x4,
        );
        let mut resizer = fast_image_resize::Resizer::new();
        resizer.resize(&source_view, &mut destination, None)?;
        RgbaImage::from_raw(width, height, destination.into_vec())
            .ok_or_else(|| anyhow::anyhow!("resizer returned an invalid RGBA buffer"))?
    };
    Ok((rgba, width, height))
}

