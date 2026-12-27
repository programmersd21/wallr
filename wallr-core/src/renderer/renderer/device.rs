/// owns the wgpu device and every long-lived gpu resource. one renderer is
/// shared by all outputs; per-output state lives in `PerOutputUniforms`.
pub struct Renderer {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub bind_group_layout_tex: wgpu::BindGroupLayout,
    pub bind_group_layout_uni: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    /// lazily created pipelines keyed by surface format. key space is the
    /// finite `wgpu::TextureFormat` enum; in practice 1-2 entries (one per
    /// distinct surface format across outputs). never created in the frame
    /// hot path more than once per format.
    pipeline:
        std::sync::Mutex<std::collections::HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>>,
    custom_effects: std::sync::RwLock<
        std::collections::HashMap<String, std::sync::Arc<CustomEffect>>,
    >,
    surface_formats: std::sync::Mutex<std::collections::HashSet<wgpu::TextureFormat>>,
    nv12_bind_group_layout: wgpu::BindGroupLayout,
    nv12_pipeline: wgpu::RenderPipeline,
    /// shared samplers. previously a new sampler was created per texture
    /// upload; samplers are immutable and cheap to share, so one per use
    /// lives as long as the renderer.
    static_sampler: wgpu::Sampler,
    video_plane_sampler: wgpu::Sampler,
    video_output_sampler: wgpu::Sampler,
}

/// A validated custom transition and its format-specific pipelines.
pub struct CustomEffect {
    name: String,
    source: String,
    pipelines: std::sync::Mutex<
        std::collections::HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    >,
}

impl CustomEffect {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn pipeline(&self, format: wgpu::TextureFormat) -> Option<wgpu::RenderPipeline> {
        self.pipelines.lock().ok()?.get(&format).cloned()
    }
}

/// gpu-side resources for one playing video: the NV12 planes, the RGB output
/// the effects shader samples, and the bind groups to go with them.
pub struct VideoTexture {
    output: wgpu::Texture,
    output_view: wgpu::TextureView,
    effects_bind_group: wgpu::BindGroup,
    luma: wgpu::Texture,
    chroma: wgpu::Texture,
    conversion_buffer: wgpu::Buffer,
    conversion_bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
}

impl VideoTexture {
    pub fn texture(&self) -> &wgpu::Texture {
        &self.output
    }

    pub fn bind_group(&self) -> &wgpu::BindGroup {
        &self.effects_bind_group
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// true when an incoming frame can reuse the allocated Y/UV/output
    /// textures, bind groups, and conversion buffer instead of recreating
    /// gpu resources. only a real resolution change requires recreation.
    pub fn matches_dimensions(&self, width: u32, height: u32) -> bool {
        self.width == width && self.height == height
    }
}

/// uniform for `nv12_to_rgb.wgsl`: range correction plus the matrix rows.
/// `range` is [luma offset, luma scale, chroma offset, chroma scale]; the
/// rgb rows are the standard BT.601/709/2020 coefficients, red from cr,
/// green from both, blue from cb.
#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct YuvConversion {
    range: [f32; 4],
    red: [f32; 4],
    green: [f32; 4],
    blue: [f32; 4],
}

impl YuvConversion {
    fn new(color: YuvColorInfo) -> Self {
        // limited range squeezes luma into 16..235 and chroma into 16..240,
        // so the shader first rescales to 0..1. full range is a no-op.
        let range = match color.range {
            YuvRange::Limited => [16.0 / 255.0, 255.0 / 219.0, 128.0 / 255.0, 255.0 / 224.0],
            YuvRange::Full => [0.0, 1.0, 128.0 / 255.0, 1.0],
        };
        let (red_cr, green_cb, green_cr, blue_cb) = match color.matrix {
            YuvMatrix::Bt601 => (1.402, -0.344_136, -0.714_136, 1.772),
            YuvMatrix::Bt709 => (1.5748, -0.187_324, -0.468_124, 1.8556),
            YuvMatrix::Bt2020 => (1.4746, -0.164_553, -0.571_353, 1.8814),
        };
        Self {
            range,
            red: [1.0, 0.0, red_cr, 0.0],
            green: [1.0, green_cb, green_cr, 0.0],
            blue: [1.0, blue_cb, 0.0, 0.0],
        }
    }
}

