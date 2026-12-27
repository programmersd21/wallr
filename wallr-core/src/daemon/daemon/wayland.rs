/// Raw handles borrowed by wgpu while it creates a surface.
///
/// The connection and matching surface proxy stay owned by the daemon and
/// render state respectively. The handle itself is temporary and is not
/// retained after `create_surface` returns.
struct WaylandWindow {
    display: *mut std::ffi::c_void,
    surface: *mut std::ffi::c_void,
}

// SAFETY: wgpu requires a Send + Sync handle for surface creation. These
// pointers are only opaque identifiers passed to wgpu; wallr never dereferences
// them. The display pointer names the process-global Wayland `wl_display`
// connection, which lives until process exit. The surface pointer names a
// `wl_surface` whose proxy is cloned into `RenderState::shm_surface` and is not
// destroyed until that state is dropped. Output teardown cancels playback,
// waits for the render lock, and only then drops the layer surface, so no wgpu
// surface outlives the underlying protocol object. The handle is constructed
// and consumed synchronously on one blocking thread and is never retained.
unsafe impl Send for WaylandWindow {}
unsafe impl Sync for WaylandWindow {}

impl HasWindowHandle for WaylandWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, raw_window_handle::HandleError> {
        let surface = std::ptr::NonNull::new(self.surface)
            .ok_or(raw_window_handle::HandleError::Unavailable)?;
        let handle = WaylandWindowHandle::new(surface);
        unsafe { Ok(WindowHandle::borrow_raw(RawWindowHandle::Wayland(handle))) }
    }
}

impl HasDisplayHandle for WaylandWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, raw_window_handle::HandleError> {
        let display = std::ptr::NonNull::new(self.display)
            .ok_or(raw_window_handle::HandleError::Unavailable)?;
        let handle = WaylandDisplayHandle::new(display);
        unsafe { Ok(DisplayHandle::borrow_raw(RawDisplayHandle::Wayland(handle))) }
    }
}

/// cached per-output facts. `wl_output` is kept around so global events can
/// be matched back to an entry.
#[derive(Clone)]
struct OutputInfo {
    name: String,
    width: u32,
    height: u32,
    scale_factor: i32,
    transform: wl_output::Transform,
    wl_output: wl_output::WlOutput,
}

fn transform_swaps_dimensions(transform: wl_output::Transform) -> bool {
    matches!(
        transform,
        wl_output::Transform::_90
            | wl_output::Transform::_270
            | wl_output::Transform::Flipped90
            | wl_output::Transform::Flipped270
    )
}

fn transformed_output_dimensions(
    width: u32,
    height: u32,
    transform: wl_output::Transform,
) -> (u32, u32) {
    if transform_swaps_dimensions(transform) {
        (height, width)
    } else {
        (width, height)
    }
}

fn fractional_buffer_dimensions(logical: (u32, u32), scale: u32) -> (u32, u32) {
    let scaled = |dimension: u32| {
        ((u64::from(dimension) * u64::from(scale) + 60) / 120).clamp(1, u64::from(u32::MAX)) as u32
    };
    (scaled(logical.0), scaled(logical.1))
}

fn unique_output_name(candidate: &str, id: u32, existing: &[String]) -> String {
    if !existing.iter().any(|name| name == candidate) {
        return candidate.to_string();
    }

    let base = format!("{candidate}-{id}");
    if !existing.iter().any(|name| name == &base) {
        return base;
    }

    let mut suffix = 2u32;
    loop {
        let name = format!("{base}-{suffix}");
        if !existing.iter().any(|existing| existing == &name) {
            return name;
        }
        suffix = suffix.saturating_add(1);
    }
}

fn configured_wallpaper_path(
    config: &crate::config::WallpaperConfig,
    monitor: &str,
) -> Option<std::path::PathBuf> {
    config
        .monitors
        .iter()
        .find(|entry| entry.name == monitor)
        .and_then(|entry| entry.file.as_deref())
        .or(config.default.as_deref())
        .and_then(|path| crate::config::expand_path(path).ok())
}

fn scaling_mode_code(mode: &crate::config::ScalingMode) -> u32 {
    match mode {
        crate::config::ScalingMode::Fill => 0,
        crate::config::ScalingMode::Fit => 1,
        crate::config::ScalingMode::Stretch => 2,
        crate::config::ScalingMode::Center => 3,
        crate::config::ScalingMode::Tile => 4,
    }
}

