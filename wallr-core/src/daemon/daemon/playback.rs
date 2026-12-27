/// wakes paced live-playback loops when a new commit bumps the generation.
struct LivePacer {
    revision: std::sync::Mutex<u64>,
    cond: std::sync::Condvar,
}

impl LivePacer {
    fn new() -> Self {
        Self {
            revision: std::sync::Mutex::new(0),
            cond: std::sync::Condvar::new(),
        }
    }

    fn revision(&self) -> u64 {
        *self
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn notify(&self) {
        let mut revision = self
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *revision = revision.wrapping_add(1);
        self.cond.notify_all();
    }

    /// blocks until `deadline` or until `notify` is called, whichever comes
    /// first. callers with a condition outside this mutex must capture the
    /// revision before checking that condition and use `wait_until_after`.
    fn wait_until(&self, deadline: std::time::Instant) {
        self.wait_until_after(self.revision(), deadline);
    }

    fn wait_until_after(&self, observed: u64, deadline: std::time::Instant) {
        let guard = self
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *guard != observed {
            return;
        }
        let now = std::time::Instant::now();
        if deadline <= now {
            return;
        }
        let _ = self
            .cond
            .wait_timeout_while(guard, deadline - now, |revision| *revision == observed);
    }
}

/// per-output rendering state: the lazily-created gpu resources, the shm fast
/// path, and playback bookkeeping for one monitor.
struct RenderState {
    /// GPU resources are grouped behind one ownership boundary so the next
    /// lazy-GPU step can replace this with an optional, on-demand state
    /// without changing static Wayland/shm fields.
    gpu: Option<GpuState>,
    renderer: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Renderer>>>>,
    display_ptr: SendDisplayPtr,
    raw_surface: SendDisplayPtr,
    /// Serializes transition rendering. The lock is only ever held by the
    /// detached render task, never by the IPC loop, so a stalled present
    /// cannot freeze the daemon.
    render_lock: std::sync::Arc<std::sync::Mutex<()>>,
    /// one lazily started worker per output; pending work is bounded to the
    /// newest wallpaper request.
    render_worker: std::sync::Mutex<Option<RenderWorker>>,
    /// Bumped on every commit. Live playback checks it each frame and stops
    /// as soon as a new wallpaper supersedes the one it is playing.
    playback_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Wakes paced live-playback loops when a new commit bumps the generation,
    /// so an old player exits immediately instead of after its sleep quantum.
    pacer: std::sync::Arc<LivePacer>,
    current_bind: Option<wgpu::BindGroup>,
    current_tex: Option<wgpu::Texture>,
    width: u32,
    height: u32,
    current_width: u32,
    current_height: u32,
    /// Video playback manager
    video_playback: std::sync::Arc<crate::video::VideoPlayback>,
    /// Hardware backend to request for new decoders (from `video.hw_decode`).
    hw_accel: crate::video::HwAccel,
    /// GPU adapter policy shared by all outputs in this daemon.
    preferred_gpu: crate::video::GpuSelection,
    /// Maximum decoded frames buffered ahead of presentation.
    preload_frames: usize,
    /// Optional cap for live video presentation.
    max_fps: Option<u32>,
    /// Configured default cap, restored when a request omits --fps.
    default_max_fps: Option<u32>,
    /// Current scaling mode for live playback.
    scaling_mode: u32,
    /// Effect used by the active request, for idempotent switch detection.
    current_effect: Option<crate::animation::Effect>,
    image_effects: Arc<std::sync::RwLock<crate::config::ImageEffectsConfig>>,
    current_image_effects: Option<crate::config::ImageEffectsConfig>,
    /// Per-output uniform buffer + bind group (Issue #9 race fix).
    /// Path of the last wallpaper set on this output (for restore).
    last_wallpaper: Option<std::path::PathBuf>,
    /// File identity of the last wallpaper, used to detect in-place replacement.
    last_wallpaper_source: Option<WallpaperSourceId>,
    /// Previous wallpaper state before blank (for restore).
    pre_blank: Option<(std::path::PathBuf, u32)>,
    /// Whether this output is currently blanked.
    blanked: bool,
    /// GIF playback paused state (shared with play_live task).
    gif_paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Shared-memory fast path for completed static wallpapers. Dynamic
    /// content and transitions continue to use wgpu; static content can drop
    /// its GPU image and become compositor-owned with no render loop.
    shm_surface: wl_surface::WlSurface,
    /// Server handle for (re)creating the pool. `Shm` itself is not Clone,
    /// but the underlying proxy is; a fresh handle is minted on demand.
    shm_server: wayland_client::protocol::wl_shm::WlShm,
    shm_pool: SlotPool,
    /// Two buffers cover normal presentation; surge buffers are allocated
    /// only when rapid switching outruns compositor releases.
    shm_buffers: [Option<ShmBuffer>; 4],
    shm_index: usize,
    shm_width: u32,
    shm_height: u32,
    /// Compressed decoded pixels for the static wl_shm path. Keeping the
    /// cache compressed avoids retaining a second full-size framebuffer next
    /// to the compositor-owned shared-memory buffers.
    cached_shm_image: Option<CachedShmImage>,
    shm_reaper: std::sync::Arc<tokio::sync::Notify>,
    /// A layer surface must not switch from wgpu explicit-sync commits to
    /// bufferless `wl_shm` commits. Some compositors reject that sequence
    /// with a missing acquire timeline. Keep static requests on wgpu after
    /// the first GPU presentation for this surface.
    gpu_surface_used: bool,
    /// Cached video texture for reuse across same-dimension video playback.
    /// Reusing Y/UV planes, conversion resources, and output texture avoids
    /// reallocating GPU memory on every video switch when resolution is unchanged.
    /// Wrapped in Arc so it can be shared with active playback tasks.
    cached_video_texture: Option<std::sync::Arc<crate::renderer::VideoTexture>>,
    /// Whether videos restart from the beginning at end of stream.
    loop_video: bool,
}

struct CachedShmImage {
    // path + identity + geometry: the cache only hits when all of them match.
    path: std::path::PathBuf,
    source: WallpaperSourceId,
    scaling_mode: u32,
    output_width: u32,
    output_height: u32,
    width: u32,
    height: u32,
    compressed: Vec<u8>,
    raw_len: usize,
}

/// file identity: dev+ino catches replacement (mv over the path), size+mtime
/// catches in-place edits that keep the inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WallpaperSourceId {
    dev: u64,
    ino: u64,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

fn wallpaper_source_id(path: &std::path::Path) -> Option<WallpaperSourceId> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some(WallpaperSourceId {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn is_unsupported_animated_format(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("apng"))
}

/// gpu resources for one output. `gpu: None` on `RenderState` is the normal
/// state for a static wallpaper - this is only built when something animated
/// or a transition actually needs it.
struct GpuState {
    renderer: std::sync::Arc<Renderer>,
    /// Owned, not leaked: output hotplug must release the swapchain when the
    /// monitor disappears. Detached render tasks clone the `Arc`.
    surface: std::sync::Arc<wgpu::Surface<'static>>,
    format: wgpu::TextureFormat,
    per_output_uniforms: std::sync::Arc<crate::renderer::PerOutputUniforms>,
}

/// everything the transition render task needs; the daemon state has already
/// been promoted to the new wallpaper before a transition is spawned.
struct CommitData {
    bg_bind: wgpu::BindGroup,
    new_bind: wgpu::BindGroup,
    img_width: u32,
    img_height: u32,
    old_img_width: u32,
    old_img_height: u32,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    /// Animated frames to play live after the transition, when the committed
    /// file is a GIF.
    animated: Option<crate::animated::AnimatedImage>,
    /// Video metadata when committed file is a video.
    is_video: bool,
    /// Plane and conversion resources retained across transition and playback.
    /// Shared via Arc so the cache can retain it for reuse after playback ends.
    video_texture: Option<std::sync::Arc<crate::renderer::VideoTexture>>,
    /// Playback generation captured at commit time; live playback stops when
    /// it no longer matches `RenderState::playback_gen`.
    generation: u64,
    /// Scaling mode: 0=Fill, 1=Fit, 2=Stretch, 3=Center, 4=Tile.
    scaling_mode: u32,
    image_effects: Arc<std::sync::RwLock<crate::config::ImageEffectsConfig>>,
    /// Optional cap for live video presentation.
    max_fps: Option<u32>,
}

// a render task reads the latest settings at each frame so reloads affect
// live media without stopping its decoder. poisoned locks are recovered - a
// panic elsewhere shouldn't take the wallpaper down.
fn image_effects_snapshot(
    effects: &Arc<std::sync::RwLock<crate::config::ImageEffectsConfig>>,
) -> crate::config::ImageEffectsConfig {
    *effects
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl RenderState {
    fn image_effects_snapshot(&self) -> crate::config::ImageEffectsConfig {
        image_effects_snapshot(&self.image_effects)
    }

    /// lazily creates the shared renderer and this output's wgpu surface.
    /// the renderer is shared by all outputs, the surface is per-output.
    fn ensure_gpu(&mut self) -> anyhow::Result<()> {
        if self.gpu.is_some() {
            return Ok(());
        }

        let renderer = {
            let mut shared = self
                .renderer
                .lock()
                .map_err(|_| anyhow::anyhow!("renderer initialization lock poisoned"))?;
            if let Some(renderer) = shared.as_ref() {
                renderer.clone()
            } else {
                // we're on a blocking worker here, so block_on is allowed
                // (and the only way to await Renderer::new from sync code).
                let renderer = tokio::runtime::Handle::current()
                    .block_on(Renderer::new(&self.preferred_gpu))
                    .map_err(|e| anyhow::anyhow!("GPU init failed: {e}"))?;
                let renderer = std::sync::Arc::new(renderer);
                *shared = Some(renderer.clone());
                renderer
            }
        };

        let window_handle = WaylandWindow {
            display: self.display_ptr.0,
            surface: self.raw_surface.0,
        };
        let wgpu_surface = renderer
            .instance
            .create_surface(&window_handle)
            .map_err(|e| anyhow::anyhow!("wgpu surface creation failed: {e:?}"))?;
        let formats = wgpu_surface.get_capabilities(&renderer.adapter).formats;
        // prefer sRGB BGRA (the usual wayland format), else whatever the
        // compositor offers first.
        let format = formats
            .iter()
            .copied()
            .find(|format| *format == wgpu::TextureFormat::Bgra8UnormSrgb)
            .or_else(|| formats.into_iter().next())
            .unwrap_or(wgpu::TextureFormat::Bgra8UnormSrgb);
        wgpu_surface.configure(
            &renderer.device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                width: self.width,
                height: self.height,
                present_mode: wgpu::PresentMode::Fifo,
                alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                view_formats: vec![],
                color_space: wgpu::SurfaceColorSpace::default(),
                desired_maximum_frame_latency: 1,
            },
        );
        renderer.register_surface_format(format);
        // SAFETY: the wayland display and layer surface are retained by the
        // daemon for the lifetime of this render state. `RenderState` owns a
        // cloned `wl_surface` proxy and output teardown waits for the render
        // lock before dropping it, so extending the borrow to 'static is
        // valid. storing the surface by value (instead of leaking it) lets a
        // disconnected output release the swapchain.
        // SAFETY: `create_surface` borrows the wayland display/surface for
        // the call; the daemon retains both for the lifetime of this render
        // state (the `Connection` lives until process exit and the cloned
        // `wl_surface` proxy is stored in `RenderState`). extending the
        // borrow to `'static` is therefore sound. the `Surface` is later
        // released by dropping the `Arc`, which hands the swapchain back to
        // wgpu; it is not leaked.
        let wgpu_surface: wgpu::Surface<'static> = unsafe { std::mem::transmute(wgpu_surface) };
        let surface = std::sync::Arc::new(wgpu_surface);
        self.gpu = Some(GpuState {
            renderer: renderer.clone(),
            surface,
            format,
            per_output_uniforms: std::sync::Arc::new(renderer.create_per_output_uniforms()),
        });
        Ok(())
    }

    fn set_wallpaper(
        &mut self,
        path: &std::path::Path,
        effect: &crate::animation::Effect,
        duration_ms: u32,
        scaling_mode: u32,
    ) -> anyhow::Result<()> {
        if is_unsupported_animated_format(path) {
            anyhow::bail!("APNG animation is not supported; convert it to GIF");
        }
        // setting the already-active source is an idempotent operation. do
        // not decode it, allocate another gpu texture, or enqueue another
        // transition merely because a watcher/ipc client repeated the same
        // request. this is especially important for bursty wallpaper
        // scripts, where the no-op path should be effectively free.
        if !self.blanked
            && (self.current_bind.is_some() || self.shm_buffers.iter().any(|b| b.is_some()))
            && self.last_wallpaper.as_deref() == Some(path)
            && self.last_wallpaper_source == wallpaper_source_id(path)
            && self.scaling_mode == scaling_mode
            && self.current_effect.as_ref() == Some(effect)
            && self.current_image_effects == Some(self.image_effects_snapshot())
        {
            return Ok(());
        }
        // a zero-duration static commit does not need a shader or a swapchain
        // frame. hand the pixels directly to the compositor and release the
        // persistent gpu image, matching the low-idle-cost architecture used
        // by dedicated static wallpaper daemons.
        let is_animated_image = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("gif") || extension.eq_ignore_ascii_case("apng")
            });
        if duration_ms == 0
            && !is_animated_image
            && !crate::video::VideoDecoder::is_video_file(path)
            && !self.gpu_surface_used
            && self.commit_static_shm(path, scaling_mode)?
        {
            self.current_bind = None;
            self.current_tex = None;
            self.current_width = 0;
            self.current_height = 0;
            self.scaling_mode = scaling_mode;
            self.current_effect = Some(effect.clone());
            self.current_image_effects = Some(self.image_effects_snapshot());
            self.last_wallpaper = Some(path.to_path_buf());
            self.last_wallpaper_source = wallpaper_source_id(path);
            self.blanked = false;
            // dropping the old bind group/texture is enough to release the
            // rust-side ownership. a blocking device drain here would make
            // every static switch wait for unrelated gpu work even though the
            // new frame is already compositor-owned through wl_shm. the
            // render path polls when it actually needs synchronization.
            return Ok(());
        }
        self.ensure_gpu()?;
        let custom_effect = match effect {
            crate::animation::Effect::Custom(name) => {
                let gpu = self
                    .gpu
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("GPU state was not initialized"))?;
                Some(
                    gpu.renderer
                        .ensure_custom_effect(name, gpu.format)
                        .map_err(|error| {
                            anyhow::anyhow!("could not load effect '{name}': {error}")
                        })?,
                )
            }
            _ => None,
        };
        let commit = self.commit_wallpaper(path, scaling_mode)?;
        self.gpu_surface_used = true;
        self.scaling_mode = scaling_mode;
        self.current_effect = Some(effect.clone());
        self.current_image_effects = Some(self.image_effects_snapshot());
        self.spawn_transition(commit, effect, custom_effect, duration_ms);
        // update last_wallpaper after successful commit
        self.last_wallpaper = Some(path.to_path_buf());
        self.last_wallpaper_source = wallpaper_source_id(path);
        self.blanked = false;
        Ok(())
    }

    fn commit_static_shm(
        &mut self,
        path: &std::path::Path,
        scaling_mode: u32,
    ) -> anyhow::Result<bool> {
        use image::{ImageDecoder, ImageReader};
        use std::os::unix::fs::MetadataExt as _;

        // the wgpu transition task and the wl_shm fast path target the same
        // layer surface. serialize the protocol commit so a static switch
        // cannot race an in-flight gpu present.
        // a transition can be parked indefinitely in FIFO present while a
        // compositor is suspended or a monitor is disabled. never make an
        // ipc/static switch wait behind that task: try_lock failing falls
        // back to the normal gpu commit, which promotes the new generation
        // and lets the stale transition exit before it renders again.
        let Some(_render_guard) = self.render_lock.try_lock().ok() else {
            return Ok(false);
        };

        // reuse the last decoded+compressed static image when nothing about
        // it changed (same file contents, mode and output size).
        let source = std::fs::metadata(path)?;
        let current_source = wallpaper_source_id(path);
        let cached = self.cached_shm_image.as_ref().filter(|cached| {
            cached.path == path
                && current_source == Some(cached.source)
                && cached.scaling_mode == scaling_mode
                && cached.output_width == self.width
                && cached.output_height == self.height
        });
        let cached_rgba = cached.and_then(|cached| {
            zstd::bulk::decompress(&cached.compressed, cached.raw_len)
                .ok()
                .map(|rgba| (rgba, cached.width, cached.height))
        });
        let (rgba, width, height) = if let Some((rgba, width, height)) = cached_rgba {
            (rgba, width, height)
        } else {
            let decoder = ImageReader::open(path)?.into_decoder()?;
            let (source_width, source_height) = decoder.dimensions();
            Renderer::validate_static_decode(source_width, source_height, decoder.total_bytes())?;
            let image = image::DynamicImage::from_decoder(decoder)?;
            let (rgba, width, height) = crate::renderer::prepare_image_rgba(
                &image,
                self.width,
                self.height,
                scaling_mode,
                wgpu::Limits::default().max_texture_dimension_2d,
            )?;
            let (rgba, width, height) = if scaling_mode == 0
                && (width != self.width || height != self.height)
                && let Some(cropped) = crop_fill_to_output(&rgba, self.width, self.height)
            {
                (cropped, self.width, self.height)
            } else {
                (rgba, width, height)
            };
            let rgba = rgba.into_raw();
            let compressed = zstd::bulk::compress(&rgba, 1)?;
            if compressed.len() <= STATIC_CACHE_LIMIT_BYTES {
                self.cached_shm_image = Some(CachedShmImage {
                    path: path.to_path_buf(),
                    source: WallpaperSourceId {
                        dev: source.dev(),
                        ino: source.ino(),
                        size: source.len(),
                        modified: source.modified().ok(),
                    },
                    scaling_mode,
                    output_width: self.width,
                    output_height: self.height,
                    width,
                    height,
                    raw_len: rgba.len(),
                    compressed,
                });
            } else {
                self.cached_shm_image = None;
            }
            (rgba, width, height)
        };
        if width != self.width || height != self.height {
            // wl_shm buffers are displayed at their native size. the gpu path
            // remains responsible for center/tile and other non-fullscreen
            // modes that cannot be represented by one compositor buffer.
            return Ok(false);
        }

        let stride = width
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("static image stride overflow"))?;
        // Reuse released slots first. Bounded surge buffers cover short bursts
        // while the compositor is still reading earlier commits.
        let mut used_slot = 0usize;
        let mut chosen: Option<ShmBuffer> = None;
        if self.shm_width == width && self.shm_height == height {
            for _ in 0..self.shm_buffers.len() {
                let slot = self.shm_index % self.shm_buffers.len();
                self.shm_index = self.shm_index.wrapping_add(1);
                if let Some(buffer) = self.shm_buffers[slot].take() {
                    if buffer.canvas(&mut self.shm_pool).is_some() {
                        chosen = Some(buffer);
                        used_slot = slot;
                        break;
                    }
                    self.shm_buffers[slot] = Some(buffer);
                }
            }
            if chosen.is_none() && self.shm_buffers.iter().all(Option::is_some) {
                // All slots are busy under sustained flood. Wait briefly for a
                // release on a detached task (never the Wayland event loop).
                'wait: for _ in 0..10 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    for slot in 0..self.shm_buffers.len() {
                        if let Some(buffer) = self.shm_buffers[slot].take() {
                            if buffer.canvas(&mut self.shm_pool).is_some() {
                                chosen = Some(buffer);
                                used_slot = slot;
                                break 'wait;
                            }
                            self.shm_buffers[slot] = Some(buffer);
                        }
                    }
                }
            }
        } else {
            // Output size changed: drop buffers sized for the previous mode.
            self.shm_buffers = [None, None, None, None];
        }
        let buffer = match chosen {
            Some(buffer) => buffer,
            None => {
                // Never grow the pool beyond four slots:
                // pool growth is process-lifetime high-water billed to
                // post-workload RSS (measured ~390 MiB retained after 90
                // rapid switches with unbounded growth).
                if self.shm_width != width || self.shm_height != height {
                    // Output size changed: reset the bounded pool (rare path).
                    self.shm_buffers = [None, None, None, None];
                    let (new_buffer, _) = self.shm_pool.create_buffer(
                        width as i32,
                        height as i32,
                        stride as i32,
                        wayland_client::protocol::wl_shm::Format::Xrgb8888,
                    )?;
                    used_slot = 0;
                    new_buffer
                } else if let Some(slot) = self.shm_buffers.iter().position(|slot| slot.is_none()) {
                    // Allocate surge slots only when preceding buffers are busy.
                    let (new_buffer, _) = self.shm_pool.create_buffer(
                        width as i32,
                        height as i32,
                        stride as i32,
                        wayland_client::protocol::wl_shm::Format::Xrgb8888,
                    )?;
                    used_slot = slot;
                    new_buffer
                } else {
                    // All slots busy: the compositor is more than a frame
                    // behind under flood. Fall back to the GPU path instead
                    // of growing the pool; it promotes its own texture and
                    // a later commit reuses a released slot.
                    return Ok(false);
                }
            }
        };
        let canvas = buffer
            .canvas(&mut self.shm_pool)
            .ok_or_else(|| anyhow::anyhow!("shared-memory wallpaper buffer is still active"))?;
        for (src, dst) in rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(canvas.as_chunks_mut::<4>().0.iter_mut())
        {
            // XRGB8888 is stored as B,G,R,X on little-endian Wayland hosts.
            // Write channels directly so the hot conversion loop does not
            // construct a temporary slice for every pixel.
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 0xff;
        }
        buffer
            .attach_to(&self.shm_surface)
            .map_err(|e| anyhow::anyhow!(e))?;
        self.shm_surface
            .damage_buffer(0, 0, width as i32, height as i32);
        // Stop the old animation only after the replacement has decoded and
        // its buffer is ready to commit. This keeps the current wallpaper
        // alive when file decoding or buffer preparation fails.
        self.playback_gen.fetch_add(1, Ordering::SeqCst);
        self.pacer.notify();
        self.video_playback.stop();
        self.shm_surface.commit();
        self.shm_buffers[used_slot] = Some(buffer);
        self.shm_width = width;
        self.shm_height = height;
        // Static restores run outside the dispatch thread, which may already
        // be waiting for server events. Flush the commit so mapping the surface
        // does not depend on an unrelated event waking that thread.
        let backend = self
            .shm_surface
            .backend()
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("Wayland connection closed during static commit"))?;
        Connection::from_backend(backend).flush()?;
        self.shm_reaper.notify_one();
        Ok(true)
    }

    /// Loads the new wallpaper and atomically promotes it to the current
    /// frame. The outgoing bind group stays alive for the transition, so the
    /// render task can keep drawing from it after this commit returns.
    fn commit_wallpaper(
        &mut self,
        path: &std::path::Path,
        scaling_mode: u32,
    ) -> anyhow::Result<CommitData> {
        use image::{ImageDecoder, ImageReader};
        let gpu = self
            .gpu
            .as_ref()
            .expect("GPU state required for dynamic content");

        // Check if this is a video file FIRST
        if crate::video::VideoDecoder::is_video_file(path) {
            tracing::info!("Video file detected: {:?}", path);

            let generation = self.playback_gen.load(Ordering::SeqCst).wrapping_add(1);
            let renderer = gpu.renderer.clone();
            // Prepare and validate the new decoder before replacing active
            // playback. A failed video therefore leaves the old wallpaper and
            // decoder untouched.
            let mut prepared = crate::video::VideoPlayback::prepare(
                path,
                self.hw_accel,
                self.preload_frames,
                self.loop_video,
                self.current_width,
                self.current_height,
                // Allow slow software decoders a fair window to produce the
                // first frame before falling back to a black start.
                std::time::Duration::from_secs(5),
                move |metadata| {
                    renderer
                        .validate_video_texture(metadata.width, metadata.height)
                        .map_err(crate::video::VideoError::GpuResourceCreation)
                },
            )?;
            prepared.set_max_output_fps(self.max_fps);
            let metadata = prepared.metadata().clone();
            let first_frame = prepared.take_first_frame();

            let (tex_width, tex_height) = first_frame
                .as_ref()
                .map(|frame| (frame.width, frame.height))
                .unwrap_or((metadata.width, metadata.height));

            // Reuse the cached video texture if dimensions match, avoiding
            // Y/UV/output texture reallocation when switching between same-resolution videos.
            let video_texture = if let Some(cached) = self.cached_video_texture.as_ref()
                && cached.matches_dimensions(tex_width, tex_height)
            {
                tracing::debug!("Reusing video texture for {}x{}", tex_width, tex_height);
                // Keep the Arc in the cache; clone for CommitData so both hold a reference
                cached.clone()
            } else {
                if let Some(previous) = self.cached_video_texture.as_ref() {
                    tracing::debug!(
                        "Video resolution changed, recreating texture: {}x{} -> {}x{}",
                        previous.width(),
                        previous.height(),
                        tex_width,
                        tex_height
                    );
                }
                let new_texture =
                    std::sync::Arc::new(gpu.renderer.create_video_texture(tex_width, tex_height)?);
                // Store in cache for future reuse
                self.cached_video_texture = Some(new_texture.clone());
                new_texture
            };
            let (img_width, img_height) = if let Some(frame) = first_frame {
                gpu.renderer
                    .update_video_texture(&video_texture, &frame.data)?;
                (frame.width, frame.height)
            } else {
                // WebGPU initializes the output to black when no frame arrives.
                tracing::warn!("No first frame available, using black texture");
                (metadata.width, metadata.height)
            };
            self.video_playback.commit(prepared, generation);
            self.playback_gen.store(generation, Ordering::SeqCst);
            self.pacer.notify();
            let new_tex = video_texture.texture().clone();
            let new_bind = video_texture.bind_group().clone();

            let old_bind = self.current_bind.take();
            let (old_img_width, old_img_height) = if old_bind.is_some() {
                (self.current_width.max(1), self.current_height.max(1))
            } else {
                (img_width, img_height)
            };
            let bg_bind = old_bind.unwrap_or_else(|| new_bind.clone());

            drop(self.current_tex.take());
            self.current_tex = Some(new_tex);
            self.current_bind = Some(new_bind.clone());
            self.current_width = img_width;
            self.current_height = img_height;

            return Ok(CommitData {
                bg_bind,
                new_bind,
                img_width,
                img_height,
                old_img_width,
                old_img_height,
                format: gpu.format,
                width: self.width,
                height: self.height,
                animated: None,
                is_video: true,
                video_texture: Some(video_texture),
                generation,
                scaling_mode,
                image_effects: self.image_effects.clone(),
                max_fps: self.max_fps,
            });
        }

        // Stream animated frames (GIF) on demand during playback; the
        // transition's incoming texture is the GIF's first frame.
        let mut animated = crate::animated::AnimatedImage::decode(path)?;
        let (new_tex, new_bind, img_width, img_height) = if let Some(anim) = animated.as_mut() {
            let (w, h) = (anim.width, anim.height);
            let (tex, bind) = gpu.renderer.create_texture(w, h)?;
            let first = anim.first_frame();
            if !first.is_empty() {
                gpu.renderer.update_texture(&tex, first, w, h);
            }
            (tex, bind, w, h)
        } else {
            let decoder = ImageReader::open(path)?.into_decoder()?;
            let (source_width, source_height) = decoder.dimensions();
            Renderer::validate_static_decode(source_width, source_height, decoder.total_bytes())?;
            let new_img = image::DynamicImage::from_decoder(decoder)?;
            let (tex, bind, width, height) =
                gpu.renderer
                    .load_texture(&new_img, self.width, self.height, scaling_mode)?;
            (tex, bind, width, height)
        };

        // Only supersede active video playback after the replacement has
        // decoded and allocated successfully.
        self.video_playback.stop();
        // Release cached video texture when switching away from video.
        // Static and GIF wallpapers don't need NV12 conversion resources.
        self.cached_video_texture = None;

        let old_bind = self.current_bind.take();
        let (old_img_width, old_img_height) = if old_bind.is_some() {
            (self.current_width.max(1), self.current_height.max(1))
        } else {
            (img_width, img_height)
        };
        // Keep the last image as the outgoing frame. On the first ever run,
        // using the incoming image for both sides is a clean no-op transition;
        // it avoids a black flash while still allowing the cached wallpaper
        // restored at daemon startup to become the real outgoing frame.
        let bg_bind = old_bind.unwrap_or_else(|| new_bind.clone());

        drop(self.current_tex.take());
        self.current_tex = Some(new_tex);
        self.current_bind = Some(new_bind.clone());
        self.current_width = img_width;
        self.current_height = img_height;

        let generation = self.playback_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.pacer.notify();

        Ok(CommitData {
            bg_bind,
            new_bind,
            img_width,
            img_height,
            old_img_width,
            old_img_height,
            format: gpu.format,
            width: self.width,
            height: self.height,
            animated,
            is_video: false,
            video_texture: None,
            generation,
            scaling_mode,
            image_effects: self.image_effects.clone(),
            max_fps: self.max_fps,
        })
    }

    /// Queue the latest output render request without blocking IPC. A stalled
    /// output can hold its single worker, but cannot create a thread per set.
    fn spawn_transition(
        &self,
        commit: CommitData,
        effect: &crate::animation::Effect,
        custom_effect: Option<std::sync::Arc<crate::renderer::CustomEffect>>,
        duration_ms: u32,
    ) {
        let gpu = self
            .gpu
            .as_ref()
            .expect("GPU state required for transitions");
        let renderer = gpu.renderer.clone();
        let surface = std::sync::Arc::clone(&gpu.surface);
        let render_lock = self.render_lock.clone();
        let playback_gen = self.playback_gen.clone();
        let pacer = self.pacer.clone();
        let video_playback = self.video_playback.clone();
        let per_output_uniforms = std::sync::Arc::clone(&gpu.per_output_uniforms);
        let gif_paused = self.gif_paused.clone();
        let effect = effect.clone();
        let task: RenderTask = Box::new(move || {
            render_transition(
                renderer,
                surface,
                render_lock,
                playback_gen,
                pacer,
                video_playback,
                gif_paused,
                commit,
                effect,
                custom_effect,
                duration_ms,
                &per_output_uniforms,
            );
        });
        let result = {
            let mut worker = self
                .render_worker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            worker.get_or_insert_with(RenderWorker::new).submit(task)
        };
        if let Err(error) = result {
            self.playback_gen.fetch_add(1, Ordering::AcqRel);
            self.video_playback.stop();
            tracing::error!("could not queue wallpaper render: {error}");
        }
    }
}