/// per-output uniform buffer and bind group. each output gets its own so
/// concurrent renders never race on shared gpu state.
pub struct PerOutputUniforms {
    pub buffer: wgpu::Buffer,
    pub bind_group: wgpu::BindGroup,
    custom_buffer: wgpu::Buffer,
    custom_bind_group: wgpu::BindGroup,
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct CustomUniforms {
    progress: f32,
    padding: f32,
    resolution: [f32; 2],
    image_resolution: [f32; 2],
    old_image_resolution: [f32; 2],
}

/// the full uniform block `effects.wgsl` sees. `#[repr(C)]` + Pod means field
/// order and padding are the shader's memory layout - don't rearrange fields
/// without updating the shader struct too.
#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Uniforms {
    pub time: f32,
    pub progress: f32,
    pub effect_type: u32,
    // explicit padding: keeps the following vec2 fields 8-byte aligned the
    // way wgsl expects.
    pub padding: u32,
    pub resolution: [f32; 2],
    pub image_resolution: [f32; 2],
    pub old_image_resolution: [f32; 2],
    pub param_a: f32,
    pub param_b: f32,
    pub param_c: f32,
    pub param_d: f32,
    pub origin: [f32; 2],
    pub direction: [f32; 2],
    pub easing: u32,
    pub scaling_mode: u32,
    pub fx_brightness: f32,
    pub fx_contrast: f32,
    pub fx_saturation: f32,
    pub fx_gamma: f32,
    pub fx_blur: f32,
    pub fx_grayscale: f32,
    pub fx_sepia: f32,
    pub fx_vignette: f32,
}

impl Uniforms {
    /// base uniform for an effect; the daemon patches in resolution, scaling
    /// mode and image effects afterwards.
    pub fn from_effect(effect: &crate::animation::EffectUniforms) -> Self {
        Self {
            time: effect.progress,
            progress: effect.progress,
            effect_type: effect.effect_type,
            padding: 0,
            resolution: [1920.0, 1080.0],
            image_resolution: [1920.0, 1080.0],
            old_image_resolution: [1920.0, 1080.0],
            param_a: effect.param_a,
            param_b: effect.param_b,
            param_c: effect.param_c,
            param_d: effect.param_d,
            origin: effect.origin,
            direction: effect.direction,
            easing: effect.easing,
            scaling_mode: 0,
            fx_brightness: 0.0,
            fx_contrast: 1.0,
            fx_saturation: 1.0,
            fx_gamma: 1.0,
            fx_blur: 0.0,
            fx_grayscale: 0.0,
            fx_sepia: 0.0,
            fx_vignette: 0.0,
        }
    }

    /// clamps first: the shader assumes in-range values and NaN would just
    /// render black.
    pub fn with_image_effects(mut self, fx: &wallr_common::config::ImageEffectsConfig) -> Self {
        let fx = fx.clamped();
        self.fx_brightness = fx.brightness;
        self.fx_contrast = fx.contrast;
        self.fx_saturation = fx.saturation;
        self.fx_gamma = fx.gamma;
        self.fx_blur = fx.blur;
        self.fx_grayscale = fx.grayscale;
        self.fx_sepia = fx.sepia;
        self.fx_vignette = fx.vignette;
        self
    }
}

impl Default for Uniforms {
    fn default() -> Self {
        Self {
            time: 0.0,
            progress: 0.0,
            effect_type: 0,
            padding: 0,
            // placeholders - a real frame overwrites all three resolutions.
            resolution: [1920.0, 1080.0],
            image_resolution: [1920.0, 1080.0],
            old_image_resolution: [1920.0, 1080.0],
            param_a: 0.0,
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            // 3 = ease-in-out, the shader's default index.
            easing: 3,
            scaling_mode: 0,
            fx_brightness: 0.0,
            fx_contrast: 1.0,
            fx_saturation: 1.0,
            fx_gamma: 1.0,
            fx_blur: 0.0,
            fx_grayscale: 0.0,
            fx_sepia: 0.0,
            fx_vignette: 0.0,
        }
    }
}