/// ties an output id to its render state, plus an `active` flag so detached
/// cleanup/restore tasks can tell whether they've been superseded by unplug.
#[derive(Clone)]
struct OutputLifecycle {
    name: String,
    render_state: std::sync::Arc<tokio::sync::Mutex<RenderState>>,
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

enum ThemeJob {
    Before {
        hooks: Vec<String>,
        error_hooks: Vec<String>,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    After {
        generation: u64,
        config: Box<WallrConfig>,
        path: std::path::PathBuf,
        options: SetOptions,
    },
}

#[derive(Clone)]
struct ThemeJobQueue {
    sender: crossbeam_channel::Sender<ThemeJob>,
    receiver: crossbeam_channel::Receiver<ThemeJob>,
    /// worker-end receiver, taken on first submit: the theme thread starts
    /// lazily so an idle daemon that never sets a wallpaper carries no
    /// permanent theme thread.
    worker: Arc<std::sync::Mutex<Option<crossbeam_channel::Receiver<ThemeJob>>>>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    submit_lock: Arc<std::sync::Mutex<()>>,
    last_error: Arc<std::sync::Mutex<Option<String>>>,
}

impl ThemeJobQueue {
    fn start(generation: Arc<std::sync::atomic::AtomicU64>) -> std::io::Result<Self> {
        let (sender, receiver) = crossbeam_channel::bounded::<ThemeJob>(1);
        let last_error = Arc::new(std::sync::Mutex::new(None));
        Ok(Self {
            sender,
            receiver: receiver.clone(),
            worker: Arc::new(std::sync::Mutex::new(Some(receiver))),
            generation,
            submit_lock: Arc::new(std::sync::Mutex::new(())),
            last_error,
        })
    }

    /// spawn the theme worker on first use. returns false (job dropped by
    /// the caller) if the thread could not be created.
    fn ensure_worker(&self) -> bool {
        let mut slot = match self.worker.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(worker_receiver) = slot.take() else {
            return true;
        };
        let generation = self.generation.clone();
        let worker_error = self.last_error.clone();
        let thread_receiver = worker_receiver.clone();
        let spawned = std::thread::Builder::new()
            .name("wallr-theme".into())
            .spawn(move || {
                while let Ok(job) = thread_receiver.recv() {
                    match job {
                        ThemeJob::Before {
                            hooks,
                            error_hooks,
                            reply,
                        } => {
                            let result = crate::theme::run_hooks(&hooks);
                            if result.is_err() {
                                let _ = crate::theme::run_hooks(&error_hooks);
                            }
                            let _ = reply.send(result.map_err(|error| error.to_string()));
                        }
                        ThemeJob::After {
                            generation: job_generation,
                            config,
                            path,
                            options,
                        } => {
                            if generation.load(Ordering::Acquire) != job_generation {
                                continue;
                            }
                            let mut engine = match WallpaperEngine::new(*config) {
                                Ok(engine) => engine,
                                Err(error) => {
                                    set_theme_error_if_current(
                                        &generation,
                                        &worker_error,
                                        job_generation,
                                        Some(format!("theme setup failed: {error}")),
                                    );
                                    tracing::warn!(
                                        "post-render theme setup failed for {path:?}: {error}"
                                    );
                                    continue;
                                }
                            };
                            let result = engine.set_wallpaper_after_apply_blocking(&path, &options);
                            let message = result
                                .as_ref()
                                .err()
                                .map(|error| format!("post-apply hooks/theme failed: {error}"));
                            set_theme_error_if_current(
                                &generation,
                                &worker_error,
                                job_generation,
                                message,
                            );
                            if let Err(error) = result {
                                tracing::warn!(
                                    "post-render hooks/theme failed for {path:?}: {error}"
                                );
                            }
                        }
                    }
                }
            });
        match spawned {
            Ok(_) => true,
            Err(error) => {
                *slot = Some(worker_receiver);
                tracing::warn!("could not start theme worker: {error}");
                false
            }
        }
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok()?.clone()
    }