async fn restore_cached_wallpaper(
    name: &str,
    render_state: &Arc<Mutex<RenderState>>,
    config: &crate::config::WallpaperConfig,
) {
    let state_root = wallpaper_state_root();
    let cached = read_wallpaper_state(&state_root, "last_wallpaper", name);
    let configured = configured_wallpaper_path(config, name);
    let Some(path) = cached.or_else(|| configured.clone()) else {
        return;
    };

    let effect = crate::animation::Effect::Fade(crate::animation::FadeParams::default());
    let saved_settings = read_wallpaper_settings(&state_root, name);
    let scaling_mode = saved_settings
        .map(|settings| settings.scaling_mode)
        .unwrap_or_else(|| scaling_mode_code(&config.mode));
    if let Some(settings) = saved_settings {
        render_state.lock().await.max_fps = settings.max_fps;
    }
    // Restoring a cached static wallpaper does not need an entrance
    // transition. Avoid decoding/uploading a temporary GPU frame at daemon
    // startup; static images can settle directly through the zero-duration
    // path, while GIF/video inputs still select their dynamic pipeline.
    if let Err(err) = set_wallpaper_with_retry(render_state, &path, &effect, 0, scaling_mode).await
    {
        tracing::warn!("Failed to restore wallpaper for {name} from {path:?}: {err}");
        let fallback = read_wallpaper_state(&state_root, "previous_wallpaper", name)
            .or(configured.filter(|configured| configured != &path));
        let Some(previous) = fallback else { return };
        match set_wallpaper_with_retry(render_state, &previous, &effect, 0, scaling_mode).await {
            Ok(()) => {
                if let Err(persist_err) =
                    write_wallpaper_state(&state_root, "last_wallpaper", name, &previous)
                {
                    tracing::warn!(
                        "Restored previous wallpaper for {name}, but failed to update state: {persist_err}"
                    );
                } else {
                    tracing::warn!("Restored previous wallpaper for {name} after {path:?} failed");
                }
            }
            Err(previous_err) => tracing::warn!(
                "Failed to restore previous wallpaper for {name} from {previous:?}: {previous_err}"
            ),
        }
    }
}