impl Renderer {
    pub async fn new(preference: &GpuSelection) -> anyhow::Result<Self> {
        // a wayland wallpaper daemon on linux only needs the native linux gpu
        // backends. `Backends::all()` also probes browser/mobile/apple
        // backends that cannot produce a wayland surface here, increasing
        // startup work and sometimes loading unnecessary driver state.
        let (instance, adapter) = 'select: {
            // try vulkan first without initializing the GL backend: probing
            // GL loads its whole driver stack (~15 ms measured) for a
            // fallback most systems never need.
            #[cfg(target_os = "linux")]
            {
                let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                    backends: wgpu::Backends::VULKAN,
                    ..wgpu::InstanceDescriptor::new_without_display_handle()
                });
                if let Ok(adapter) = crate::video::select_adapter(&instance, preference).await {
                    break 'select (instance, adapter);
                }
                tracing::info!("No Vulkan adapter found, falling back to GL");
            }
            // keep vulkan as the primary path and opengl as a compatibility
            // fallback (plus everything elsewhere).
            #[cfg(target_os = "linux")]
            let backends = wgpu::Backends::VULKAN | wgpu::Backends::GL;
            #[cfg(not(target_os = "linux"))]
            let backends = wgpu::Backends::all();
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends,
                ..wgpu::InstanceDescriptor::new_without_display_handle()
            });
            let adapter = crate::video::select_adapter(&instance, preference)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            (instance, adapter)
        };

        let adapter_limits = adapter.limits();
        // raise just the texture size limit to what the adapter can do, so a
        // big wallpaper isn't rejected by wgpu's conservative defaults. every
        // other limit stays at the default.
        let required_limits = wgpu::Limits {
            max_texture_dimension_2d: adapter_limits.max_texture_dimension_2d,
            ..wgpu::Limits::default()
        };

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: None,
                required_features: wgpu::Features::empty(),
                required_limits,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                default_queue: wgpu::QueueDescriptor::default(),
                // wallr is a persistent background process, not a game:
                // prefer smaller allocations and lower residency over
                // speculative throughput. Frame pacing remains governed
                // by FIFO presentation and the compositor.
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                trace: wgpu::Trace::default(),
            })
            .await?;

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Effects Shader"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(
                crate::shader::EFFECTS_SHADER,
            )),
        });

        let bind_group_layout_tex =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                // binding 0 = texture, 1 = sampler. the same layout is reused
                // for both the old and the new wallpaper texture.
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            multisampled: false,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
                label: Some("texture_bind_group_layout"),
            });

        let bind_group_layout_uni =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                // one uniform buffer (the per-output state) at binding 0.
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
                label: Some("uniform_bind_group_layout"),
            });

        let nv12_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("NV12 Conversion Bind Group Layout"),
                // luma, chroma, plane sampler, conversion uniform - matches
                // the bindings in nv12_to_rgb.wgsl.
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            multisampled: false,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            multisampled: false,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Render Pipeline Layout"),
            // groups: 0 = old wallpaper, 1 = new wallpaper, 2 = uniforms.
            // the numbers must match the @group annotations in effects.wgsl.
            bind_group_layouts: &[
                Some(&bind_group_layout_tex),
                Some(&bind_group_layout_tex),
                Some(&bind_group_layout_uni),
            ],
            immediate_size: 0,
        });

        let nv12_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("NV12 to RGB Shader"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(
                crate::shader::NV12_TO_RGB_SHADER,
            )),
        });
        let nv12_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("NV12 Conversion Pipeline Layout"),
            bind_group_layouts: &[Some(&nv12_bind_group_layout)],
            immediate_size: 0,
        });
        let nv12_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("NV12 Conversion Pipeline"),
            layout: Some(&nv12_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &nv12_shader,
                entry_point: Some("vs_main"),
                // fullscreen triangle from vertex_index - no vertex buffer.
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &nv12_shader,
                entry_point: Some("fs_main"),
                // the output texture is created as Rgba8UnormSrgb, so the
                // conversion writes straight into what the effects pass
                // samples.
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8UnormSrgb,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let static_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            // linear everywhere: wallpaper scaling wants smooth filtering.
            label: Some("wallr static sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let video_plane_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Video Plane Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let video_output_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Video Output Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            pipeline_layout,
            shader,
            bind_group_layout_tex,
            bind_group_layout_uni,
            pipeline: std::sync::Mutex::new(std::collections::HashMap::new()),
            custom_effects: std::sync::RwLock::new(std::collections::HashMap::new()),
            surface_formats: std::sync::Mutex::new(std::collections::HashSet::new()),
            nv12_bind_group_layout,
            nv12_pipeline,
            static_sampler,
            video_plane_sampler,
            video_output_sampler,
        })
    }

    /// bounds a decoded image before it ever becomes a texture: non-zero
    /// size, and small enough to not be a decompression bomb.
    pub fn validate_static_decode(
        width: u32,
        height: u32,
        decoded_bytes: u64,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            width > 0 && height > 0,
            "decoded image dimensions must be non-zero, got {width}x{height}"
        );
        anyhow::ensure!(
            decoded_bytes <= MAX_STATIC_DECODE_BYTES,
            "decoded image for {width}x{height} requires approximately {:.1} MiB, exceeding the {:.0} MiB safety limit",
            decoded_bytes as f64 / (1024.0 * 1024.0),
            MAX_STATIC_DECODE_BYTES as f64 / (1024.0 * 1024.0)
        );
        Ok(())
    }

    /// create a per-output uniform buffer and bind group so each output
    /// renders with its own gpu state, eliminating cross-output races.
    pub fn create_per_output_uniforms(&self) -> PerOutputUniforms {
        let uniforms = Uniforms::default();
        let buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Per-Output Uniform Buffer"),
                contents: bytemuck::cast_slice(&[uniforms]),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            layout: &self.bind_group_layout_uni,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            }],
            label: Some("per_output_uniform_bind_group"),
        });
        let custom_uniforms = CustomUniforms {
            progress: 0.0,
            padding: 0.0,
            resolution: [1.0, 1.0],
            image_resolution: [1.0, 1.0],
            old_image_resolution: [1.0, 1.0],
        };
        let custom_buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Per-Output Custom Effect Uniform Buffer"),
                contents: bytemuck::bytes_of(&custom_uniforms),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
        let custom_bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            layout: &self.bind_group_layout_uni,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: custom_buffer.as_entire_binding(),
            }],
            label: Some("per_output_custom_effect_bind_group"),
        });
        PerOutputUniforms {
            buffer,
            bind_group,
            custom_buffer,
            custom_bind_group,
        }
    }

    fn get_pipeline(&self, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
        // fast path: reuse an already-created pipeline for this format.
        // only the first frame per format pays for pipeline creation, and
        // creation never happens more than once per distinct format.
        if let Ok(cache) = self.pipeline.lock().as_deref()
            && let Some(pipeline) = cache.get(&format)
        {
            return pipeline.clone();
        }

        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Render Pipeline"),
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::REPLACE),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    strip_index_format: None,
                    front_face: wgpu::FrontFace::Ccw,
                    cull_mode: None, // Don't cull - fullscreen quad
                    polygon_mode: wgpu::PolygonMode::Fill,
                    unclipped_depth: false,
                    conservative: false,
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState {
                    count: 1,
                    mask: !0,
                    alpha_to_coverage_enabled: false,
                },
                multiview_mask: None,
                cache: None,
            });

        // insert under lock; a concurrent first-frame for the same format
        // may have inserted first, in which case keep the existing entry.
        if let Ok(mut cache) = self.pipeline.lock() {
            cache.entry(format).or_insert_with(|| pipeline.clone());
            if let Some(existing) = cache.get(&format) {
                return existing.clone();
            }
        }
        pipeline
    }

    pub fn register_surface_format(&self, format: wgpu::TextureFormat) {
        if let Ok(mut formats) = self.surface_formats.lock() {
            formats.insert(format);
        }
    }

    pub fn ensure_custom_effect(
        &self,
        name: &str,
        format: wgpu::TextureFormat,
    ) -> anyhow::Result<std::sync::Arc<CustomEffect>> {
        anyhow::ensure!(
            wallr_common::effect::is_custom_effect_name(name),
            "invalid custom effect name '{name}'"
        );
        if let Some(effect) = self
            .custom_effects
            .read()
            .map_err(|_| anyhow::anyhow!("custom effect registry lock poisoned"))?
            .get(name)
            .filter(|effect| effect.pipeline(format).is_some())
            .cloned()
        {
            return Ok(effect);
        }

        let path = crate::effects::effects_dir()?.join(format!("{name}.wgsl"));
        let source = crate::effects::read_source(&path)?;
        crate::effects::validate_source(&source)
            .map_err(|error| anyhow::anyhow!("custom effect '{name}': {error}"))?;
        let pipeline = self.compile_custom_pipeline(name, &source, format)?;

        let existing = self
            .custom_effects
            .read()
            .map_err(|_| anyhow::anyhow!("custom effect registry lock poisoned"))?
            .get(name)
            .filter(|effect| effect.source == source)
            .cloned();
        if let Some(effect) = existing {
            effect
                .pipelines
                .lock()
                .map_err(|_| anyhow::anyhow!("custom effect pipeline lock poisoned"))?
                .insert(format, pipeline);
            return Ok(effect);
        }

        let mut pipelines = std::collections::HashMap::new();
        pipelines.insert(format, pipeline);
        let effect = std::sync::Arc::new(CustomEffect {
            name: name.to_string(),
            source,
            pipelines: std::sync::Mutex::new(pipelines),
        });
        self.custom_effects
            .write()
            .map_err(|_| anyhow::anyhow!("custom effect registry lock poisoned"))?
            .insert(name.to_string(), effect.clone());
        Ok(effect)
    }

    pub fn reload_custom_effects(&self) -> anyhow::Result<Vec<String>> {
        let directory = crate::effects::effects_dir()?;
        self.reload_custom_effects_from(&directory)
    }

    pub fn reload_custom_effects_from(
        &self,
        directory: &std::path::Path,
    ) -> anyhow::Result<Vec<String>> {
        let discovery = crate::effects::discover(directory)?;
        let formats = self
            .surface_formats
            .lock()
            .map_err(|_| anyhow::anyhow!("surface format lock poisoned"))?
            .iter()
            .copied()
            .collect::<Vec<_>>();
        let mut diagnostics = discovery.diagnostics;
        let mut present = std::collections::HashSet::new();

        for file in discovery.files {
            present.insert(file.name.clone());
            let source = match crate::effects::read_source(&file.path) {
                Ok(source) => source,
                Err(error) => {
                    diagnostics.push(format!("{}: {error}", file.path.display()));
                    continue;
                }
            };
            if let Err(error) = crate::effects::validate_source(&source) {
                diagnostics.push(format!("{}: {error}", file.path.display()));
                continue;
            }

            let mut pipelines = std::collections::HashMap::new();
            let mut failure = None;
            for format in &formats {
                match self.compile_custom_pipeline(&file.name, &source, *format) {
                    Ok(pipeline) => {
                        pipelines.insert(*format, pipeline);
                    }
                    Err(error) => {
                        failure = Some(error.to_string());
                        break;
                    }
                }
            }
            if let Some(error) = failure {
                diagnostics.push(format!("{}: {error}", file.path.display()));
                continue;
            }

            let effect = std::sync::Arc::new(CustomEffect {
                name: file.name.clone(),
                source,
                pipelines: std::sync::Mutex::new(pipelines),
            });
            self.custom_effects
                .write()
                .map_err(|_| anyhow::anyhow!("custom effect registry lock poisoned"))?
                .insert(file.name, effect);
        }

        self.custom_effects
            .write()
            .map_err(|_| anyhow::anyhow!("custom effect registry lock poisoned"))?
            .retain(|name, _| present.contains(name));
        Ok(diagnostics)
    }

    fn compile_custom_pipeline(
        &self,
        name: &str,
        source: &str,
        format: wgpu::TextureFormat,
    ) -> anyhow::Result<wgpu::RenderPipeline> {
        crate::effects::validate_source(source)?;
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(name),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(source)),
        });
        let pipeline = self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(name),
            layout: Some(&self.pipeline_layout),
            vertex: wgpu::VertexState {
                module: &self.shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        // synchronous drain of the validation scope: naga already validated
        // the source, this catches layout/binding mismatches. polling the
        // queue is the documented way to surface them without needing a
        // runtime (reload runs on a blocking thread, selection may run on an
        // async worker - neither can block_on).
        let mut future = std::pin::pin!(scope.pop());
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        let error = loop {
            match std::future::Future::poll(future.as_mut(), &mut cx) {
                std::task::Poll::Ready(error) => break error,
                std::task::Poll::Pending => {
                    let _ = self.device.poll(wgpu::PollType::Poll);
                }
            }
        };
        if let Some(error) = error {
            anyhow::bail!("pipeline validation failed for '{name}': {error}");
        }
        Ok(pipeline)
    }

    /// an RGBA sRGB texture plus its bind group (with the linear sampler
    /// attached), checked against the device limits before allocating.
    pub fn create_texture(
        &self,
        width: u32,
        height: u32,
    ) -> anyhow::Result<(wgpu::Texture, wgpu::BindGroup)> {
        validate_texture_dimensions(width, height, self.device.limits().max_texture_dimension_2d)?;
        validate_texture_memory(width, height, 4)?;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };

        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            layout: &self.bind_group_layout_tex,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.static_sampler),
                },
            ],
            label: None,
        });

        Ok((texture, bind_group))
    }

    pub fn update_texture(&self, texture: &wgpu::Texture, rgba: &[u8], width: u32, height: u32) {
        // rows are tightly packed (4 bytes per pixel, no padding) - callers
        // must hand us exactly width*height*4 bytes.
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * width),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
    }

    /// allocates the NV12 planes and RGB output for a video at this size.
    /// reuse a `VideoTexture` via `matches_dimensions` rather than calling
    /// this per frame.
    pub fn create_video_texture(&self, width: u32, height: u32) -> anyhow::Result<VideoTexture> {
        self.validate_video_texture(width, height)?;
        let plane_texture = |label, size, format| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let luma = plane_texture(
            "Video NV12 Luma",
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            wgpu::TextureFormat::R8Unorm,
        );
        let chroma = plane_texture(
            "Video NV12 Chroma",
            wgpu::Extent3d {
                width: width.div_ceil(2),
                height: height.div_ceil(2),
                depth_or_array_layers: 1,
            },
            wgpu::TextureFormat::Rg8Unorm,
        );
        let output = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Video RGB Output"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let conversion = YuvConversion::new(YuvColorInfo {
            matrix: YuvMatrix::Bt709,
            range: YuvRange::Limited,
        });
        // placeholder values - every real frame overwrites this buffer in
        // update_video_texture.
        let conversion_buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Video YUV Conversion Uniform"),
                contents: bytemuck::bytes_of(&conversion),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
        let luma_view = luma.create_view(&wgpu::TextureViewDescriptor::default());
        let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor::default());
        let output_view = output.create_view(&wgpu::TextureViewDescriptor::default());
        let conversion_bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Video NV12 Conversion Bind Group"),
            layout: &self.nv12_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&luma_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&chroma_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.video_plane_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: conversion_buffer.as_entire_binding(),
                },
            ],
        });
        let effects_bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Video Effects Bind Group"),
            layout: &self.bind_group_layout_tex,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&output_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.video_output_sampler),
                },
            ],
        });

        Ok(VideoTexture {
            output,
            output_view,
            effects_bind_group,
            luma,
            chroma,
            conversion_buffer,
            conversion_bind_group,
            width,
            height,
        })
    }

    pub fn validate_video_texture(&self, width: u32, height: u32) -> anyhow::Result<()> {
        validate_texture_dimensions(width, height, self.device.limits().max_texture_dimension_2d)?;
        // RGBA output plus NV12 luma/chroma planes use about 5.5 bytes per
        // pixel. round up so all allocations stay within a conservative cap.
        validate_texture_memory(width, height, 6)
    }

    pub fn update_video_texture(
        &self,
        texture: &VideoTexture,
        frame: &VideoFrameData,
    ) -> anyhow::Result<()> {
        match frame {
            VideoFrameData::Rgba(rgba) => {
                // already-converted frames (mostly tests) just overwrite the output.
                anyhow::ensure!(
                    rgba.len() == texture.width as usize * texture.height as usize * 4,
                    "invalid RGBA video frame size"
                );
                self.update_texture(&texture.output, rgba, texture.width, texture.height);
            }
            VideoFrameData::Nv12 {
                y_plane,
                uv_plane,
                color,
            } => {
                // the real path: upload the two planes, run the conversion
                // shader, and let the effects pass sample the RGB output.
                let chroma_width = texture.width.div_ceil(2);
                let chroma_height = texture.height.div_ceil(2);
                anyhow::ensure!(
                    y_plane.len() == texture.width as usize * texture.height as usize,
                    "invalid NV12 luma plane size"
                );
                anyhow::ensure!(
                    uv_plane.len() == (chroma_width * chroma_height * 2) as usize,
                    "invalid NV12 chroma plane size"
                );
                self.queue.write_texture(
                    texture.luma.as_image_copy(),
                    y_plane,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(texture.width),
                        rows_per_image: Some(texture.height),
                    },
                    wgpu::Extent3d {
                        width: texture.width,
                        height: texture.height,
                        depth_or_array_layers: 1,
                    },
                );
                self.queue.write_texture(
                    texture.chroma.as_image_copy(),
                    uv_plane,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(chroma_width * 2),
                        rows_per_image: Some(chroma_height),
                    },
                    wgpu::Extent3d {
                        width: chroma_width,
                        height: chroma_height,
                        depth_or_array_layers: 1,
                    },
                );
                self.queue.write_buffer(
                    &texture.conversion_buffer,
                    0,
                    bytemuck::bytes_of(&YuvConversion::new(*color)),
                );

                let mut encoder =
                    self.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("NV12 Conversion Encoder"),
                        });
                {
                    // a single fullscreen-triangle draw converts the planes
                    // into `output`.
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("NV12 Conversion Pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &texture.output_view,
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
                    pass.set_pipeline(&self.nv12_pipeline);
                    pass.set_bind_group(0, &texture.conversion_bind_group, &[]);
                    pass.draw(0..3, 0..1);
                }
                self.queue.submit([encoder.finish()]);
            }
        }
        Ok(())
    }

    pub fn load_texture(
        &self,
        image: &DynamicImage,
        output_width: u32,
        output_height: u32,
        scaling_mode: u32,
    ) -> anyhow::Result<(wgpu::Texture, wgpu::BindGroup, u32, u32)> {
        // share the output-aware sizing policy and the SIMD resize path with
        // the wl_shm fast path so large static uploads pay one efficient
        // downscale instead of uploading a huge texture for the gpu to scale.
        let (rgba, width, height) =
            self.prepare_image_rgba(image, output_width, output_height, scaling_mode)?;
        let (texture, bind_group) = self.create_texture(width, height)?;
        self.update_texture(&texture, &rgba, width, height);
        Ok((texture, bind_group, width, height))
    }

    /// prepare pixels for a compositor-owned shared-memory buffer. this is
    /// the static-image counterpart to `load_texture`: it applies the same
    /// output-aware sizing policy without allocating a gpu texture.
    pub fn prepare_image_rgba(
        &self,
        image: &DynamicImage,
        output_width: u32,
        output_height: u32,
        scaling_mode: u32,
    ) -> anyhow::Result<(RgbaImage, u32, u32)> {
        prepare_image_rgba(
            image,
            output_width,
            output_height,
            scaling_mode,
            self.device.limits().max_texture_dimension_2d,
        )
    }
}