    fn submit(&self, job: ThemeJob) {
        let _guard = self
            .submit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.ensure_worker() {
            tracing::warn!("theme worker unavailable; wallpaper remains applied");
            return;
        }
        if enqueue_latest(&self.sender, &self.receiver, job).is_err() {
            tracing::warn!("theme worker has stopped; wallpaper remains applied");
        }
    }
}

fn set_theme_error_if_current(
    generation: &std::sync::atomic::AtomicU64,
    last_error: &std::sync::Mutex<Option<String>>,
    job_generation: u64,
    error: Option<String>,
) {
    if let Ok(mut last_error) = last_error.lock()
        && generation.load(Ordering::Acquire) == job_generation
    {
        *last_error = error;
    }
}

async fn run_before_hooks(queue: &ThemeJobQueue, config: &WallrConfig) -> Result<(), String> {
    if config.hooks.before.is_empty() {
        return Ok(());
    }
    let (reply, result) = tokio::sync::oneshot::channel();
    queue.submit(ThemeJob::Before {
        hooks: config.hooks.before.clone(),
        error_hooks: config.hooks.error.clone(),
        reply,
    });
    result
        .await
        .map_err(|_| "before hook request was superseded".to_string())?
}

fn queue_after_hooks(
    queue: &ThemeJobQueue,
    generation: &std::sync::atomic::AtomicU64,
    config: WallrConfig,
    path: std::path::PathBuf,
    options: SetOptions,
) {
    let generation = {
        let _status = queue
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        generation.fetch_add(1, Ordering::AcqRel) + 1
    };
    queue.submit(ThemeJob::After {
        generation,
        config: Box::new(config),
        path,
        options,
    });
}

fn enqueue_latest<T>(
    sender: &crossbeam_channel::Sender<T>,
    receiver: &crossbeam_channel::Receiver<T>,
    mut value: T,
) -> Result<(), ()> {
    loop {
        match sender.try_send(value) {
            Ok(()) => return Ok(()),
            Err(crossbeam_channel::TrySendError::Full(returned)) => {
                value = returned;
                if receiver.try_recv().is_err() {
                    std::thread::yield_now();
                }
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return Err(()),
        }
    }
}

type RenderTask = Box<dyn FnOnce() + Send + 'static>;

enum RenderJob {
    Run(RenderTask),
    Stop,
}

struct RenderWorker {
    sender: crossbeam_channel::Sender<RenderJob>,
    receiver: crossbeam_channel::Receiver<RenderJob>,
    running: Arc<std::sync::Mutex<bool>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RenderWorker {
    fn new() -> Self {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        Self {
            sender,
            receiver,
            running: Arc::new(std::sync::Mutex::new(false)),
            thread: None,
        }
    }

    fn submit(&mut self, task: RenderTask) -> std::io::Result<()> {
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !*running {
            if self
                .thread
                .as_ref()
                .is_some_and(|thread| thread.is_finished())
                && let Some(thread) = self.thread.take()
            {
                let _ = thread.join();
            }
            let receiver = self.receiver.clone();
            let worker_running = self.running.clone();
            *running = true;
            self.thread = match std::thread::Builder::new()
                .name("wallr-render".into())
                .spawn(move || {
                    loop {
                        match receiver.recv_timeout(std::time::Duration::from_secs(10)) {
                            Ok(RenderJob::Run(task)) => {
                                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(task))
                                    .is_err()
                                {
                                    tracing::error!("output render worker task panicked");
                                }
                            }
                            Ok(RenderJob::Stop)
                            | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                                break;
                            }
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                let mut running = worker_running
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                if receiver.is_empty() {
                                    *running = false;
                                    return;
                                }
                            }
                        }
                    }
                    *worker_running
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = false;
                }) {
                Ok(thread) => Some(thread),
                Err(error) => {
                    *running = false;
                    return Err(error);
                }
            };
        }
        enqueue_latest(&self.sender, &self.receiver, RenderJob::Run(task)).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "render worker stopped")
        })
    }
}

impl Drop for RenderWorker {
    fn drop(&mut self) {
        let _ = enqueue_latest(&self.sender, &self.receiver, RenderJob::Stop);
        if let Some(thread) = self.thread.take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !thread.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            } else {
                tracing::warn!("output render worker did not stop within 2s; detaching it");
            }
        }
    }
}

/// everything the wayland callbacks share: protocol state, outputs, surfaces,
/// and the hotplug hook that connects them to the daemon's render states.
struct WaylandState {
    registry_state: RegistryState,
    output_state: OutputState,
    compositor_state: CompositorState,
    shm: Shm,
    outputs: std::collections::HashMap<u32, OutputInfo>,
    surfaces: Vec<(u32, LayerSurface)>,
    viewporter: Option<WpViewporter>,
    viewports: std::collections::HashMap<u32, WpViewport>,
    fractional_scale_manager: Option<WpFractionalScaleManagerV1>,
    fractional_scales: std::collections::HashMap<u32, WpFractionalScaleV1>,
    preferred_scales: std::collections::HashMap<u32, u32>,
    logical_sizes: std::collections::HashMap<u32, (u32, u32)>,
    output_lifecycles: std::collections::HashMap<u32, OutputLifecycle>,
    pending_restores: std::collections::HashSet<u32>,
    shm_reaper: std::sync::Arc<tokio::sync::Notify>,
    /// Layer shell protocol object for creating background surfaces.
    layer_shell: LayerShell,
    /// Compositor protocol object for creating input regions.
    compositor: wl_compositor::WlCompositor,
    /// Shared daemon context for hotplug: creates and destroys render states
    /// when outputs appear or disappear.
    hotplug: Option<DaemonHotplug>,
}