const WALLPAPER_RETRY_ATTEMPTS: usize = 3;
const WALLPAPER_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(150);
/// `SlotPool` grows automatically when a buffer does not fit. keep daemon
/// startup cheap instead of reserving a full output-sized shm mapping before
/// the first static wallpaper is requested.
const INITIAL_SHM_POOL_BYTES: usize = 4096;
/// keep the static cache from competing with the compositor's framebuffer
/// buffers. large photographic frames are decoded again instead of becoming
/// a hidden resident-memory tax.
const STATIC_CACHE_LIMIT_BYTES: usize = 4 * 1024 * 1024;

/// center-crops a cover-scaled image down to exactly the output size. none
/// when the image is smaller than the output - it can't cover, and cropping
/// would just cut content for nothing.
fn crop_fill_to_output(
    image: &image::RgbaImage,
    output_width: u32,
    output_height: u32,
) -> Option<image::RgbaImage> {
    let (width, height) = image.dimensions();
    if output_width == 0 || output_height == 0 || width < output_width || height < output_height {
        return None;
    }

    Some(
        image::imageops::crop_imm(
            image,
            (width - output_width) / 2,
            (height - output_height) / 2,
            output_width,
            output_height,
        )
        .to_image(),
    )
}

/// runs a wallpaper switch on a blocking thread and retries transient errors.
/// the state lock is released between attempts - we never sleep with it held.
async fn set_wallpaper_with_retry(
    render_state: &Arc<Mutex<RenderState>>,
    path: &std::path::Path,
    effect: &crate::animation::Effect,
    duration_ms: u32,
    scaling_mode: u32,
) -> anyhow::Result<()> {
    let render_state = Arc::clone(render_state);
    let path = path.to_path_buf();
    let effect = effect.clone();

    tokio::task::spawn_blocking(move || {
        let mut attempt = 1;
        loop {
            let result = {
                let mut state = render_state.blocking_lock();
                state.set_wallpaper(&path, &effect, duration_ms, scaling_mode)
            };
            match result {
                Ok(()) => return Ok(()),
                Err(err)
                    if attempt < WALLPAPER_RETRY_ATTEMPTS
                        && is_transient_wallpaper_error(&err) =>
                {
                    tracing::warn!(
                        "Transient wallpaper error for {path:?} (attempt {attempt}/{WALLPAPER_RETRY_ATTEMPTS}): {err}"
                    );
                    attempt += 1;
                    std::thread::sleep(WALLPAPER_RETRY_DELAY);
                }
                Err(err) => return Err(err),
            }
        }
    })
    .await?
}

