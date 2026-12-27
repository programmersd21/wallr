impl Renderer {
    pub fn update_uniforms(&self, buffer: &wgpu::Buffer, uniforms: Uniforms) {
        // small write per frame; no staging buffer needed at this size.
        self.queue
            .write_buffer(buffer, 0, bytemuck::cast_slice(&[uniforms]));
    }

    /// draws one transition frame: the old and new wallpaper blended by the
    /// effect (plus image effects) straight to the surface.
    pub fn render_frame(
        &self,
        request: FrameRequest,
        per_output: &PerOutputUniforms,
    ) -> anyhow::Result<FrameStatus> {
        let FrameRequest {
            surface,
            format,
            bg_bind,
            new_bind,
            effect,
            custom_effect,
            width,
            height,
            img_width,
            img_height,
            old_img_width,
            old_img_height,
            scaling_mode,
            image_effects,
        } = request;
        let (pipeline, uniform_bind_group) = if let Some(custom) = custom_effect {
            let pipeline = custom.pipeline(format).ok_or_else(|| {
                anyhow::anyhow!(
                    "custom effect '{}' has no pipeline for surface format {format:?}",
                    custom.name()
                )
            })?;
            let uniforms = CustomUniforms {
                progress: effect.progress,
                padding: 0.0,
                resolution: [width as f32, height as f32],
                image_resolution: [img_width as f32, img_height as f32],
                old_image_resolution: [old_img_width as f32, old_img_height as f32],
            };
            self.queue.write_buffer(
                &per_output.custom_buffer,
                0,
                bytemuck::bytes_of(&uniforms),
            );
            (pipeline, &per_output.custom_bind_group)
        } else {
            let mut uniforms = Uniforms::from_effect(effect).with_image_effects(image_effects);
            uniforms.resolution = [width as f32, height as f32];
            uniforms.image_resolution = [img_width as f32, img_height as f32];
            uniforms.old_image_resolution = [old_img_width as f32, old_img_height as f32];
            uniforms.scaling_mode = scaling_mode;
            self.update_uniforms(&per_output.buffer, uniforms);
            (self.get_pipeline(format), &per_output.bind_group)
        };
        // `get_current_texture` blocks until the compositor presents (Fifo),
        // which paces rendering to the refresh rate. a stalled compositor
        // parks this call, which is safe because transition loops always run
        // on detached tasks that never block the daemon's ipc loop.
        let output = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => texture,
            // suboptimal just means e.g. a resized surface; it still draws.
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            wgpu::CurrentSurfaceTexture::Timeout => return Ok(FrameStatus::TimedOut),
            wgpu::CurrentSurfaceTexture::Outdated => return Ok(FrameStatus::Outdated),
            wgpu::CurrentSurfaceTexture::Lost => return Ok(FrameStatus::Lost),
            // occluded: nothing to draw into. report a timeout so the caller
            // retries later instead of treating it as an error.
            wgpu::CurrentSurfaceTexture::Occluded => return Ok(FrameStatus::TimedOut),
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(anyhow::anyhow!(
                    "failed to acquire swapchain texture: validation error"
                ));
            }
        };
        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Render Encoder"),
            });

        {
            let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Wallpaper Render Pass"),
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

            render_pass.set_pipeline(&pipeline);
            render_pass.set_bind_group(0, bg_bind, &[]);
            render_pass.set_bind_group(1, new_bind, &[]);
            render_pass.set_bind_group(2, uniform_bind_group, &[]);
            // the vertex shader generates a fullscreen triangle from vertex_index 0..3
            render_pass.draw(0..3, 0..1);
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.present(output);

        Ok(FrameStatus::Presented)
    }
}


/// whether a frame was presented or the surface needs recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameStatus {
    Presented,
    TimedOut,
    Outdated,
    Lost,
}

/// Everything needed to present one transition frame to a surface.
pub struct FrameRequest<'a> {
    pub surface: &'a wgpu::Surface<'a>,
    pub format: wgpu::TextureFormat,
    /// Outgoing wallpaper frame, normally the daemon's previous wallpaper.
    pub bg_bind: &'a wgpu::BindGroup,
    /// New wallpaper.
    pub new_bind: &'a wgpu::BindGroup,
    /// Effect uniforms for this frame (progress, params, origin, easing...).
    pub effect: &'a crate::animation::EffectUniforms,
    /// Compiled custom pipeline pinned for the lifetime of this transition.
    pub custom_effect: Option<&'a CustomEffect>,
    pub width: u32,
    pub height: u32,
    pub img_width: u32,
    pub img_height: u32,
    pub old_img_width: u32,
    pub old_img_height: u32,
    /// scaling mode: 0=Fill, 1=Fit, 2=Stretch, 3=Center, 4=Tile.
    pub scaling_mode: u32,
    /// already-validated image effects, applied in the same fragment pass.
    pub image_effects: &'a wallr_common::config::ImageEffectsConfig,
}