/// wrapper around a raw display/surface pointer that must cross into a
/// `spawn_blocking` task or an `Arc`-shared `RenderState`.
///
/// SAFETY: the daemon's `Connection` (display) is held for the process
/// lifetime, so the display pointer stays valid. each raw surface pointer is
/// paired with a cloned `wl_surface::WlSurface` proxy stored in the same
/// `RenderState`; that proxy keeps the protocol object alive. teardown bumps
/// the playback generation, stops playback, waits for the render lock, and
/// drops the layer surface only after no render task can still use the
/// pointer, so the pointer cannot dangle while a render task runs. the wrapper
/// is `Send` but intentionally not `Sync`: shared access must be serialized by
/// the surrounding `Mutex`/render lock.
struct SendDisplayPtr(*mut std::ffi::c_void);
unsafe impl Send for SendDisplayPtr {}

/// shared context for hotplug operations. stored in `WaylandState` so the
/// output callbacks can create/destroy render states without needing access
/// to the full `Daemon` state.
struct DaemonHotplug {
    renderer: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Renderer>>>>,
    config: crate::config::WallrConfig,
    effects_config: Arc<std::sync::RwLock<crate::config::ImageEffectsConfig>>,
    display_ptr: SendDisplayPtr,
    /// shared render-state map. protected by `tokio::sync::Mutex` so the ipc
    /// handler (async) and the wayland callbacks (sync, via `blocking_dispatch`)
    /// can both access it. the wayland thread never holds this across an await,
    /// so there is no risk of deadlocking the event loop.
    render_states: std::sync::Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<RenderState>>>,
        >,
    >,
}

impl ProvidesRegistryState for WaylandState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState,];
}

fn schedule_output_geometry_refresh(lifecycle: OutputLifecycle, width: u32, height: u32) {
    tokio::spawn(async move {
        if !lifecycle.active.load(Ordering::Acquire) || width == 0 || height == 0 {
            return;
        }
        let (path, scaling_mode, effect, was_paused) = {
            let mut state = lifecycle.render_state.lock().await;
            state.width = width;
            state.height = height;
            let path = state.last_wallpaper.clone();
            let scaling_mode = state.scaling_mode;
            let effect = state.current_effect.clone().unwrap_or_else(|| {
                crate::animation::Effect::Fade(crate::animation::FadeParams::default())
            });
            let was_paused =
                state.video_playback.is_paused() || state.gif_paused.load(Ordering::Acquire);
            state.last_wallpaper_source = None;
            if let Some(gpu) = state.gpu.as_ref()
                && let Ok(shared) = state.renderer.lock()
                && let Some(renderer) = shared.as_ref()
            {
                gpu.surface.configure(
                    &renderer.device,
                    &wgpu::SurfaceConfiguration {
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                        format: gpu.format,
                        width,
                        height,
                        present_mode: wgpu::PresentMode::Fifo,
                        alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                        view_formats: vec![],
                        color_space: wgpu::SurfaceColorSpace::default(),
                        desired_maximum_frame_latency: 1,
                    },
                );
            }
            (path, scaling_mode, effect, was_paused)
        };

        let Some(path) = path else { return };
        if let Err(error) =
            set_wallpaper_with_retry(&lifecycle.render_state, &path, &effect, 0, scaling_mode).await
        {
            tracing::warn!(
                "could not redraw {} after output geometry changed: {error}",
                lifecycle.name
            );
            return;
        }
        if was_paused && lifecycle.active.load(Ordering::Acquire) {
            let state = lifecycle.render_state.lock().await;
            state.video_playback.pause();
            state.gif_paused.store(true, Ordering::Release);
        }
    });
}