fn is_transient_wallpaper_error(err: &anyhow::Error) -> bool {
    // walk the anyhow chain: the interesting error is usually wrapped a
    // level or two deep, and only explicitly transient kinds count.
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| {
                matches!(
                    io_err.kind(),
                    std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                )
            })
            || cause
                .downcast_ref::<crate::video::VideoError>()
                .is_some_and(crate::video::VideoError::is_recoverable)
    })
}

// last/previous wallpaper bookkeeping lives in the cache dir, one directory
// per kind and one plain file per monitor. the file holds the raw os string,
// so non-utf8 paths survive (there's a test for that).
fn wallpaper_state_root() -> std::path::PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join("wallr")
}

fn wallpaper_state_path(root: &std::path::Path, state_dir: &str, name: &str) -> std::path::PathBuf {
    root.join(state_dir).join(safe_state_component(name))
}

fn safe_state_component(name: &str) -> String {
    if name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return name.to_string();
    }

    let mut encoded = String::with_capacity(name.len() * 2);
    for byte in name.bytes() {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn read_wallpaper_state(
    root: &std::path::Path,
    state_dir: &str,
    name: &str,
) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    // raw bytes in, OsString out - never a utf8 round trip.
    let path = std::fs::read(wallpaper_state_path(root, state_dir, name)).ok()?;
    let wallpaper = std::path::PathBuf::from(std::ffi::OsString::from_vec(path));
    (!wallpaper.as_os_str().is_empty()).then_some(wallpaper)
}

