#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_static_decode_rejects_invalid_dimensions_and_huge_images() {
        assert!(Renderer::validate_static_decode(0, 10, 10).is_err());
        assert!(Renderer::validate_static_decode(10, 0, 10).is_err());
        assert!(Renderer::validate_static_decode(10, 10, 1).is_ok());
        assert!(Renderer::validate_static_decode(10, 10, u64::MAX).is_err());
    }

    /// renders a real fade transition offscreen (no compositor needed) and
    /// checks the blended pixels. skips gracefully where no gpu exists.
    /// this exercises the full path the unit tests cannot: pipeline lookup,
    /// bind groups, uniform upload, and the WGSL blend for the renumbered
    /// effect arms.
    #[test]
    fn transition_renders_mid_fade_blend_offscreen() {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(_) => return,
        };
        let renderer = match runtime.block_on(Renderer::new(&GpuSelection::Auto)) {
            Ok(renderer) => renderer,
            Err(_) => {
                eprintln!("SKIP: no GPU adapter for offscreen transition test");
                return;
            }
        };
        const SIZE: u32 = 64;
        // solid red "old" and solid blue "new" wallpapers: any blend is easy
        // to reason about from the channel values alone.
        let red = [255u8, 0, 0, 255].repeat((SIZE * SIZE) as usize);
        let blue = [0u8, 0, 255, 255].repeat((SIZE * SIZE) as usize);
        let (tex_old, bind_old) = renderer.create_texture(SIZE, SIZE).expect("old texture");
        let (tex_new, bind_new) = renderer.create_texture(SIZE, SIZE).expect("new texture");
        renderer.update_texture(&tex_old, &red, SIZE, SIZE);
        renderer.update_texture(&tex_new, &blue, SIZE, SIZE);

        let per_output = renderer.create_per_output_uniforms();
        let render_at = |effect: &crate::animation::Effect,
                         progress: f32,
                         image_effects: &wallr_common::config::ImageEffectsConfig|
         -> Vec<u8> {
            let effect = crate::animation::compute_effect_uniforms(effect, progress);
            let mut uniforms = Uniforms::from_effect(&effect).with_image_effects(image_effects);
            uniforms.resolution = [SIZE as f32, SIZE as f32];
            uniforms.image_resolution = [SIZE as f32, SIZE as f32];
            uniforms.old_image_resolution = [SIZE as f32, SIZE as f32];
            uniforms.scaling_mode = 0;
            renderer.update_uniforms(&per_output.buffer, uniforms);

            let target = renderer.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("offscreen transition target"),
                size: wgpu::Extent3d {
                    width: SIZE,
                    height: SIZE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = target.create_view(&wgpu::TextureViewDescriptor::default());
            let pipeline = renderer.get_pipeline(wgpu::TextureFormat::Rgba8UnormSrgb);
            let mut encoder = renderer
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("offscreen transition"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    occlusion_query_set: None,
                    timestamp_writes: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &bind_old, &[]);
                pass.set_bind_group(1, &bind_new, &[]);
                pass.set_bind_group(2, &per_output.bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
            let readback = renderer.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("offscreen readback"),
                size: (SIZE * SIZE * 4) as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(SIZE * 4),
                        rows_per_image: Some(SIZE),
                    },
                },
                wgpu::Extent3d {
                    width: SIZE,
                    height: SIZE,
                    depth_or_array_layers: 1,
                },
            );
            renderer.queue.submit([encoder.finish()]);
            let slice = readback.slice(..);
            slice.map_async(wgpu::MapMode::Read, |_| {});
            renderer
                .device
                .poll(wgpu::PollType::wait_indefinitely())
                .ok();
            let pixels = {
                let mapped = slice.get_mapped_range().unwrap();
                mapped.to_vec()
            };
            readback.unmap();
            pixels
        };
        let pixel_at = |frame: &[u8], x: u32, y: u32| -> [u8; 4] {
            let i = ((y * SIZE + x) * 4) as usize;
            [frame[i], frame[i + 1], frame[i + 2], frame[i + 3]]
        };

        let fade = crate::animation::Effect::Fade(crate::animation::FadeParams::default());
        // fade endpoints are exact (no blending artifacts at start/end).
        let neutral = wallr_common::config::ImageEffectsConfig::default();
        let start = render_at(&fade, 0.0, &neutral);
        let start = pixel_at(&start, SIZE / 2, SIZE / 2);
        assert!(start[0] > 240 && start[2] < 15, "start pixel: {start:?}");
        let end = render_at(&fade, 1.0, &neutral);
        let end = pixel_at(&end, SIZE / 2, SIZE / 2);
        assert!(end[2] > 240 && end[0] < 15, "end pixel: {end:?}");
        // mid-fade blends in linear light (sRGB textures decode on sample
        // and re-encode on store). the default bezier easing runs ahead at
        // midpoint (awww's fast-start character), so blue leads red here
        // while their sum still matches a uniform mix.
        let mid = render_at(&fade, 0.5, &neutral);
        let mid = pixel_at(&mid, SIZE / 2, SIZE / 2);
        assert!(
            (160..=215).contains(&mid[0])
                && (160..=215).contains(&mid[2])
                && mid[2] > mid[0]
                && mid[1] < 20,
            "mid pixel: {mid:?}"
        );

        let grayscale = wallr_common::config::ImageEffectsConfig {
            grayscale: 1.0,
            ..neutral
        };
        let gray = render_at(&fade, 1.0, &grayscale);
        let gray = pixel_at(&gray, SIZE / 2, SIZE / 2);
        assert!(
            (i16::from(gray[0]) - i16::from(gray[1])).abs() <= 1
                && (i16::from(gray[1]) - i16::from(gray[2])).abs() <= 1,
            "grayscale effect should equalize channels: {gray:?}"
        );

        // a mid-wipe is sharp: well outside the feathered edge the pixels
        // are exactly old or new, with only a narrow blend band between.
        // (default wipe enters from the left, so the left edge is new/blue.)
        let wipe = crate::animation::Effect::Wipe(crate::animation::WipeParams::default());
        let frame = render_at(&wipe, 0.5, &neutral);
        let left = pixel_at(&frame, 4, SIZE / 2);
        assert!(
            left[2] > 240 && left[0] < 15,
            "wipe revealed pixel: {left:?}"
        );
        let right = pixel_at(&frame, SIZE - 5, SIZE / 2);
        assert!(
            right[0] > 240 && right[2] < 15,
            "wipe unrevealed pixel: {right:?}"
        );

        // every cardinal enters from its named edge and must be fully shown
        // at p=1.0 (regression: a reversed threshold left the image mostly
        // old, then snapped).
        let at = |direction: crate::animation::WipeDirection, progress, x, y| {
            let e = crate::animation::Effect::Wipe(crate::animation::WipeParams {
                direction,
                ..crate::animation::WipeParams::default()
            });
            let f = render_at(&e, progress, &neutral);
            pixel_at(&f, x, y)
        };
        let top = at(crate::animation::WipeDirection::Up, 1.0, SIZE / 2, 2);
        assert!(top[2] > 240 && top[0] < 15, "up wipe end pixel: {top:?}");
        let bottom = at(
            crate::animation::WipeDirection::Down,
            1.0,
            SIZE / 2,
            SIZE - 2,
        );
        assert!(
            bottom[2] > 240 && bottom[0] < 15,
            "down wipe end pixel: {bottom:?}"
        );
        let mid_top = at(
            crate::animation::WipeDirection::Down,
            0.5,
            SIZE / 2,
            SIZE - 2,
        );
        assert!(
            mid_top[2] > 240 && mid_top[0] < 15,
            "down wipe reveals bottom first: {mid_top:?}"
        );
        let far_top = at(crate::animation::WipeDirection::Down, 0.5, SIZE / 2, 2);
        assert!(
            far_top[0] > 240 && far_top[2] < 15,
            "down wipe keeps top old: {far_top:?}"
        );

        // sweep must be monotonic: a boundary column switches old->new once,
        // never back. this directly catches the old "new, old, new" symptom.
        // for a left-entering wipe, a column sweeps in left-to-right, so a
        // fixed middle column must be old early and new from halfway on.
        let mid_col = SIZE / 2;
        let sweep = [
            at(
                crate::animation::WipeDirection::Left,
                0.2,
                mid_col,
                SIZE / 2,
            ),
            at(
                crate::animation::WipeDirection::Left,
                0.4,
                mid_col,
                SIZE / 2,
            ),
            at(
                crate::animation::WipeDirection::Left,
                0.6,
                mid_col,
                SIZE / 2,
            ),
            at(
                crate::animation::WipeDirection::Left,
                0.8,
                mid_col,
                SIZE / 2,
            ),
        ];
        assert!(
            sweep[0][0] > 240 && sweep[0][2] < 15,
            "early old: {:?}",
            sweep[0]
        );
        assert!(
            sweep[1][0] > 240 && sweep[1][2] < 15,
            "early old: {:?}",
            sweep[1]
        );
        assert!(
            sweep[2][2] > 240 && sweep[2][0] < 15,
            "late new: {:?}",
            sweep[2]
        );
        assert!(
            sweep[3][2] > 240 && sweep[3][0] < 15,
            "late new: {:?}",
            sweep[3]
        );
        // entry edges for the remaining cardinals.
        let right_entry = at(
            crate::animation::WipeDirection::Right,
            0.5,
            SIZE - 2,
            SIZE / 2,
        );
        assert!(
            right_entry[2] > 240 && right_entry[0] < 15,
            "right wipe reveals right first: {right_entry:?}"
        );
        let up_entry = at(crate::animation::WipeDirection::Up, 0.5, SIZE / 2, 2);
        assert!(
            up_entry[2] > 240 && up_entry[0] < 15,
            "up wipe reveals top first: {up_entry:?}"
        );

        // a mid-grow is sharp too: the center is exactly new while the
        // far corner is still old.
        let grow = crate::animation::Effect::Grow(crate::animation::GrowParams::default());
        let frame = render_at(&grow, 0.5, &neutral);
        let center = pixel_at(&frame, SIZE / 2, SIZE / 2);
        assert!(
            center[2] > 240 && center[0] < 15,
            "grow revealed pixel: {center:?}"
        );
        let corner = pixel_at(&frame, 2, 2);
        assert!(
            corner[0] > 240 && corner[2] < 15,
            "grow unrevealed pixel: {corner:?}"
        );
    }

    #[test]
    fn selects_yuv_conversion_coefficients_and_range() {
        let limited_709 = YuvConversion::new(YuvColorInfo {
            matrix: YuvMatrix::Bt709,
            range: YuvRange::Limited,
        });
        assert_eq!(limited_709.red, [1.0, 0.0, 1.5748, 0.0]);
        assert_eq!(limited_709.green, [1.0, -0.187_324, -0.468_124, 0.0]);
        assert_eq!(limited_709.range[0], 16.0 / 255.0);
        assert_eq!(limited_709.range[1], 255.0 / 219.0);

        let full_2020 = YuvConversion::new(YuvColorInfo {
            matrix: YuvMatrix::Bt2020,
            range: YuvRange::Full,
        });
        assert_eq!(full_2020.red, [1.0, 0.0, 1.4746, 0.0]);
        assert_eq!(full_2020.blue, [1.0, 1.8814, 0.0, 0.0]);
        assert_eq!(full_2020.range, [0.0, 1.0, 128.0 / 255.0, 1.0]);
    }

    #[test]
    fn validates_texture_dimensions_before_wgpu() {
        assert!(validate_texture_dimensions(8192, 8192, 8192).is_ok());
        assert!(validate_texture_dimensions(0, 1080, 8192).is_err());
        assert!(validate_texture_dimensions(8193, 1080, 8192).is_err());
        assert!(validate_texture_dimensions(1920, 8193, 8192).is_err());
        assert!(validate_texture_memory(7_680, 4_320, 6).is_ok());
        assert!(validate_texture_memory(16_384, 16_384, 4).is_err());
        assert!(Renderer::validate_static_decode(11_322, 6_192, 210_304_512).is_ok());
        assert!(Renderer::validate_static_decode(32_768, 32_768, u64::MAX).is_err());
    }

    #[test]
    fn fill_reduces_large_images_to_cover_the_output() {
        // 16:9-ish source on a 16:9 output: width shrinks a little, height
        // exactly fits - cover ratio.
        assert_eq!(
            prepared_image_dimensions(11_322, 6_192, 3_840, 2_160, 0, 32_768),
            (3_950, 2_160)
        );
    }

    #[test]
    fn fit_preserves_aspect_ratio_without_upscaling() {
        // bigger than the output gets scaled down; smaller stays untouched.
        assert_eq!(
            prepared_image_dimensions(11_322, 6_192, 3_840, 2_160, 1, 32_768),
            (3_840, 2_100)
        );
        assert_eq!(
            prepared_image_dimensions(1_920, 1_080, 3_840, 2_160, 1, 32_768),
            (1_920, 1_080)
        );
    }

    #[test]
    fn pixel_sensitive_modes_preserve_native_dimensions() {
        assert_eq!(
            prepared_image_dimensions(11_322, 6_192, 3_840, 2_160, 3, 8_192),
            (11_322, 6_192)
        );
        assert_eq!(
            prepared_image_dimensions(3_840, 2_160, 2_560, 1_440, 4, 8_192),
            (3_840, 2_160)
        );
    }

    #[test]
    fn stretch_does_not_upscale_small_images() {
        // stretch may squash, but never blows a 1x1 up to the output size.
        assert_eq!(
            prepared_image_dimensions(1, 1, 3_840, 2_160, 2, 32_768),
            (1, 1)
        );
        assert_eq!(
            prepared_image_dimensions(5_000, 1_000, 3_840, 2_160, 2, 32_768),
            (3_840, 1_000)
        );
    }
    #[test]
    fn custom_effect_compile_and_failed_reload_preserves_pipeline() {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(_) => return,
        };
        let renderer = match runtime.block_on(Renderer::new(&GpuSelection::Auto)) {
            Ok(renderer) => renderer,
            Err(_) => {
                eprintln!("SKIP: no GPU adapter for custom effect test");
                return;
            }
        };
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        renderer.register_surface_format(format);
        let dir = tempfile::tempdir().expect("tempdir");
        let valid = include_str!("../../../../samples/effects/smooth-wipe.wgsl");
        std::fs::write(dir.path().join("smooth-wipe.wgsl"), valid).unwrap();
        let diagnostics = renderer.reload_custom_effects_from(dir.path()).unwrap();
        assert!(diagnostics.is_empty(), "diagnostics: {diagnostics:?}");
        let first = renderer.ensure_custom_effect("smooth-wipe", format).unwrap();
        assert!(first.pipeline(format).is_some());

        // a broken edit must not replace the working pipeline
        std::fs::write(dir.path().join("smooth-wipe.wgsl"), "this is not wgsl").unwrap();
        let diagnostics = renderer.reload_custom_effects_from(dir.path()).unwrap();
        assert!(!diagnostics.is_empty(), "broken reload must report diagnostics");
        let preserved = renderer.ensure_custom_effect("smooth-wipe", format).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &preserved));
        assert!(preserved.pipeline(format).is_some());
    }

}