// required boilerplate: we bind the compositor global, so we must implement its
// handler. surface scale and transform changes can happen without an output
// mode event, so refresh the active wallpaper after applying their pending state.
impl CompositorHandler for WaylandState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let Some(output_id) = self
            .surfaces
            .iter()
            .find_map(|(id, layer)| (layer.wl_surface().id() == surface.id()).then_some(*id))
        else {
            return;
        };
        let Some(output) = self.outputs.get_mut(&output_id) else {
            return;
        };
        let new_factor = new_factor.max(1);
        if self.fractional_scales.contains_key(&output_id) {
            output.scale_factor = new_factor;
            return;
        }
        if output.scale_factor == new_factor {
            return;
        }
        output.scale_factor = new_factor;
        surface.set_buffer_scale(if self.viewports.contains_key(&output_id) {
            1
        } else {
            new_factor
        });
        if let Some(viewport) = self.viewports.get(&output_id) {
            viewport.set_destination(
                (output.width / new_factor as u32).max(1) as i32,
                (output.height / new_factor as u32).max(1) as i32,
            );
        }
        if let Some(lifecycle) = self.output_lifecycles.get(&output_id).cloned() {
            schedule_output_geometry_refresh(lifecycle, output.width, output.height);
        }
    }
    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_transform: wl_output::Transform,
    ) {
        let Some(output_id) = self
            .surfaces
            .iter()
            .find_map(|(id, layer)| (layer.wl_surface().id() == surface.id()).then_some(*id))
        else {
            return;
        };
        let Some(output) = self.outputs.get_mut(&output_id) else {
            return;
        };
        if output.transform == new_transform {
            return;
        }
        if transform_swaps_dimensions(output.transform) != transform_swaps_dimensions(new_transform)
        {
            std::mem::swap(&mut output.width, &mut output.height);
        }
        output.transform = new_transform;
        surface.set_buffer_transform(new_transform);
        if let Some(viewport) = self.viewports.get(&output_id) {
            let scale = output.scale_factor.max(1) as u32;
            viewport.set_destination(
                (output.width / scale).max(1) as i32,
                (output.height / scale).max(1) as i32,
            );
        }
        if let Some(lifecycle) = self.output_lifecycles.get(&output_id).cloned() {
            schedule_output_geometry_refresh(lifecycle, output.width, output.height);
        }
    }
    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }
    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

// same story for the region, viewporter and viewport protocols: implemented
// because they're bound, events ignored.
impl wayland_client::Dispatch<wayland_client::protocol::wl_region::WlRegion, ()> for WaylandState {
    fn event(
        _state: &mut WaylandState,
        _region: &wayland_client::protocol::wl_region::WlRegion,
        _event: wayland_client::protocol::wl_region::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<WaylandState>,
    ) {
    }
}

impl Dispatch<WpViewporter, ()> for WaylandState {
    fn event(
        _state: &mut WaylandState,
        _proxy: &WpViewporter,
        _event: wp_viewporter::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<WaylandState>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for WaylandState {
    fn event(
        _state: &mut WaylandState,
        _proxy: &WpViewport,
        _event: wp_viewport::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<WaylandState>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut WaylandState,
        _proxy: &WpFractionalScaleManagerV1,
        _event: wp_fractional_scale_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<WaylandState>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for WaylandState {
    fn event(
        state: &mut WaylandState,
        proxy: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<WaylandState>,
    ) {
        let scale = match event {
            wp_fractional_scale_v1::Event::PreferredScale { scale } => scale,
            _ => return,
        };
        if scale == 0 {
            tracing::warn!("compositor sent an invalid fractional scale of zero");
            return;
        }
        let Some(output_id) = state
            .fractional_scales
            .iter()
            .find_map(|(id, scale_proxy)| (scale_proxy.id() == proxy.id()).then_some(*id))
        else {
            return;
        };
        if state.preferred_scales.get(&output_id) == Some(&scale) {
            return;
        }
        state.preferred_scales.insert(output_id, scale);
        let Some(logical_size) = state.logical_sizes.get(&output_id).copied() else {
            return;
        };
        let (width, height) = fractional_buffer_dimensions(logical_size, scale);
        let lifecycle = if let Some(output) = state.outputs.get_mut(&output_id) {
            if (output.width, output.height) == (width, height) {
                None
            } else {
                output.width = width;
                output.height = height;
                state.output_lifecycles.get(&output_id).cloned()
            }
        } else {
            None
        };
        if let Some(lifecycle) = lifecycle {
            schedule_output_geometry_refresh(lifecycle, width, height);
        }
    }
}

/// logical size to hand to wp_viewport. the compositor is allowed to send a
/// configure with only one dimension (or none) non-zero, so a missing one is
/// derived from the physical size's aspect ratio. none means "no usable
/// size yet" - the caller waits for another configure.
fn viewport_destination(configured: (u32, u32), physical: (u32, u32)) -> Option<(i32, i32)> {
    let (width, height) = configured;
    let (physical_width, physical_height) = physical;
    match (width, height) {
        (0, 0) => None,
        (0, height) if physical_height > 0 => {
            let width = (u64::from(height) * u64::from(physical_width)
                + u64::from(physical_height) / 2)
                / u64::from(physical_height);
            Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?))
        }
        (width, 0) if physical_width > 0 => {
            let height = (u64::from(width) * u64::from(physical_height)
                + u64::from(physical_width) / 2)
                / u64::from(physical_width);
            Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?))
        }
        (width, height) => Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?)),
    }
}