fn write_wallpaper_state(
    root: &std::path::Path,
    state_dir: &str,
    name: &str,
    wallpaper: &std::path::Path,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_ID: AtomicU64 = AtomicU64::new(0);

    let state_path = wallpaper_state_path(root, state_dir, name);
    let parent = state_path
        .parent()
        .ok_or_else(|| std::io::Error::other("wallpaper state path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let file_name = state_path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("wallpaper");

    // same atomic write dance as history: unique temp file, fsync, rename.
    loop {
        let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temporary_path = parent.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), id));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
        {
            Ok(mut temporary) => {
                if let Err(err) = temporary
                    .write_all(wallpaper.as_os_str().as_bytes())
                    .and_then(|()| temporary.sync_all())
                    .and_then(|()| std::fs::rename(&temporary_path, &state_path))
                {
                    let _ = std::fs::remove_file(&temporary_path);
                    return Err(err);
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

fn persist_wallpaper(name: &str, wallpaper: &std::path::Path) -> std::io::Result<()> {
    // resolve the default root once; persist_wallpaper_at is the testable core.
    let root = wallpaper_state_root();
    persist_wallpaper_at(&root, name, wallpaper)
}

#[derive(Clone, Copy)]
struct WallpaperSettings {
    scaling_mode: u32,
    max_fps: Option<u32>,
}

fn read_wallpaper_settings(root: &std::path::Path, name: &str) -> Option<WallpaperSettings> {
    let value =
        std::fs::read_to_string(wallpaper_state_path(root, "wallpaper_settings", name)).ok()?;
    let (scale, fps) = value.trim().split_once(':')?;
    Some(WallpaperSettings {
        scaling_mode: scale.parse().ok()?,
        max_fps: match fps.parse::<u32>().ok()? {
            0 => None,
            value if value <= crate::ipc::MAX_VIDEO_FPS => Some(value),
            _ => return None,
        },
    })
}

fn write_wallpaper_settings(
    root: &std::path::Path,
    name: &str,
    settings: WallpaperSettings,
) -> std::io::Result<()> {
    let value = format!(
        "{}:{}",
        settings.scaling_mode,
        settings.max_fps.unwrap_or(0)
    );
    write_wallpaper_state(
        root,
        "wallpaper_settings",
        name,
        std::path::Path::new(&value),
    )
}

fn persist_wallpaper_settings(name: &str, settings: WallpaperSettings) -> std::io::Result<()> {
    write_wallpaper_settings(&wallpaper_state_root(), name, settings)
}

fn persist_wallpaper_at(
    root: &std::path::Path,
    name: &str,
    wallpaper: &std::path::Path,
) -> std::io::Result<()> {
    let current = read_wallpaper_state(root, "last_wallpaper", name);
    // hot-path no-op: a repeated set of the already-active wallpaper (bursty
    // scripts, benchmark loops) must not pay two temp-file writes, two
    // fsyncs, and two renames per call. the on-disk state is already correct,
    // and fsync latency spikes are the dominant jitter source on this path.
    if current.as_deref() == Some(wallpaper) {
        return Ok(());
    }
    // only rotate to "previous" when the old file still exists and is
    // actually different - restoring a deleted path would fail later.
    let previous = current.filter(|current| current.exists() && current != wallpaper);
    write_wallpaper_state(root, "last_wallpaper", name, wallpaper)?;
    if let Some(previous) = previous {
        write_wallpaper_state(root, "previous_wallpaper", name, &previous)?;
    }
    Ok(())
}

/// presents one frame per vsync until the wall-clock duration elapses. with
/// `PresentMode::Fifo`, `get_current_texture` blocks until the previous frame
/// is presented, so this loop is paced to the monitor refresh rate, and the
/// transition lasts exactly `duration_ms` on any refresh rate - frame-count
/// pacing would run too fast on high-refresh panels and too slow when the
/// present rate is low. if the compositor stops presenting, the loop can park
/// inside a present; that is fine here because the task is detached.
#[allow(clippy::too_many_arguments)]
fn render_transition(
    renderer: std::sync::Arc<Renderer>,
    surface: std::sync::Arc<wgpu::Surface<'static>>,
    render_lock: std::sync::Arc<std::sync::Mutex<()>>,
    playback_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pacer: std::sync::Arc<LivePacer>,
    video_playback: std::sync::Arc<crate::video::VideoPlayback>,
    gif_paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut commit: CommitData,
    effect: crate::animation::Effect,
    custom_effect: Option<std::sync::Arc<crate::renderer::CustomEffect>>,
    duration_ms: u32,
    per_output_uniforms: &crate::renderer::PerOutputUniforms,
) {
    // do this check before taking the render lock. rapid ipc updates can
    // otherwise queue several detached tasks, each retaining a complete
    // incoming/outgoing gpu resource pair while waiting for its turn.
    if playback_gen.load(Ordering::Acquire) != commit.generation {
        reclaim_commit_resources(&renderer, commit);
        return;
    }
    let _guard = render_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let duration = std::time::Duration::from_millis(u64::from(duration_ms.max(1)));
    let start = std::time::Instant::now();
    loop {
        // a newer commit owns the output now. abort before doing any more
        // cpu/gpu work so superseded transitions release their bind groups,
        // textures, and task stack immediately instead of queueing behind the
        // render lock for the full transition duration.
        if playback_gen.load(Ordering::Acquire) != commit.generation {
            reclaim_commit_resources(&renderer, commit);
            return;
        }
        let progress = start.elapsed().as_secs_f32() / duration.as_secs_f32();
        let uniforms = crate::animation::compute_effect_uniforms(&effect, progress.clamp(0.0, 1.0));
        let image_effects = image_effects_snapshot(&commit.image_effects);
        let status = renderer.render_frame(
            crate::renderer::FrameRequest {
                surface: &surface,
                format: commit.format,
                bg_bind: &commit.bg_bind,
                new_bind: &commit.new_bind,
                effect: &uniforms,
                custom_effect: custom_effect.as_deref(),
                width: commit.width,
                height: commit.height,
                img_width: commit.img_width,
                img_height: commit.img_height,
                old_img_width: commit.old_img_width,
                old_img_height: commit.old_img_height,
                scaling_mode: commit.scaling_mode,
                image_effects: &image_effects,
            },
            per_output_uniforms,
        );
        let status = match status {
            Ok(status) => status,
            Err(err) => {
                eprintln!("wallr: transition render failed: {err}");
                break;
            }
        };
        match status {
            crate::renderer::FrameStatus::Presented => {
                if transition_frame_complete(progress, status) {
                    break;
                }
            }
            // a stalled compositor parks inside `get_current_texture`; a
            // timeout just means "try the next vsync" without breaking the
            // wall-clock duration. yield briefly so a struggling compositor
            // is not hammered with back-to-back acquires.
            crate::renderer::FrameStatus::TimedOut => {
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            // the swapchain is stale (resize, scale, recreation). reconfigure
            // once and continue the transition instead of blanking.
            crate::renderer::FrameStatus::Outdated | crate::renderer::FrameStatus::Lost => {
                surface.configure(
                    &renderer.device,
                    &wgpu::SurfaceConfiguration {
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                        format: commit.format,
                        width: commit.width.max(1),
                        height: commit.height.max(1),
                        present_mode: wgpu::PresentMode::Fifo,
                        alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                        view_formats: vec![],
                        color_space: wgpu::SurfaceColorSpace::default(),
                        desired_maximum_frame_latency: 1,
                    },
                );
            }
        }
    }

    // the transition ended; if the committed wallpaper is an animated gif and
    // nothing superseded it while we rendered, keep the render lock and play
    // the frames live until the next commit bumps the generation.
    let mut animated = commit.animated.take();
    if let Some(animated) = animated.as_mut()
        && playback_gen.load(Ordering::SeqCst) == commit.generation
    {
        play_live(
            &renderer,
            &surface,
            &commit,
            animated,
            &playback_gen,
            &pacer,
            &gif_paused,
            per_output_uniforms,
        );
    } else if commit.is_video && playback_gen.load(Ordering::SeqCst) == commit.generation {
        play_video(
            &renderer,
            &surface,
            &commit,
            &video_playback,
            &playback_gen,
            &pacer,
            per_output_uniforms,
        );
    }
    // ensure resources from a completed static transition, or a live player
    // that just stopped, are handed back to the backend before the detached
    // task disappears. this is intentionally outside the frame hot path.
    reclaim_commit_resources(&renderer, commit);
}

fn transition_frame_complete(progress: f32, status: crate::renderer::FrameStatus) -> bool {
    progress >= 1.0 && matches!(status, crate::renderer::FrameStatus::Presented)
}

/// drops the commit's textures/bind groups and makes the gpu finish with them
/// while we can still afford to wait (we're on a detached blocking task).
fn reclaim_commit_resources(renderer: &Renderer, commit: CommitData) {
    drop(commit);
    renderer
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .ok();
}

/// gif double-buffer slot advance.
///
/// returns the new (displayed texture index, displayed frame, idle-texture
/// frame) plus whether the requested frame can be shown. a failed upload
/// leaves the previous frame presented so the caller retries; flipping to
/// an unwritten texture makes the wallpaper visibly alternate between the
/// old and new image.
fn advance_gif_slots(
    cur: usize,
    cur_frame: usize,
    next_frame: usize,
    index: usize,
    upload_ok: bool,
) -> (usize, usize, usize, bool) {
    if index == cur_frame {
        return (cur, cur_frame, next_frame, true);
    }
    let target = cur ^ 1;
    if next_frame == index {
        // The idle texture was already warmed with this frame.
        return (target, index, next_frame, true);
    }
    if upload_ok {
        return (target, index, index, true);
    }
    (cur, cur_frame, next_frame, false)
}

// work in nanoseconds so long-running animations do not wrap a loop counter.
fn next_gif_frame_boundary(
    elapsed: std::time::Duration,
    total: std::time::Duration,
    frame_start: std::time::Duration,
) -> std::time::Duration {
    let total_nanos = total.as_nanos().max(1);
    // start of the current loop = elapsed rounded down to a multiple of total.
    let loop_start_nanos = elapsed.as_nanos() / total_nanos * total_nanos;
    let loop_start = std::time::Duration::new(
        (loop_start_nanos / 1_000_000_000) as u64,
        (loop_start_nanos % 1_000_000_000) as u32,
    );
    loop_start.saturating_add(frame_start)
}

/// presents live wallpaper frames until the next commit. one frame is
/// presented per gif frame boundary instead of at the monitor refresh rate.
/// two textures are double-buffered and frames are decompressed directly
/// into a mapped staging ring (no intermediate copy), so the wake path only
/// presents and the pacing sleep hides the decode/upload entirely.
#[allow(clippy::too_many_arguments)]
fn play_live(
    renderer: &Renderer,
    surface: &wgpu::Surface<'static>,
    commit: &CommitData,
    animated: &mut crate::animated::AnimatedImage,
    playback_gen: &std::sync::atomic::AtomicU64,
    pacer: &LivePacer,
    gif_paused: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    per_output_uniforms: &crate::renderer::PerOutputUniforms,
) {
    let Ok((tex_a, bind_a)) = renderer.create_texture(animated.width, animated.height) else {
        tracing::warn!(
            "GIF dimensions {}x{} exceed the GPU texture limit",
            animated.width,
            animated.height
        );
        return;
    };
    let Ok((tex_b, bind_b)) = renderer.create_texture(animated.width, animated.height) else {
        tracing::warn!(
            "GIF dimensions {}x{} exceed the GPU texture limit",
            animated.width,
            animated.height
        );
        return;
    };
    let (frame_w, frame_h) = (animated.width, animated.height);
    let (bytes_per_row, rows) = (frame_w * 4, frame_h);
    let frame_bytes = bytes_per_row as u64 * rows as u64;

    // map+decompress+copy path needs a byte-per-row multiple of the copy
    // alignment; fall back to write_texture for odd widths.
    let direct_upload = bytes_per_row % 256 == 0;
    let staging: Vec<wgpu::Buffer> = if direct_upload {
        (0..2)
            .map(|_| {
                renderer.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("wallr-gif-staging"),
                    size: frame_bytes,
                    usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let first = animated.first_frame();
    if !first.is_empty() {
        renderer.update_texture(&tex_a, first, frame_w, frame_h);
        renderer.update_texture(&tex_b, first, frame_w, frame_h);
    }
    let binds = [bind_a, bind_b];
    let textures = [tex_a, tex_b];

    // uploads frame `index` into `textures[tgt]`. returns true when the gpu
    // copy was recorded.
    let upload = |renderer: &Renderer,
                  tgt: usize,
                  index: usize,
                  slot: usize,
                  animated: &mut crate::animated::AnimatedImage|
     -> bool {
        if direct_upload {
            let buffer = &staging[slot];
            let slice = buffer.slice(..);
            let (mapped_tx, mapped_rx) = std::sync::mpsc::sync_channel(1);
            slice.map_async(wgpu::MapMode::Write, move |result| {
                let _ = mapped_tx.send(result);
            });
            let mapped = renderer
                .device
                .poll(wgpu::PollType::wait_indefinitely())
                .is_ok()
                && matches!(mapped_rx.recv(), Ok(Ok(())));
            if !mapped {
                buffer.unmap();
                tracing::warn!("GIF staging buffer could not be mapped; keeping the current frame");
                return false;
            }
            let size = slice.size() as usize;
            let mut tmp = vec![0u8; size];
            let ok = animated.decompress_into(index, &mut tmp);
            let copied = if ok {
                match slice.get_mapped_range_mut() {
                    Ok(mut range) => {
                        range.copy_from_slice(&tmp);
                        true
                    }
                    Err(err) => {
                        tracing::warn!("GIF staging buffer range could not be accessed: {err}");
                        false
                    }
                }
            } else {
                false
            };
            buffer.unmap();
            if copied {
                let mut encoder = renderer
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                encoder.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(bytes_per_row),
                            rows_per_image: Some(rows),
                        },
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &textures[tgt],
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: frame_w,
                        height: frame_h,
                        depth_or_array_layers: 1,
                    },
                );
                renderer.queue.submit([encoder.finish()]);
                return true;
            }
        } else {
            let frame = animated.frame_at(index);
            if !frame.is_empty() {
                renderer.update_texture(&textures[tgt], frame, frame_w, frame_h);
                return true;
            }
        }
        false
    };

    let mut cur = 0usize; // texture index currently holding the presented frame
    let mut cur_frame = 0usize; // frame index currently in texture `cur`
    let mut next_frame = 0usize; // frame index currently in the idle texture
    let mut slot = 0usize; // staging ring slot for the next upload
    let start = std::time::Instant::now();
    let mut paused_elapsed = std::time::Duration::ZERO; // Accumulated pause time
    let static_effect = crate::animation::Effect::Fade(crate::animation::FadeParams::default());
    loop {
        if playback_gen.load(Ordering::SeqCst) != commit.generation {
            return;
        }

        // Capture the notification revision before reading the pause flag. A
        // resume or replacement between that read and parking must not vanish.
        let wake_revision = pacer.revision();
        // check if paused - if so, keep presenting the current frame but don't advance
        if gif_paused.load(Ordering::SeqCst) {
            // the compositor retains the last committed buffer. re-presenting
            // an identical frame while paused only burns cpu/gpu time and
            // wakes laptops needlessly. park until resume or a replacement
            // wallpaper notifies the shared pacer.
            let pause_start = std::time::Instant::now();
            pacer.wait_until_after(
                wake_revision,
                std::time::Instant::now() + std::time::Duration::from_secs(86_400),
            );
            paused_elapsed += pause_start.elapsed();
            continue;
        }

        let index = animated.frame_index_at(start.elapsed() - paused_elapsed);
        if index != cur_frame {
            // advance the double buffer only when the next frame actually
            // reaches the gpu. uploads fail transiently while the streaming
            // decoder catches up (loop wrap, uncached tail). flipping the
            // presented texture without data would show a stale frame for a
            // whole frame period: the on-screen result looks exactly like
            // the wallpaper alternating old/new/old as uploads alternate
            // success and failure. keep displaying the last good frame and
            // retry on the next pass instead.
            let target = cur ^ 1;
            let upload_ok = if next_frame == index {
                true
            } else {
                let ok = upload(renderer, target, index, slot, animated);
                if ok {
                    slot ^= 1;
                }
                ok
            };
            let (new_cur, new_cur_frame, new_next, displayable) =
                advance_gif_slots(cur, cur_frame, next_frame, index, upload_ok);
            if !displayable {
                // the decoder has not caught up yet. yield briefly so it can
                // produce the frame instead of busy-spinning the program
                // whole (a spin keeps every present late and reads as
                // heavy frame-by-frame staggering); then retry.
                pacer.wait_until(std::time::Instant::now() + std::time::Duration::from_millis(2));
                continue;
            }
            cur = new_cur;
            cur_frame = new_cur_frame;
            next_frame = new_next;
        }
        let uniforms = crate::animation::compute_effect_uniforms(&static_effect, 1.0);
        let image_effects = image_effects_snapshot(&commit.image_effects);
        let status = renderer.render_frame(
            crate::renderer::FrameRequest {
                surface,
                format: commit.format,
                bg_bind: &binds[cur],
                new_bind: &binds[cur],
                effect: &uniforms,
                custom_effect: None,
                width: commit.width,
                height: commit.height,
                img_width: animated.width,
                img_height: animated.height,
                old_img_width: animated.width,
                old_img_height: animated.height,
                scaling_mode: commit.scaling_mode,
                image_effects: &image_effects,
            },
            per_output_uniforms,
        );
        match status {
            Ok(crate::renderer::FrameStatus::Presented) => {}
            // a timeout is transient compositor backpressure, not a reason
            // to stop the animation: yield briefly and keep presenting.
            // (previously any non-present status killed gif playback.)
            Ok(crate::renderer::FrameStatus::TimedOut) => {
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            Ok(crate::renderer::FrameStatus::Outdated | crate::renderer::FrameStatus::Lost) => {
                surface.configure(
                    &renderer.device,
                    &wgpu::SurfaceConfiguration {
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                        format: commit.format,
                        width: commit.width.max(1),
                        height: commit.height.max(1),
                        present_mode: wgpu::PresentMode::Fifo,
                        alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                        view_formats: vec![],
                        color_space: wgpu::SurfaceColorSpace::default(),
                        desired_maximum_frame_latency: 1,
                    },
                );
            }
            Err(err) => {
                tracing::warn!("GIF present failed ({err}), stopping playback");
                return;
            }
        }

        // pace to the next gif frame boundary instead of presenting at the
        // monitor refresh rate: an animated wallpaper only needs a present
        // when its frame changes. a commit wakes us via the pacer. the
        // boundary is computed in absolute time (frame_start is loop-relative,
        // so add the completed loops) to stay correct after the animation
        // wraps. while waiting, warm the idle texture with the next frame so
        // the wake path stays on the hot critical section.
        let elapsed = start.elapsed() - paused_elapsed;
        let total: std::time::Duration = animated.total_duration();
        let next_change = next_gif_frame_boundary(elapsed, total, animated.frame_start(index + 1));
        let wait = next_change.saturating_sub(elapsed);
        if wait > std::time::Duration::ZERO {
            let next = index + 1;
            if next_frame != next && upload(renderer, cur ^ 1, next, slot, animated) {
                slot ^= 1;
                next_frame = next;
            }
            // a failed warm leaves next_frame stale on purpose: the boundary
            // path above re-attempts the upload when the frame is needed.
            pacer.wait_until(std::time::Instant::now() + wait);
        }
    }
}

/// what the video loop should do about a present result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoPresentAction {
    Presented,
    Retry,
    Reconfigure,
}

fn video_present_action(status: crate::renderer::FrameStatus) -> VideoPresentAction {
    match status {
        crate::renderer::FrameStatus::Presented => VideoPresentAction::Presented,
        crate::renderer::FrameStatus::TimedOut => VideoPresentAction::Retry,
        crate::renderer::FrameStatus::Outdated | crate::renderer::FrameStatus::Lost => {
            VideoPresentAction::Reconfigure
        }
    }
}

fn video_stall_timeout(fps: Option<f64>) -> std::time::Duration {
    let seconds = fps
        .filter(|fps| fps.is_finite() && *fps > 0.0)
        .map(|fps| (4.0 / fps).clamp(5.0, 60.0))
        .unwrap_or(5.0);
    std::time::Duration::from_secs_f64(seconds)
}

fn video_restart_backoff(attempt: u8) -> std::time::Duration {
    std::time::Duration::from_secs(1u64 << attempt.min(2))
}

/// live video playback loop: continuously updates texture with decoded frames.
fn play_video(
    renderer: &Renderer,
    surface: &wgpu::Surface<'static>,
    commit: &CommitData,
    video_playback: &std::sync::Arc<crate::video::VideoPlayback>,
    playback_gen: &std::sync::atomic::AtomicU64,
    pacer: &LivePacer,
    per_output_uniforms: &crate::renderer::PerOutputUniforms,
) {
    let mut width = commit.img_width;
    let mut height = commit.img_height;

    let Some(initial) = commit.video_texture.as_ref() else {
        tracing::warn!("Video conversion resources unavailable");
        return;
    };
    // task-local texture handle. unchanged resolution reuses the commit's
    // gpu resources every frame (upload + nv12 conversion only); only a
    // genuine mid-stream resolution change recreates them.
    let mut owned_replacement: Option<crate::renderer::VideoTexture> = None;
    let mut texture: &crate::renderer::VideoTexture = initial.as_ref();
    let static_effect = crate::animation::Effect::Fade(crate::animation::FadeParams::default());

    let min_frame_interval = commit
        .max_fps
        .filter(|fps| *fps > 0)
        .map(|fps| std::time::Duration::from_secs_f64(1.0 / f64::from(fps)));
    let mut last_present: Option<std::time::Instant> = None;
    let mut paused_last_iteration = false;
    let stall_timeout = video_stall_timeout(video_playback.metadata().map(|metadata| metadata.fps));
    let mut last_frame_sequence = video_playback.frame_sequence();
    let mut last_progress = std::time::Instant::now();
    let mut restart_attempts = 0u8;
    let mut restart_after = std::time::Instant::now();
    loop {
        // a newer commit superseded us. do NOT touch the shared
        // `video_playback` here: the successor commit already replaced the
        // decoder (video) or stopped it (static image), and stopping it now
        // would kill the successor's playback too.
        if playback_gen.load(Ordering::SeqCst) != commit.generation {
            return;
        }

        if let (Some(interval), Some(previous)) = (min_frame_interval, last_present) {
            pacer.wait_until(previous + interval);
            if playback_gen.load(Ordering::SeqCst) != commit.generation {
                return;
            }
        }

        // pull the next displayable frame. the decoder queue is bounded, so
        // this never blocks; unchanged frames need no upload or presentation.
        let mut frame_uploaded = false;
        if let Some(frame) = video_playback.next_frame_in_generation(commit.generation) {
            // mid-stream resolution change (rare): recreate only the video
            // conversion resources instead of dropping every subsequent frame.
            if frame.width != width || frame.height != height {
                match renderer.create_video_texture(frame.width, frame.height) {
                    Ok(replacement) => {
                        tracing::info!(
                            "Video resolution changed {}x{} -> {}x{}, recreated conversion resources",
                            width,
                            height,
                            frame.width,
                            frame.height
                        );
                        width = frame.width;
                        height = frame.height;
                        // drop any previous mid-stream replacement before
                        // installing the new one so only one spare texture
                        // is ever alive in this task.
                        owned_replacement.take();
                        owned_replacement = Some(replacement);
                        texture = owned_replacement.as_ref().expect("just stored");
                    }
                    Err(err) => {
                        tracing::warn!("Video resolution change rejected: {err}");
                        pacer.wait_until(
                            std::time::Instant::now() + std::time::Duration::from_millis(2),
                        );
                        continue;
                    }
                }
            }
            if let Err(err) = renderer.update_video_texture(texture, &frame.data) {
                // a transient gpu hiccup must not end playback; retry on the
                // next frame instead.
                tracing::warn!("Video frame upload failed: {err}");
            } else {
                frame_uploaded = true;
            }
            // `frame` owns the only copy of the decoded planes; it drops here
            // after gpu upload instead of lingering in any queue or cache.
        }

        if !frame_uploaded {
            if playback_gen.load(Ordering::SeqCst) != commit.generation {
                return;
            }
            if video_playback.is_paused() {
                // deliberately paused: rest cheaply and wait for resume.
                // keep the watchdog and frame pacing state fresh so a resume
                // does not trip the stall detector or replay a burst of stale
                // frames at full speed.
                last_present = None;
                paused_last_iteration = true;
                video_playback.wait_until_resumed_in_generation(commit.generation);
                continue;
            }
            if paused_last_iteration {
                // first iteration after resume: reset pacing baseline so the
                // first post-pause frame is presented immediately instead of
                // being dropped as "already due".
                last_present = None;
                paused_last_iteration = false;
            }
            let decoder_state = video_playback.decoder_state();
            if decoder_state == Some(crate::video::DecoderState::Ended) {
                // non-looping stream finished and drained. park until a
                // commit (generation bump), seek, or resume notifies the
                // pacer instead of polling every 2 ms forever.
                pacer
                    .wait_until(std::time::Instant::now() + std::time::Duration::from_secs(86_400));
                continue;
            }
            let frame_sequence = video_playback.frame_sequence();
            if frame_sequence != last_frame_sequence {
                last_frame_sequence = frame_sequence;
                last_progress = std::time::Instant::now();
                restart_attempts = 0;
            }
            let stalled = decoder_state == Some(crate::video::DecoderState::Failed)
                || last_progress.elapsed() >= stall_timeout;
            if stalled && std::time::Instant::now() >= restart_after {
                if restart_attempts >= 3 {
                    tracing::error!(
                        "video stalled after three decoder restarts; stopping playback"
                    );
                    video_playback.stop_generation(commit.generation);
                    return;
                }
                let backoff = video_restart_backoff(restart_attempts);
                restart_attempts += 1;
                restart_after = std::time::Instant::now() + backoff;
                match video_playback.restart_if_generation(commit.generation) {
                    Ok(true) => {
                        tracing::warn!(
                            "video stalled; decoder restarted (attempt {restart_attempts}/3)"
                        );
                        last_frame_sequence = video_playback.frame_sequence();
                        last_progress = std::time::Instant::now();
                        last_present = None;
                        continue;
                    }
                    Ok(false) => return,
                    Err(error) => {
                        tracing::warn!(
                            "video decoder restart {restart_attempts}/3 failed: {error}"
                        );
                    }
                }
            }
            if playback_gen.load(Ordering::SeqCst) != commit.generation {
                return;
            }
            if decoder_state == Some(crate::video::DecoderState::Failed) {
                pacer.wait_until(restart_after);
            } else if let Some(wait) =
                video_playback.time_until_next_frame_in_generation(commit.generation)
            {
                pacer.wait_until(std::time::Instant::now() + wait);
            } else {
                let watchdog_wait = stall_timeout
                    .saturating_sub(last_progress.elapsed())
                    .min(std::time::Duration::from_secs(1));
                video_playback.wait_for_frame_in_generation(commit.generation, watchdog_wait);
            }
            continue;
        }

        let uniforms = crate::animation::compute_effect_uniforms(&static_effect, 1.0);
        let image_effects = image_effects_snapshot(&commit.image_effects);
        let status = renderer.render_frame(
            crate::renderer::FrameRequest {
                surface,
                format: commit.format,
                bg_bind: texture.bind_group(),
                new_bind: texture.bind_group(),
                effect: &uniforms,
                custom_effect: None,
                width: commit.width,
                height: commit.height,
                img_width: width,
                img_height: height,
                old_img_width: width,
                old_img_height: height,
                scaling_mode: commit.scaling_mode,
                image_effects: &image_effects,
            },
            per_output_uniforms,
        );

        match status.map(video_present_action) {
            Ok(VideoPresentAction::Presented) => {
                last_present = Some(std::time::Instant::now());
            }
            Ok(action) => {
                if action == VideoPresentAction::Reconfigure {
                    surface.configure(
                        &renderer.device,
                        &wgpu::SurfaceConfiguration {
                            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                            format: commit.format,
                            width: commit.width,
                            height: commit.height,
                            present_mode: wgpu::PresentMode::Fifo,
                            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                            view_formats: vec![],
                            color_space: wgpu::SurfaceColorSpace::default(),
                            desired_maximum_frame_latency: 1,
                        },
                    );
                }
                pacer.wait_until(std::time::Instant::now() + std::time::Duration::from_millis(100));
            }
            Err(err) => {
                tracing::warn!("Video present failed ({err}), stopping playback");
                video_playback.stop();
                return;
            }
        }
    }
}