impl LayerShellHandler for WaylandState {
    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // SCTK acknowledges the configure. wgpu owns subsequent buffer commits,
        // which must not race with a bufferless commit when explicit sync is active.
        let output_id = self.surfaces.iter().find_map(|(output_id, surface)| {
            (surface.wl_surface().id() == layer.wl_surface().id()).then_some(*output_id)
        });
        let Some(output_id) = output_id else {
            return;
        };
        let destination = self.outputs.get(&output_id).and_then(|output| {
            viewport_destination(configure.new_size, (output.width, output.height))
        });
        if let Some(viewport) = self.viewports.get(&output_id) {
            let Some((logical_width, logical_height)) = destination else {
                tracing::warn!(
                    "Output {output_id} configure omitted both dimensions; waiting for a usable size"
                );
                return;
            };
            viewport.set_destination(logical_width, logical_height);
            tracing::debug!(
                "Configured viewport destination for output {output_id}: {logical_width}x{logical_height}"
            );
            self.logical_sizes
                .insert(output_id, (logical_width as u32, logical_height as u32));
            if let Some(scale) = self.preferred_scales.get(&output_id).copied() {
                let (width, height) = fractional_buffer_dimensions(
                    (logical_width as u32, logical_height as u32),
                    scale,
                );
                let lifecycle = if let Some(output) = self.outputs.get_mut(&output_id) {
                    if (output.width, output.height) != (width, height) {
                        output.width = width;
                        output.height = height;
                        self.output_lifecycles.get(&output_id).cloned()
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(lifecycle) = lifecycle {
                    schedule_output_geometry_refresh(lifecycle, width, height);
                }
            }
        }
        if !self.pending_restores.remove(&output_id) {
            return;
        }
        let Some(lifecycle) = self.output_lifecycles.get(&output_id).cloned() else {
            return;
        };
        let Some(render_states) = self
            .hotplug
            .as_ref()
            .map(|hotplug| hotplug.render_states.clone())
        else {
            return;
        };

        let wallpaper_config = self
            .hotplug
            .as_ref()
            .map(|hotplug| hotplug.config.wallpaper.clone())
            .unwrap_or_default();
        tokio::spawn(async move {
            if !lifecycle.active.load(Ordering::SeqCst) {
                return;
            }
            restore_cached_wallpaper(&lifecycle.name, &lifecycle.render_state, &wallpaper_config)
                .await;

            let mut states = render_states.lock().await;
            if lifecycle.active.load(Ordering::SeqCst) {
                states.insert(lifecycle.name.clone(), lifecycle.render_state);
                tracing::info!("Output configured: {}", lifecycle.name);
            }
        });
    }

    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {}
}

impl ShmHandler for WaylandState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl OutputHandler for WaylandState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let id = output.id().protocol_id();
        tracing::info!("Output detected: protocol_id={id}");

        let mut info = OutputInfo {
            name: format!("output-{id}"),
            width: 1920,
            height: 1080,
            scale_factor: 1,
            transform: wl_output::Transform::Normal,
            wl_output: output,
        };

        // Resolve the compositor-provided name (e.g. "DP-1", "HDMI-A-1").
        // Falls back to the description, then make+model, then "output-{id}"
        // so a monitor always has *some* stable name to target.
        if let Some(info_data) = self.output_state.info(&info.wl_output) {
            if let Some(mode) = info_data.modes.iter().find(|m| m.current) {
                (info.width, info.height) = transformed_output_dimensions(
                    mode.dimensions.0 as u32,
                    mode.dimensions.1 as u32,
                    info_data.transform,
                );
            }
            info.scale_factor = info_data.scale_factor;
            info.transform = info_data.transform;
            let resolved = info_data
                .name
                .as_deref()
                .filter(|n| !n.is_empty())
                .or(info_data.description.as_deref().filter(|n| !n.is_empty()));
            if let Some(real_name) = resolved {
                info.name = real_name.to_string();
            } else if !info_data.make.is_empty() || !info_data.model.is_empty() {
                let fallback = format!("{} {}", info_data.make, info_data.model)
                    .trim()
                    .to_string();
                if !fallback.is_empty() {
                    info.name = fallback;
                }
            }
        }

        let existing_names: Vec<String> = self
            .outputs
            .values()
            .map(|existing| existing.name.clone())
            .collect();
        info.name = unique_output_name(&info.name, id, &existing_names);

        self.outputs.insert(id, info.clone());

        // Create a render state for the new output.
        // Extract values from hotplug before passing &mut self to avoid
        // borrow checker conflicts (hotplug is inside self).
        if self.hotplug.is_some() {
            let name = info.name.clone();
            let renderer = self.hotplug.as_ref().unwrap().renderer.clone();
            let display_ptr = self.hotplug.as_ref().unwrap().display_ptr.0;
            let hotplug = self.hotplug.as_ref().unwrap();
            let config = hotplug.config.clone();
            let effects_config = hotplug.effects_config.clone();
            match create_render_state_for_output_sync(
                &renderer,
                display_ptr,
                self,
                _qh,
                &info,
                &config,
                effects_config,
            ) {
                Ok(rs) => {
                    let rs = std::sync::Arc::new(tokio::sync::Mutex::new(rs));
                    self.output_lifecycles.insert(
                        id,
                        OutputLifecycle {
                            name,
                            render_state: rs,
                            active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                        },
                    );
                    self.pending_restores.insert(id);
                }
                Err(e) => {
                    tracing::error!("Hotplug: failed to create render state for {name}: {e}");
                }
            }
        }
    }
    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let id = output.id().protocol_id();
        let other_names: Vec<String> = self
            .outputs
            .iter()
            .filter(|(other_id, _)| **other_id != id)
            .map(|(_, info)| info.name.clone())
            .collect();
        if let Some(info) = self.outputs.get_mut(&id) {
            let old_name = info.name.clone();
            let (mut new_width, mut new_height) = if transform_swaps_dimensions(info.transform) {
                (info.height, info.width)
            } else {
                (info.width, info.height)
            };
            let mut new_scale = info.scale_factor;
            let mut new_transform = info.transform;

            if let Some(mode) = self
                .output_state
                .info(&output)
                .and_then(|i| i.modes.iter().find(|m| m.current).cloned())
            {
                new_width = mode.dimensions.0 as u32;
                new_height = mode.dimensions.1 as u32;
            }
            if let Some(info_data) = self.output_state.info(&output) {
                new_scale = info_data.scale_factor;
                new_transform = info_data.transform;
                let resolved = info_data
                    .name
                    .as_deref()
                    .filter(|n| !n.is_empty())
                    .or(info_data.description.as_deref().filter(|n| !n.is_empty()));
                if let Some(real_name) = resolved {
                    if real_name != info.name {
                        tracing::info!(
                            "Output {id}: resolved name '{}' -> '{}'",
                            info.name,
                            real_name
                        );
                        info.name = real_name.to_string();
                    }
                } else if info.name.starts_with("output-")
                    && (!info_data.make.is_empty() || !info_data.model.is_empty())
                {
                    let fallback = format!("{} {}", info_data.make, info_data.model)
                        .trim()
                        .to_string();
                    if !fallback.is_empty() {
                        tracing::info!(
                            "Output {id}: fallback name '{}' -> '{}'",
                            info.name,
                            fallback
                        );
                        info.name = fallback;
                    }
                }
            }

            (new_width, new_height) =
                transformed_output_dimensions(new_width, new_height, new_transform);

            info.name = unique_output_name(&info.name, id, &other_names);
            let renamed = info.name != old_name;
            let lifecycle_active = self
                .output_lifecycles
                .get(&id)
                .map(|lifecycle| lifecycle.active.clone());
            if renamed {
                if let Some(lifecycle) = self.output_lifecycles.get_mut(&id) {
                    lifecycle.name = info.name.clone();
                }
                tracing::info!("Output {id}: rekeying '{old_name}' as '{}'", info.name);
            }

            let changed = new_width != info.width
                || new_height != info.height
                || new_scale != info.scale_factor
                || new_transform != info.transform;

            info.width = new_width;
            info.height = new_height;
            info.scale_factor = new_scale;
            info.transform = new_transform;

            // reconfigure the wgpu surface when dimensions or scale change.
            if changed || renamed {
                let name = info.name.clone();
                if let Some(ref hotplug) = self.hotplug {
                    let render_states = hotplug.render_states.clone();
                    tokio::spawn(async move {
                        if renamed {
                            let mut states = render_states.lock().await;
                            if lifecycle_active
                                .as_ref()
                                .is_some_and(|active| !active.load(Ordering::Acquire))
                            {
                                return;
                            }
                            if let Some(state) = states.remove(&old_name) {
                                states.insert(name.clone(), state);
                            }
                        }
                        let rs = render_states.lock().await.get(&name).cloned();
                        if let Some(rs) = rs {
                            let mut lock = rs.lock().await;
                            if changed {
                                lock.width = new_width;
                                lock.height = new_height;
                            }
                            if changed && let Some(gpu) = lock.gpu.as_ref() {
                                if let Ok(shared) = lock.renderer.lock()
                                    && let Some(renderer) = shared.as_ref()
                                {
                                    gpu.surface.configure(
                                        &renderer.device,
                                        &wgpu::SurfaceConfiguration {
                                            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                                            format: gpu.format,
                                            width: new_width,
                                            height: new_height,
                                            present_mode: wgpu::PresentMode::Fifo,
                                            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                                            view_formats: vec![],
                                            color_space: wgpu::SurfaceColorSpace::default(),
                                            desired_maximum_frame_latency: 1,
                                        },
                                    );
                                }
                                tracing::info!(
                                    "Hotplug: reconfigured {name} to {new_width}x{new_height}"
                                );
                            }
                            let redraw = if changed && !lock.blanked {
                                lock.last_wallpaper.clone().zip(lock.current_effect.clone())
                            } else {
                                None
                            };
                            if redraw.is_some() {
                                lock.last_wallpaper_source = None;
                            }
                            let scaling_mode = lock.scaling_mode;
                            drop(lock);
                            if let Some((path, effect)) = redraw
                                && let Err(error) =
                                    set_wallpaper_with_retry(&rs, &path, &effect, 0, scaling_mode)
                                        .await
                            {
                                tracing::warn!(
                                    "failed to redraw {name} after output resize: {error}"
                                );
                            }
                        }
                    });
                }
            }
        }
    }
    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let id = output.id().protocol_id();
        if let Some(info) = self.outputs.remove(&id) {
            tracing::info!("Output disconnected: {} (protocol_id={})", info.name, id);
            self.pending_restores.remove(&id);
            let viewport = self.viewports.remove(&id);
            let fractional_scale = self.fractional_scales.remove(&id);
            self.preferred_scales.remove(&id);
            self.logical_sizes.remove(&id);
            let layer_surface = self
                .surfaces
                .iter()
                .position(|(pid, _)| *pid == id)
                .map(|position| self.surfaces.swap_remove(position).1);
            let lifecycle = self.output_lifecycles.remove(&id);
            if let Some(lifecycle) = &lifecycle {
                // mark inactive first: restore/cleanup tasks check this flag
                // and give up instead of resurrecting the dead output.
                lifecycle.active.store(false, Ordering::SeqCst);
            }
            if let Some(fractional_scale) = fractional_scale {
                fractional_scale.destroy();
            }
            // remove the render state from the shared map and stop playback.
            if let (Some(hotplug), Some(lifecycle)) = (&self.hotplug, lifecycle) {
                let render_states = hotplug.render_states.clone();
                tokio::spawn(async move {
                    let mut states = render_states.lock().await;
                    if states
                        .get(&lifecycle.name)
                        .is_some_and(|state| Arc::ptr_eq(state, &lifecycle.render_state))
                    {
                        states.remove(&lifecycle.name);
                    }
                    drop(states);

                    let state = lifecycle.render_state.lock().await;
                    // bump generation + wake the pacer so any live player
                    // exits before we touch its resources.
                    state.playback_gen.fetch_add(1, Ordering::SeqCst);
                    state.pacer.notify();
                    state.video_playback.stop();
                    let render_lock = state.render_lock.clone();
                    drop(state);

                    // wait out an in-flight render before dropping the layer
                    // surface the render task may still be drawing into.
                    let _ = tokio::task::spawn_blocking(move || {
                        drop(
                            render_lock
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner()),
                        );
                    })
                    .await;
                    if let Some(viewport) = viewport {
                        viewport.destroy();
                    }
                    drop(layer_surface);
                    tracing::info!("Hotplug: cleaned up render state for {}", lifecycle.name);
                });
            } else {
                if let Some(viewport) = viewport {
                    viewport.destroy();
                }
                drop(layer_surface);
            }
        }
    }
}

delegate_registry!(WaylandState);

smithay_client_toolkit::delegate_dispatch2!(WaylandState);

