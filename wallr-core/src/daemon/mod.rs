//! the wallpaper daemon: wayland surfaces per output, gpu rendering, ipc
//! command handling and the shm fast path for static wallpapers.

use crate::config::WallrConfig;
use crate::ipc::{IpcCommand, IpcResponse, IpcSocket, remove_socket_if_owned};
use crate::renderer::Renderer;
use crate::wallpaper::{SetOptions, WallpaperEngine};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;

use raw_window_handle::{
    DisplayHandle, HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
    WaylandDisplayHandle, WaylandWindowHandle, WindowHandle,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::WaylandSurface,
    shell::wlr_layer::{
        Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
        LayerSurfaceConfigure,
    },
    shm::slot::{Buffer as ShmBuffer, SlotPool},
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_compositor, wl_output, wl_surface},
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::{self, WpViewporter},
};
/// everything that can stop the daemon from starting or serving.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("daemon already running: {0}")]
    AlreadyRunning(String),
    #[error("failed to start daemon: {0}")]
    StartError(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC error: {0}")]
    Ipc(#[from] crate::ipc::IpcError),
    #[error("Config error: {0}")]
    Config(#[from] crate::config::ConfigError),
    #[error("Wallpaper error: {0}")]
    Wallpaper(#[from] crate::wallpaper::WallpaperError),
}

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
    submit_lock: Arc<std::sync::Mutex<()>>,
    last_error: Arc<std::sync::Mutex<Option<String>>>,
}

impl ThemeJobQueue {
    fn start(generation: Arc<std::sync::atomic::AtomicU64>) -> std::io::Result<Self> {
        let (sender, receiver) = crossbeam_channel::bounded::<ThemeJob>(1);
        let worker_receiver = receiver.clone();
        let last_error = Arc::new(std::sync::Mutex::new(None));
        let worker_error = last_error.clone();
        std::thread::Builder::new()
            .name("wallr-theme".into())
            .spawn(move || {
                while let Ok(job) = worker_receiver.recv() {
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
            })?;
        Ok(Self {
            sender,
            receiver,
            submit_lock: Arc::new(std::sync::Mutex::new(())),
            last_error,
        })
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok()?.clone()
    }

    fn submit(&self, job: ThemeJob) {
        let _guard = self
            .submit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
    if generation.load(Ordering::Acquire) == job_generation
        && let Ok(mut last_error) = last_error.lock()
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
    let generation = generation.fetch_add(1, Ordering::AcqRel) + 1;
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

#[cfg(test)]
mod viewport_tests {
    use super::{
        LivePacer, RenderWorker, VideoPresentAction, WallpaperSettings, advance_gif_slots,
        clamp_max_fps, clamp_preload_frames, configured_wallpaper_path, crop_fill_to_output,
        enqueue_latest, fractional_buffer_dimensions, is_transient_wallpaper_error,
        is_unsupported_animated_format, is_usable_wallpaper_file, next_gif_frame_boundary,
        persist_wallpaper_at, read_wallpaper_settings, read_wallpaper_state, safe_state_component,
        set_theme_error_if_current, sort_named_targets, transformed_output_dimensions,
        transition_frame_complete, unique_output_name, validate_live_config, video_present_action,
        video_restart_backoff, video_stall_timeout, viewport_destination, wallpaper_source_id,
        write_wallpaper_settings, write_wallpaper_state,
    };
    use crate::renderer::FrameStatus;

    #[test]
    fn live_pacer_does_not_lose_notify_before_wait() {
        let pacer = LivePacer::new();
        let revision = pacer.revision();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        pacer.notify();

        let started = std::time::Instant::now();
        pacer.wait_until_after(revision, deadline);

        assert!(started.elapsed() < std::time::Duration::from_millis(100));
    }

    #[test]
    fn transition_waits_for_presented_final_frame() {
        assert!(!transition_frame_complete(1.0, FrameStatus::TimedOut));
        assert!(!transition_frame_complete(1.0, FrameStatus::Lost));
        assert!(transition_frame_complete(1.0, FrameStatus::Presented));
        assert!(!transition_frame_complete(0.99, FrameStatus::Presented));
    }

    #[test]
    fn duplicate_output_names_get_unique_stable_keys() {
        let existing = vec!["Acme Panel".to_string(), "Acme Panel-8".to_string()];
        assert_eq!(
            unique_output_name("Acme Panel", 8, &existing),
            "Acme Panel-8-2"
        );
        assert_eq!(
            unique_output_name("Different Panel", 9, &existing),
            "Different Panel"
        );
    }

    #[test]
    fn monitor_wallpaper_overrides_global_default() {
        let config = crate::config::WallpaperConfig {
            default: Some("/wallpapers/default.png".into()),
            monitors: vec![crate::config::MonitorConfig {
                name: "DP-2".into(),
                file: Some("/wallpapers/monitor.png".into()),
            }],
            ..Default::default()
        };
        assert_eq!(
            configured_wallpaper_path(&config, "DP-2"),
            Some(std::path::PathBuf::from("/wallpapers/monitor.png"))
        );
        assert_eq!(
            configured_wallpaper_path(&config, "DP-1"),
            Some(std::path::PathBuf::from("/wallpapers/default.png"))
        );
    }

    #[test]
    fn unsafe_monitor_names_cannot_escape_state_directories() {
        assert_eq!(safe_state_component("DP-1"), "DP-1");
        assert_eq!(safe_state_component("../outside"), "2e2e2f6f757473696465");
        assert_ne!(safe_state_component("."), ".");
    }

    #[test]
    fn wallpaper_scaling_and_fps_settings_round_trip() {
        let directory = std::env::temp_dir().join(format!(
            "wallr-settings-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        write_wallpaper_settings(
            &directory,
            "DP-1",
            WallpaperSettings {
                scaling_mode: 3,
                max_fps: Some(24),
            },
        )
        .unwrap();
        let settings = read_wallpaper_settings(&directory, "DP-1").unwrap();
        assert_eq!(settings.scaling_mode, 3);
        assert_eq!(settings.max_fps, Some(24));

        write_wallpaper_settings(
            &directory,
            "DP-2",
            WallpaperSettings {
                scaling_mode: 1,
                max_fps: None,
            },
        )
        .unwrap();
        assert_eq!(
            read_wallpaper_settings(&directory, "DP-2").unwrap().max_fps,
            None
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn theme_queue_keeps_only_the_newest_pending_job() {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        sender.try_send(1).unwrap();
        enqueue_latest(&sender, &receiver, 2).unwrap();
        assert_eq!(receiver.try_recv().unwrap(), 2);
    }

    #[test]
    fn render_worker_keeps_only_the_latest_pending_request() {
        let mut worker = RenderWorker::new();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        worker
            .submit(Box::new(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            }))
            .unwrap();
        started_rx.recv().unwrap();
        worker
            .submit(Box::new({
                let result_tx = result_tx.clone();
                move || {
                    let _ = result_tx.send(1);
                }
            }))
            .unwrap();
        worker
            .submit(Box::new(move || {
                let _ = result_tx.send(2);
            }))
            .unwrap();
        release_tx.send(()).unwrap();

        assert_eq!(
            result_rx.recv_timeout(std::time::Duration::from_secs(1)),
            Ok(2)
        );
        assert!(result_rx.try_recv().is_err());
    }

    #[test]
    fn output_transform_swaps_dimensions_for_quarter_turns() {
        use wayland_client::protocol::wl_output::Transform;
        for transform in [
            Transform::_90,
            Transform::_270,
            Transform::Flipped90,
            Transform::Flipped270,
        ] {
            assert_eq!(
                transformed_output_dimensions(1920, 1080, transform),
                (1080, 1920)
            );
        }
        assert_eq!(
            transformed_output_dimensions(1920, 1080, Transform::Normal),
            (1920, 1080)
        );
    }

    #[test]
    fn fractional_scale_rounds_buffer_dimensions_to_nearest_pixel() {
        assert_eq!(
            fractional_buffer_dimensions((1920, 1080), 120),
            (1920, 1080)
        );
        assert_eq!(
            fractional_buffer_dimensions((1920, 1080), 150),
            (2400, 1350)
        );
        assert_eq!(fractional_buffer_dimensions((1, 1), 180), (2, 2));
        assert_eq!(fractional_buffer_dimensions((0, 0), 120), (1, 1));
    }

    #[test]
    fn video_watchdog_uses_frame_rate_aware_timeout_and_bounded_backoff() {
        assert_eq!(video_stall_timeout(None), std::time::Duration::from_secs(5));
        assert_eq!(
            video_stall_timeout(Some(0.5)),
            std::time::Duration::from_secs(8)
        );
        assert_eq!(
            video_stall_timeout(Some(0.01)),
            std::time::Duration::from_secs(60)
        );
        assert_eq!(video_restart_backoff(0), std::time::Duration::from_secs(1));
        assert_eq!(video_restart_backoff(1), std::time::Duration::from_secs(2));
        assert_eq!(video_restart_backoff(2), std::time::Duration::from_secs(4));
        assert_eq!(video_restart_backoff(3), std::time::Duration::from_secs(4));
    }

    #[test]
    fn theme_status_ignores_stale_jobs_and_clears_after_current_success() {
        let generation = std::sync::atomic::AtomicU64::new(5);
        let last_error = std::sync::Mutex::new(None);

        set_theme_error_if_current(&generation, &last_error, 4, Some("stale".into()));
        assert_eq!(*last_error.lock().unwrap(), None);

        set_theme_error_if_current(&generation, &last_error, 5, Some("hook failed".into()));
        assert_eq!(*last_error.lock().unwrap(), Some("hook failed".into()));

        set_theme_error_if_current(&generation, &last_error, 5, None);
        assert_eq!(*last_error.lock().unwrap(), None);
    }

    #[test]
    fn apng_is_rejected_instead_of_being_shown_as_a_static_frame() {
        assert!(is_unsupported_animated_format(std::path::Path::new(
            "wallpaper.apng"
        )));
        assert!(is_unsupported_animated_format(std::path::Path::new(
            "wallpaper.APNG"
        )));
        assert!(!is_unsupported_animated_format(std::path::Path::new(
            "wallpaper.gif"
        )));
    }

    #[test]
    fn crops_cover_scaled_static_image_to_output_dimensions() {
        let mut source = image::RgbaImage::new(4, 2);
        for (x, _, pixel) in source.enumerate_pixels_mut() {
            *pixel = image::Rgba([x as u8, 0, 0, 255]);
        }

        let cropped = crop_fill_to_output(&source, 2, 2).expect("cover image can be cropped");
        assert_eq!(cropped.dimensions(), (2, 2));
        assert_eq!(cropped.get_pixel(0, 0).0, [1, 0, 0, 255]);
        assert_eq!(cropped.get_pixel(1, 1).0, [2, 0, 0, 255]);
    }

    #[test]
    fn refuses_fill_crop_when_scaled_image_does_not_cover_output() {
        let source = image::RgbaImage::new(2, 2);
        assert!(crop_fill_to_output(&source, 3, 2).is_none());
        assert!(crop_fill_to_output(&source, 2, 0).is_none());
    }

    #[test]
    fn gif_slots_never_flip_to_an_unuploaded_frame() {
        // Warm path: idle texture already holds the target frame.
        let advanced = advance_gif_slots(0, 0, 1, 1, true);
        assert_eq!((advanced.0, advanced.1, advanced.3), (1, 1, true));

        // Upload failure: keep presenting the old frame, retry later.
        let retry = advance_gif_slots(0, 0, 2, 1, false);
        assert_eq!((retry.0, retry.1, retry.3), (0, 0, false));

        // Retry succeeds once the decoder catches up.
        let retried = advance_gif_slots(0, 0, 2, 1, true);
        assert_eq!((retried.0, retried.1, retried.3), (1, 1, true));

        // Same-frame repeats keep the current texture.
        let same = advance_gif_slots(1, 1, 2, 1, true);
        assert_eq!((same.0, same.1, same.3), (1, 1, true));

        // Skip-ahead jump after a busy present still lands on the newest
        // frame, never on a stale texture.
        let jump = advance_gif_slots(1, 1, 2, 4, true);
        assert_eq!((jump.0, jump.1, jump.3), (0, 4, true));
    }

    #[test]
    fn gif_frame_boundary_keeps_large_loop_counts() {
        let elapsed = std::time::Duration::from_secs(5_000_000_000);
        let total = std::time::Duration::from_secs(1);
        let frame_start = std::time::Duration::from_millis(500);
        assert_eq!(
            next_gif_frame_boundary(elapsed, total, frame_start),
            elapsed + frame_start
        );
    }

    #[test]
    fn preserves_complete_configure_size() {
        assert_eq!(
            viewport_destination((3072, 1728), (3840, 2160)),
            Some((3072, 1728))
        );
    }

    #[test]
    fn derives_missing_dimension_from_physical_aspect_ratio() {
        assert_eq!(
            viewport_destination((0, 1728), (3840, 2160)),
            Some((3072, 1728))
        );
        assert_eq!(
            viewport_destination((3072, 0), (3840, 2160)),
            Some((3072, 1728))
        );
        assert_eq!(viewport_destination((0, 0), (3840, 2160)), None);
    }

    #[test]
    fn retries_recoverable_video_surface_failures() {
        assert_eq!(
            video_present_action(FrameStatus::TimedOut),
            VideoPresentAction::Retry
        );
        assert_eq!(
            video_present_action(FrameStatus::Outdated),
            VideoPresentAction::Reconfigure
        );
        assert_eq!(
            video_present_action(FrameStatus::Lost),
            VideoPresentAction::Reconfigure
        );
    }

    #[test]
    fn rotates_wallpaper_state_only_after_successful_persistence() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let first = temporary.path().join("first.jpg");
        let second = temporary.path().join("second.jpg");
        std::fs::write(&first, b"first").expect("first wallpaper");
        std::fs::write(&second, b"second").expect("second wallpaper");

        persist_wallpaper_at(temporary.path(), "DP-1", &first).expect("persist first");
        assert_eq!(
            read_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1"),
            Some(first.clone())
        );
        assert_eq!(
            read_wallpaper_state(temporary.path(), "previous_wallpaper", "DP-1"),
            None
        );

        persist_wallpaper_at(temporary.path(), "DP-1", &second).expect("persist second");
        assert_eq!(
            read_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1"),
            Some(second)
        );
        assert_eq!(
            read_wallpaper_state(temporary.path(), "previous_wallpaper", "DP-1"),
            Some(first)
        );

        let missing = temporary.path().join("missing.jpg");
        write_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1", &missing)
            .expect("persist missing path for restore test");
        assert_eq!(
            read_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1"),
            Some(missing)
        );
    }

    #[test]
    fn wallpaper_state_preserves_non_utf8_and_whitespace() {
        use std::os::unix::ffi::OsStringExt;

        let temporary = tempfile::tempdir().expect("temporary directory");
        let wallpaper = std::path::PathBuf::from(std::ffi::OsString::from_vec(
            b" /tmp/wallpaper-\xff.jpg ".to_vec(),
        ));

        write_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1", &wallpaper)
            .expect("persist wallpaper path");

        assert_eq!(
            read_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1"),
            Some(wallpaper)
        );
    }

    #[test]
    fn retries_only_explicitly_transient_errors() {
        let timed_out = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "temporary timeout",
        ));
        let missing = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing wallpaper",
        ));
        let recoverable_video = anyhow::Error::new(crate::video::VideoError::QueueFull);

        assert!(is_transient_wallpaper_error(&timed_out));
        assert!(is_transient_wallpaper_error(&recoverable_video));
        assert!(!is_transient_wallpaper_error(&missing));
        assert!(!is_transient_wallpaper_error(&anyhow::anyhow!(
            "invalid dimensions"
        )));
    }

    #[test]
    fn live_video_params_stay_bounded() {
        assert_eq!(clamp_preload_frames(0), 1);
        assert_eq!(clamp_preload_frames(2), 2);
        assert_eq!(clamp_preload_frames(100), 3);
        assert_eq!(clamp_max_fps(None), None);
        assert_eq!(clamp_max_fps(Some(0)), None);
        assert_eq!(clamp_max_fps(Some(60)), Some(60));
        assert_eq!(clamp_max_fps(Some(10_000)), Some(240));
    }

    #[test]
    fn watcher_requires_non_empty_files() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let empty = temporary.path().join("empty.jpg");
        let filled = temporary.path().join("filled.jpg");
        std::fs::write(&empty, b"").expect("empty file");
        std::fs::write(&filled, b"data").expect("filled file");
        assert!(!is_usable_wallpaper_file(&empty));
        assert!(is_usable_wallpaper_file(&filled));
        assert!(!is_usable_wallpaper_file(
            &temporary.path().join("missing.jpg")
        ));
    }

    #[test]
    fn wallpaper_source_id_detects_replaced_contents() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let path = temporary.path().join("wall.jpg");
        std::fs::write(&path, b"first").expect("write first");
        let first = wallpaper_source_id(&path).expect("source id");
        // Replacing contents changes identity, even at the same path.
        std::fs::write(&path, b"second").expect("write second");
        let second = wallpaper_source_id(&path).expect("source id");
        assert_ne!(first, second);
    }

    #[test]
    fn wallpaper_source_id_is_stable_for_unchanged_file() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let path = temporary.path().join("wall.jpg");
        std::fs::write(&path, b"same").expect("write");
        let first = wallpaper_source_id(&path).expect("source id");
        let second = wallpaper_source_id(&path).expect("source id");
        assert_eq!(first, second);
    }

    #[test]
    fn named_targets_are_sorted_for_deterministic_monitor_selection() {
        let mut targets = vec![("zeta".to_string(), 0), ("alpha".to_string(), 0)];
        sort_named_targets(&mut targets);
        let names: Vec<&str> = targets.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "zeta"]);
    }

    #[test]
    fn reload_rejects_absurd_live_values() {
        let mut cfg = crate::config::WallrConfig::default();
        assert!(validate_live_config(&cfg).is_ok());
        cfg.video.preload_frames = 1000;
        assert!(validate_live_config(&cfg).is_err());
        cfg.video.preload_frames = 2;
        cfg.daemon.max_fps = Some(0);
        assert!(validate_live_config(&cfg).is_ok());
        cfg.daemon.max_fps = Some(crate::ipc::MAX_VIDEO_FPS + 1);
        assert!(validate_live_config(&cfg).is_err());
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
        let commit = self.commit_wallpaper(path, scaling_mode)?;
        self.gpu_surface_used = true;
        self.scaling_mode = scaling_mode;
        self.current_effect = Some(effect.clone());
        self.current_image_effects = Some(self.image_effects_snapshot());
        self.spawn_transition(commit, effect, duration_ms);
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
                pacer.wait_until(std::time::Instant::now() + std::time::Duration::from_millis(100));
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
            let wait = if decoder_state == Some(crate::video::DecoderState::Failed) {
                restart_after.saturating_duration_since(std::time::Instant::now())
            } else {
                video_playback
                    .time_until_next_frame_in_generation(commit.generation)
                    .unwrap_or(std::time::Duration::from_millis(2))
            };
            if playback_gen.load(Ordering::SeqCst) != commit.generation {
                return;
            }
            pacer.wait_until(std::time::Instant::now() + wait);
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

/// resolves target render states from an optional monitor name.
/// returns all states when `monitor` is none, or the specific named state.
/// returns an empty vec for unknown monitor names (letting callers return
/// an error).
async fn resolve_targets(
    render_states: &std::collections::HashMap<
        String,
        std::sync::Arc<tokio::sync::Mutex<RenderState>>,
    >,
    monitor: Option<&str>,
) -> Vec<std::sync::Arc<tokio::sync::Mutex<RenderState>>> {
    match monitor {
        Some(name) => {
            if let Some(rs) = render_states.get(name) {
                vec![rs.clone()]
            } else {
                Vec::new()
            }
        }
        None => render_states.values().cloned().collect(),
    }
}

/// same as `resolve_targets`, but keeps the monitor names and sorts them so
/// "all outputs" operations are deterministic regardless of hashmap order.
fn resolve_named_targets(
    render_states: &std::collections::HashMap<
        String,
        std::sync::Arc<tokio::sync::Mutex<RenderState>>,
    >,
    monitor: Option<&str>,
) -> Vec<(String, std::sync::Arc<tokio::sync::Mutex<RenderState>>)> {
    match monitor {
        Some(name) => render_states
            .get(name)
            .map(|state| vec![(name.to_string(), state.clone())])
            .unwrap_or_default(),
        None => {
            let mut targets: Vec<_> = render_states
                .iter()
                .map(|(name, state)| (name.clone(), state.clone()))
                .collect();
            sort_named_targets(&mut targets);
            targets
        }
    }
}

fn sort_named_targets<T>(targets: &mut [(String, T)]) {
    // by name only - the payload isn't orderable and shouldn't be.
    targets.sort_by(|left, right| left.0.cmp(&right.0));
}

// the shared render-state map: monitor name -> its state, behind an async mutex.
type RenderStateMap = std::collections::HashMap<String, Arc<Mutex<RenderState>>>;
type SharedRenderStates = std::sync::Arc<tokio::sync::Mutex<RenderStateMap>>;

/// snapshot target states while holding the map lock briefly, then drop the
/// guard before any decode, gpu, or theme work. holding the map lock across
/// long operations would block hotplug insert/remove and other ipc commands.
async fn snapshot_targets(
    map: &SharedRenderStates,
    monitor: Option<&str>,
) -> Vec<Arc<Mutex<RenderState>>> {
    let states = map.lock().await;
    resolve_targets(&states, monitor).await
}

async fn snapshot_named_targets(
    map: &SharedRenderStates,
    monitor: Option<&str>,
) -> Vec<(String, Arc<Mutex<RenderState>>)> {
    let states = map.lock().await;
    resolve_named_targets(&states, monitor)
}

async fn snapshot_all_named(map: &SharedRenderStates) -> Vec<(String, Arc<Mutex<RenderState>>)> {
    let states = map.lock().await;
    let mut targets: Vec<_> = states
        .iter()
        .map(|(name, state)| (name.clone(), state.clone()))
        .collect();
    sort_named_targets(&mut targets);
    targets
}

/// returns settled outputs' shared-memory pools to the os.
///
/// a committed shm buffer stays mapped as long as its pool lives, which
/// otherwise pins a full output-sized mapping per output forever (plus any
/// flood growth). once nothing is drawing, the compositor already owns the
/// displayed pixels, so the pool and its bounded buffers can go: the
/// next static set recreates a fresh minimal pool. settled means no set in
/// flight (state guard free) and no live transition, video, or gif (those
/// hold the render lock for their whole run). one async task, no os thread.
async fn reap_idle_shm_pools(
    states: SharedRenderStates,
    wake: std::sync::Arc<tokio::sync::Notify>,
) {
    loop {
        wake.notified().await;
        // debounce: a burst of commits should settle once, not once each.
        while tokio::time::timeout(std::time::Duration::from_millis(250), wake.notified())
            .await
            .is_ok()
        {}

        let mut retry = false;
        for (_, state) in snapshot_all_named(&states).await {
            let Ok(mut locked) = state.try_lock() else {
                retry = true;
                continue;
            };
            if locked.render_lock.try_lock().is_err() {
                retry = true;
                continue;
            }
            if locked.shm_pool.len() > INITIAL_SHM_POOL_BYTES {
                locked.shm_buffers = [None, None, None, None];
                locked.shm_width = 0;
                locked.shm_height = 0;
                let fresh = SlotPool::new(
                    INITIAL_SHM_POOL_BYTES,
                    &smithay_client_toolkit::shm::Shm::from(locked.shm_server.clone()),
                );
                match fresh {
                    Ok(pool) => {
                        locked.shm_pool = pool;
                        // SAFETY: malloc_trim only releases unallocated pages
                        // back to the OS; it cannot invalidate live pointers.
                        unsafe {
                            libc::malloc_trim(0);
                        }
                    }
                    Err(_) => retry = true,
                }
            }
        }
        if retry {
            wake.notify_one();
        }
    }
}

/// caps for live-applied configuration. keeps queues bounded and prevents
/// absurd scheduling values from ipc or config reload. wallpaper playback
/// needs at most ~3 decoded frames in flight (bounded queue + one pending);
/// a larger backlog only retains obsolete frames the display can never show.
pub(crate) fn clamp_preload_frames(requested: usize) -> usize {
    requested.clamp(1, 3)
}

/// 0 and none both mean "uncapped"; anything else is clamped to the video
/// fps limit so a typo can't ask for a million frames per second.
pub(crate) fn clamp_max_fps(requested: Option<u32>) -> Option<u32> {
    match requested {
        Some(0) | None => None,
        Some(fps) => Some(fps.clamp(1, 240)),
    }
}

/// returns true when `path` looks like a usable wallpaper file: exists, is a
/// file, and has non-zero size. used by ipc to avoid decoding
/// partially-written files.
fn is_usable_wallpaper_file(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// validates a freshly loaded config before it replaces the live one.
/// only checks values applied at runtime; unknown future keys are ignored by
/// serde defaults and never fail reload.
fn validate_live_config(cfg: &WallrConfig) -> Result<(), String> {
    cfg.effects.validate()?;
    if cfg.video.preload_frames > 64 {
        return Err(format!(
            "video.preload_frames {} exceeds maximum 64",
            cfg.video.preload_frames
        ));
    }
    if let Some(fps) = cfg.daemon.max_fps
        && fps > crate::ipc::MAX_VIDEO_FPS
    {
        return Err(format!(
            "daemon.max_fps {fps} exceeds maximum {}",
            crate::ipc::MAX_VIDEO_FPS
        ));
    }
    Ok(())
}

/// tune glibc malloc for a wallpaper daemon's bursty allocation pattern.
/// animated/video decode issues thousands of transient multi-MB buffers
/// (gif canvases, zstd scratch, nv12 planes). under that churn glibc's
/// default *dynamic* mmap threshold adapts upward, after which freed blocks
/// are retained in per-thread arenas instead of being munmap'd: measured
/// 78 MiB stuck after gif->static with defaults vs 25 MiB with a fixed
/// 128 KiB threshold (identical workload, `MALLOC_MMAP_THRESHOLD_` experiment).
/// a fixed threshold keeps transient decode buffers on mmap (returned to the
/// os on free); a small trim threshold returns sbrk heap promptly.
#[cfg(target_os = "linux")]
fn tune_allocator() {
    // SAFETY: mallopt with valid M_* parameters only adjusts allocator
    // thresholds; it cannot invalidate live pointers. a 0 return merely
    // keeps glibc defaults.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 64 * 1024);
    }
}

pub struct Daemon {
    config: WallrConfig,
    /// Explicit `--config` path, if any. Reload must re-read the same file
    /// the daemon was started with instead of silently falling back to the
    /// default location.
    config_path: Option<std::path::PathBuf>,
    paused: Arc<AtomicBool>,
    engine: Arc<Mutex<WallpaperEngine>>,
}

impl Daemon {
    pub fn new(config: WallrConfig) -> Result<Self, DaemonError> {
        Self::with_config_path(config, None)
    }

    pub fn with_config_path(
        config: WallrConfig,
        config_path: Option<std::path::PathBuf>,
    ) -> Result<Self, DaemonError> {
        let engine = WallpaperEngine::new(config.clone())?;
        Ok(Self {
            config,
            config_path,
            paused: Arc::new(AtomicBool::new(false)),
            engine: Arc::new(Mutex::new(engine)),
        })
    }

    pub async fn start(self) -> Result<(), DaemonError> {
        tune_allocator();
        if !self.config.wallpaper.mute {
            eprintln!(
                "wallr: warning: wallpaper.mute=false is not supported; video audio stays muted"
            );
        }
        let socket_path = crate::config::expand_path(&self.config.daemon.socket)?;
        // reserve the socket before spending seconds on wayland/gpu setup.
        // the advisory lock plus inode-checked guard prevents concurrent
        // startup from unlinking a live daemon's socket.
        let socket = IpcSocket::acquire(&socket_path).await.map_err(|err| {
            if matches!(err, crate::ipc::IpcError::AlreadyRunning(_)) {
                DaemonError::AlreadyRunning(socket_path.to_string_lossy().to_string())
            } else {
                DaemonError::Ipc(err)
            }
        })?;
        let socket_identity = socket.identity();

        let conn = Connection::connect_to_env()
            .map_err(|e| DaemonError::StartError(format!("failed to connect to wayland: {e:?}")))?;
        let backend = conn.backend();
        let display_ptr = backend.display_ptr() as *mut std::ffi::c_void;

        // bind the core protocols. no layer shell or shm means wallpaper is
        // impossible, so those are fatal; viewporter is optional below.
        let (globals, mut event_queue) = registry_queue_init(&conn)
            .map_err(|e| DaemonError::StartError(format!("registry_queue_init failed: {e:?}")))?;
        let qh = event_queue.handle();

        let compositor_state = CompositorState::bind(&globals, &qh)
            .map_err(|e| DaemonError::StartError(format!("compositor bind failed: {e:?}")))?;
        let layer_shell = LayerShell::bind(&globals, &qh)
            .map_err(|e| DaemonError::StartError(format!("layer_shell bind failed: {e:?}")))?;
        let shm = Shm::bind(&globals, &qh)
            .map_err(|e| DaemonError::StartError(format!("shm bind failed: {e:?}")))?;

        // bind compositor once for creating empty input regions (passthrough).
        let compositor = globals
            .bind::<wl_compositor::WlCompositor, WaylandState, smithay_client_toolkit::globals::GlobalData>(
                &qh,
                1..=4,
                smithay_client_toolkit::globals::GlobalData,
            )
            .map_err(|e| DaemonError::StartError(format!("compositor bind failed: {e:?}")))?;
        let viewporter = globals
            .bind::<WpViewporter, WaylandState, ()>(&qh, 1..=1, ())
            .ok();
        let fractional_scale_manager = if viewporter.is_some() {
            globals
                .bind::<WpFractionalScaleManagerV1, WaylandState, ()>(&qh, 1..=1, ())
                .ok()
        } else {
            None
        };
        if viewporter.is_none() {
            tracing::warn!(
                "wp_viewporter is unavailable; output scaling will use integer buffer scaling"
            );
        } else if fractional_scale_manager.is_none() {
            tracing::debug!("wp_fractional_scale_v1 is unavailable; using integer output scaling");
        }

        let mut wayland_state = WaylandState {
            registry_state: RegistryState::new(&globals),
            output_state: OutputState::new(&globals, &qh),
            compositor_state,
            shm,
            outputs: std::collections::HashMap::new(),
            surfaces: Vec::new(),
            viewporter,
            viewports: std::collections::HashMap::new(),
            fractional_scale_manager,
            fractional_scales: std::collections::HashMap::new(),
            preferred_scales: std::collections::HashMap::new(),
            logical_sizes: std::collections::HashMap::new(),
            output_lifecycles: std::collections::HashMap::new(),
            pending_restores: std::collections::HashSet::new(),
            shm_reaper: std::sync::Arc::new(tokio::sync::Notify::new()),
            layer_shell,
            compositor,
            hotplug: None,
        };

        // multiple roundtrips: some compositors deliver output events lazily
        // across several dispatch cycles. five roundtrips ensures all outputs
        // are discovered and their modes/scale are populated.
        for i in 0..5 {
            event_queue
                .roundtrip(&mut wayland_state)
                .map_err(|e| DaemonError::StartError(format!("roundtrip {i} failed: {e:?}")))?;
        }

        if wayland_state.outputs.is_empty() {
            return Err(DaemonError::StartError(
                "no outputs detected after roundtrip".into(),
            ));
        }

        tracing::info!(
            "Detected {} output(s): {:?}",
            wayland_state.outputs.len(),
            wayland_state
                .outputs
                .values()
                .map(|o| format!("{} ({}x{})", o.name, o.width, o.height))
                .collect::<Vec<_>>()
        );

        // the renderer is shared by all outputs and only built when the first
        // output actually needs it - static wallpapers never initialize the gpu.
        let renderer: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Renderer>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let effects_config = Arc::new(std::sync::RwLock::new(self.config.effects));

        // create a LayerSurface, wgpu Surface, and RenderState for every
        // known output. the key is the output's human-readable name (e.g.
        // "DP-1", "eDP-1") so ipc can target a specific monitor.
        let mut render_states_map: std::collections::HashMap<String, Arc<Mutex<RenderState>>> =
            std::collections::HashMap::new();

        // collect output info first so we can pass &mut wayland_state to the
        // helper (we need &mut to push LayerSurfaces into the surfaces vec).
        let output_info: Vec<(u32, OutputInfo)> = wayland_state
            .outputs
            .iter()
            .map(|(k, v)| {
                (
                    *k,
                    OutputInfo {
                        name: v.name.clone(),
                        width: v.width,
                        height: v.height,
                        scale_factor: v.scale_factor,
                        transform: v.transform,
                        wl_output: v.wl_output.clone(),
                    },
                )
            })
            .collect();

        for (proto_id, info) in &output_info {
            let name = info.name.clone();
            let rs = Self::create_render_state_for_output(
                &renderer,
                display_ptr,
                &mut wayland_state,
                &qh,
                info,
                &self.config,
                effects_config.clone(),
            )
            .await?;
            let rs = Arc::new(Mutex::new(rs));
            render_states_map.insert(name.clone(), rs.clone());
            wayland_state.output_lifecycles.insert(
                *proto_id,
                OutputLifecycle {
                    name: name.clone(),
                    render_state: rs,
                    active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                },
            );
            wayland_state.pending_restores.insert(*proto_id);

            tracing::info!("Output ready: {name} ({proto_id})");
        }

        // wrap the render-state map in Arc<Mutex<...>> so it can be shared
        // between the wayland event loop (hotplug) and the ipc handler.
        let render_states: std::sync::Arc<
            tokio::sync::Mutex<std::collections::HashMap<String, Arc<Mutex<RenderState>>>>,
        > = std::sync::Arc::new(tokio::sync::Mutex::new(render_states_map));

        // store the hotplug context in WaylandState so output callbacks can
        // create/destroy render states when outputs appear or disappear.
        wayland_state.hotplug = Some(DaemonHotplug {
            renderer: renderer.clone(),
            config: self.config.clone(),
            effects_config: effects_config.clone(),
            display_ptr: SendDisplayPtr(display_ptr),
            render_states: render_states.clone(),
        });

        // one more roundtrip to catch outputs that appeared between the
        // initial roundtrips and the hotplug context being stored.
        event_queue
            .roundtrip(&mut wayland_state)
            .map_err(|e| DaemonError::StartError(format!("hotplug roundtrip failed: {e:?}")))?;

        let paused_clone = self.paused.clone();
        let engine_clone = self.engine.clone();
        let render_states_clone = render_states.clone();
        let history_file = Arc::new(
            crate::history::HistoryFile::open(crate::history::HistoryStore::default_path())
                .map_err(|err| DaemonError::StartError(format!("history storage: {err}")))?,
        );
        // reclaim settled output pools only after a shared-memory commit.
        tokio::spawn(reap_idle_shm_pools(
            render_states.clone(),
            wayland_state.shm_reaper.clone(),
        ));
        // generation counter for theme/hook work. rapid a->b->c switches bump
        // the counter; detached theme tasks with a stale generation exit
        // without invoking external processes for obsolete wallpapers.
        let theme_gen = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let theme_gen_clone = theme_gen.clone();
        let theme_jobs = ThemeJobQueue::start(theme_gen.clone()).map_err(|error| {
            DaemonError::StartError(format!("failed to start theme worker: {error}"))
        })?;

        // graceful shutdown on posix signals: stop video decoding, remove the
        // ipc socket, and exit. the compositor releases the layer-shell
        // surface automatically when the process exits.
        {
            let rs_map = render_states.clone();
            let socket_path = socket_path.clone();
            tokio::spawn(async move {
                use tokio::signal::unix::{SignalKind, signal};
                let Ok(mut term) = signal(SignalKind::terminate()) else {
                    return;
                };
                let Ok(mut int) = signal(SignalKind::interrupt()) else {
                    return;
                };
                let Ok(mut hup) = signal(SignalKind::hangup()) else {
                    return;
                };
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                    _ = hup.recv() => {}
                }
                tracing::info!("Signal received, shutting down gracefully");
                let states = rs_map.lock().await;
                for rs in states.values() {
                    if let Ok(state) = rs.try_lock() {
                        state.video_playback.stop();
                    }
                }
                drop(states);
                remove_socket_if_owned(&socket_path, socket_identity);
                std::process::exit(0);
            });
        }

        let ipc_socket_path = socket_path.clone();
        let reload_config_path = self.config_path.clone();
        let effects_config_clone = effects_config.clone();
        let theme_jobs_clone = theme_jobs;
        // one arm per command. handlers may await, but must never block the
        // runtime: long work goes through spawn_blocking or detached tasks.
        socket.spawn(move |cmd| {
            let paused = paused_clone.clone();
            let engine = engine_clone.clone();
            let render_states_map = render_states_clone.clone();
            let history_file = history_file.clone();
            let effects_config = effects_config_clone.clone();
            let theme_gen = theme_gen_clone.clone();
            let theme_jobs = theme_jobs_clone.clone();
            let stop_socket = ipc_socket_path.clone();
            let stop_identity = socket_identity;
            let reload_config_path = reload_config_path.clone();
            async move {
                match cmd {
                    IpcCommand::Pause { monitor } => {
                        let targets =
                            snapshot_targets(&render_states_map, monitor.as_deref()).await;
                        if targets.is_empty() {
                            return IpcResponse {
                                success: false,
                                message: Some("no matching outputs".into()),
                            };
                        }
                        if monitor.is_none() {
                            paused.store(true, Ordering::SeqCst);
                        }
                        for rs in targets {
                            let rs_lock = rs.lock().await;
                            rs_lock.video_playback.pause();
                            rs_lock.gif_paused.store(true, Ordering::SeqCst);
                        }
                        IpcResponse {
                            success: true,
                                message: Some("paused".into()),
                        }
                    }
                    IpcCommand::Resume { monitor } => {
                        let targets =
                            snapshot_targets(&render_states_map, monitor.as_deref()).await;
                        if targets.is_empty() {
                            return IpcResponse {
                                success: false,
                                message: Some("no matching outputs".into()),
                            };
                        }
                        if monitor.is_none() {
                            paused.store(false, Ordering::SeqCst);
                        }
                        for rs in targets {
                            let rs_lock = rs.lock().await;
                            rs_lock.video_playback.resume();
                            rs_lock.gif_paused.store(false, Ordering::SeqCst);
                            rs_lock.pacer.notify();
                        }
                        IpcResponse {
                            success: true,
                                message: Some("resumed".into()),
                        }
                    }
                    IpcCommand::Reload => {
                        // re-read config from disk, validate, and apply live
                        // values without rebuilding gpu state. invalid configs
                        // keep the previous valid configuration.
                        let reload_path = reload_config_path.clone();
                        let fresh = tokio::task::spawn_blocking(move || {
                            crate::config::load_config(reload_path.as_deref())
                                .map_err(|e| e.to_string())
                                .and_then(|cfg| {
                                    validate_live_config(&cfg)?;
                                    Ok(cfg)
                                })
                        })
                        .await;
                        let fresh = match fresh {
                            Ok(Ok(cfg)) => cfg,
                            Ok(Err(reason)) => {
                                return IpcResponse {
                                    success: false,
                                    message: Some(format!("reload rejected: {reason}")),
                                };
                            }
                            Err(err) => {
                                return IpcResponse {
                                    success: false,
                                    message: Some(format!("reload task failed: {err}")),
                                };
                            }
                        };
                        let preload = clamp_preload_frames(fresh.video.preload_frames);
                        let max_fps = clamp_max_fps(fresh.daemon.max_fps);
                        let hw_accel =
                            crate::video::HwAccel::from_config(&fresh.video.hw_decode);
                        if !fresh.wallpaper.mute {
                            eprintln!(
                                "wallr: warning: wallpaper.mute=false is not supported; video audio stays muted"
                            );
                        }
                        {
                            let mut eng = engine.lock().await;
                            eng.config = fresh.clone();
                        }
                        let reload_config = fresh.clone();
                        let reload_result = tokio::task::spawn_blocking(move || {
                            WallpaperEngine::new(reload_config)?.reload_blocking()
                        })
                        .await;
                        match reload_result {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                return IpcResponse {
                                    success: false,
                                    message: Some(e.to_string()),
                                };
                            }
                            Err(e) => {
                                return IpcResponse {
                                    success: false,
                                    message: Some(format!("reload task failed: {e}")),
                                };
                            }
                        }
                        // apply video params per output without holding the
                        // map lock across awaits.
                        *effects_config
                            .write()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) = fresh.effects;
                        let targets = snapshot_all_named(&render_states_map).await;
                        for (name, rs) in targets {
                            let redraw = {
                                let mut state = rs.lock().await;
                                let inherited_fps = state.max_fps == state.default_max_fps;
                                state.hw_accel = hw_accel;
                                state.preload_frames = preload;
                                state.default_max_fps = max_fps;
                                if inherited_fps {
                                    state.max_fps = max_fps;
                                }
                                state.preferred_gpu = fresh.video.preferred_gpu.clone();
                                state.loop_video = fresh.wallpaper.loop_video;
                                state
                                    .video_playback
                                    .set_loop_video(fresh.wallpaper.loop_video);
                                if state.current_image_effects == Some(fresh.effects) {
                                    None
                                } else {
                                    state.last_wallpaper.clone().and_then(|path| {
                                        let is_gif = path
                                            .extension()
                                            .and_then(|extension| extension.to_str())
                                            .is_some_and(|extension| {
                                                extension.eq_ignore_ascii_case("gif")
                                            });
                                        if crate::video::VideoDecoder::is_video_file(&path) || is_gif {
                                            state.current_image_effects = Some(fresh.effects);
                                            None
                                        } else {
                                            Some((
                                                path,
                                                state.current_effect.clone().unwrap_or_else(|| {
                                                    crate::animation::Effect::Fade(
                                                        crate::animation::FadeParams::default(),
                                                    )
                                                }),
                                                state.scaling_mode,
                                            ))
                                        }
                                    })
                                }
                            };
                            if let Some((path, effect, scaling_mode)) = redraw
                                && let Err(err) =
                                    set_wallpaper_with_retry(&rs, &path, &effect, 0, scaling_mode)
                                        .await
                            {
                                tracing::warn!(
                                    "Could not apply reloaded image effects on {name}: {err}"
                                );
                            }
                        }
                        let _ = theme_gen;
                        IpcResponse {
                            success: true,
                            message: Some("reloaded".into()),
                        }
                    }
                    IpcCommand::Preview {
                        path,
                        effect,
                        duration_ms,
                        fps,
                        no_theme,
                        theme_override,
                        monitor,
                        scaling_mode,
                    } => {
                        if paused.load(Ordering::SeqCst) {
                            return IpcResponse {
                                success: false,
                                message: Some("daemon is paused".into()),
                            };
                        }
                        let p = std::path::PathBuf::from(&path);
                        if !is_usable_wallpaper_file(&p) {
                            return IpcResponse {
                                success: false,
                                message: Some(format!("file not found or unreadable: {}", path)),
                            };
                        }

                        // snapshot targets first, then drop the map lock
                        // before any decode/upload work so hotplug stays
                        // responsive while a switch is in flight.
                        let targets =
                            snapshot_named_targets(&render_states_map, monitor.as_deref()).await;
                        if targets.is_empty() {
                            return IpcResponse {
                                success: false,
                                message: match &monitor {
                                    Some(name) => Some(format!("unknown monitor: {name}")),
                                    None => Some("no outputs available".into()),
                                },
                            };
                        }

                        let config = engine.lock().await.config.clone();
                        if let Err(error) = run_before_hooks(&theme_jobs, &config).await {
                            return IpcResponse {
                                success: false,
                                message: Some(format!("before hook failed: {error}")),
                            }
                        }

                        let effect = effect.unwrap_or_else(|| {
                            crate::animation::Effect::Fade(crate::animation::FadeParams::default())
                        });
                        // live playback only starts after the transition, so for
                        // videos an unrequested 2s fade reads as a long "load".
                        // default to a short fade unless the user asked for one.
                        let is_video = crate::video::VideoDecoder::is_video_file(&p);
                        let duration = duration_ms
                            .unwrap_or(if is_video { 150 } else { 2000 })
                            .min(crate::ipc::MAX_DURATION_MS);
                        let sm = scaling_mode.unwrap_or(crate::config::ScalingMode::Fill);
                        let scaling_mode_u32 = match sm {
                            crate::config::ScalingMode::Fill => 0u32,
                            crate::config::ScalingMode::Fit => 1,
                            crate::config::ScalingMode::Stretch => 2,
                            crate::config::ScalingMode::Center => 3,
                            crate::config::ScalingMode::Tile => 4,
                        };

                        let mut last_err = None;
                        for (name, rs) in &targets {
                            if let Some(fps) = fps {
                                rs.lock().await.max_fps = Some(clamp_max_fps(Some(fps)).unwrap());
                            } else {
                                let mut state = rs.lock().await;
                                state.max_fps = state.default_max_fps;
                            }
                            let result = set_wallpaper_with_retry(
                                rs,
                                &p,
                                &effect,
                                duration,
                                scaling_mode_u32,
                            )
                            .await;

                            match result {
                                Err(e) => last_err = Some(format!("render failed: {e}")),
                                Ok(()) => {
                                    if let Err(err) = persist_wallpaper(name, &p) {
                                        tracing::warn!(
                                            "Wallpaper changed on {name}, but state persistence failed: {err}"
                                        );
                                    }
                                    let settings = {
                                        let state = rs.lock().await;
                                        WallpaperSettings {
                                            scaling_mode: state.scaling_mode,
                                            max_fps: state.max_fps,
                                        }
                                    };
                                    if let Err(error) = persist_wallpaper_settings(name, settings) {
                                        tracing::warn!("wallpaper changed on {name}, but settings persistence failed: {error}");
                                    }
                                    let history_limit = engine.lock().await.config.history.limit;
                                    let history_result = history_file.lock().and_then(|guard| {
                                        let mut history = guard.load();
                                        history.record(name, &p, history_limit);
                                        guard.save(&history)
                                    });
                                    if let Err(err) = history_result {
                                        tracing::warn!(
                                            "Wallpaper changed on {name}, but history persistence failed: {err}"
                                        );
                                    }
                                }
                            }
                        }

                        match last_err {
                            Some(e) => IpcResponse {
                                success: false,
                                message: Some(e),
                            },
                            None => {
                                // Wallpaper is already visible at this point.
                                // Theme/hooks/reload run detached so they never
                                // block the next switch. Rapid A→B→C switches
                                // supersede queued theme work via the
                                // generation counter.
                                let opts = SetOptions {
                                    no_theme,
                                    theme_provider: theme_override,
                                    monitor,
                                };
                                queue_after_hooks(
                                    &theme_jobs,
                                    &theme_gen,
                                    config,
                                    p.clone(),
                                    opts,
                                );
                                IpcResponse {
                                    success: true,
                                    message: None,
                                }
                            }
                        }
                    }
                    IpcCommand::Stop => {
                        let targets = snapshot_all_named(&render_states_map).await;
                        for (_, rs) in targets {
                            let state = rs.lock().await;
                            state.playback_gen.fetch_add(1, Ordering::SeqCst);
                            state.pacer.notify();
                            state.video_playback.stop();
                        }
                        let sp = stop_socket.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                            remove_socket_if_owned(&sp, stop_identity);
                            std::process::exit(0);
                        });
                        IpcResponse {
                            success: true,
                                message: Some("stopping".into()),
                        }
                    }
                    IpcCommand::Status => {
                        let state = if paused.load(Ordering::SeqCst) {
                            "paused"
                        } else {
                            "running"
                        };
                        let status = format!("wallr daemon {state}");
                        let status = match theme_jobs.last_error() {
                            Some(error) => format!("{status}\nwarning: {error}"),
                            None => status,
                        };
                        IpcResponse {
                            success: true,
                            message: Some(status),
                        }
                    }
                    IpcCommand::Seek {
                        timestamp_ms,
                        monitor,
                    } => {
                        let targets =
                            snapshot_named_targets(&render_states_map, monitor.as_deref()).await;
                        if targets.is_empty() {
                            return IpcResponse {
                                success: false,
                                message: match &monitor {
                                    Some(name) => Some(format!("unknown monitor: {name}")),
                                    None => Some("no outputs available".into()),
                                },
                            };
                        }
                        // when monitor is unspecified, seek all outputs.
                        // the map lock was already dropped; work only on the
                        // snapshot so hotplug stays responsive.
                        let mut seek_count = 0u32;
                        let mut errors = Vec::new();
                        for (name, rs) in &targets {
                            let playback = rs.lock().await.video_playback.clone();
                            let seek = tokio::task::spawn_blocking(move || {
                                playback.seek(std::time::Duration::from_millis(timestamp_ms))
                            })
                            .await;
                            match seek {
                                Ok(Ok(())) => {
                                    seek_count += 1;
                                }
                                Ok(Err(error)) => {
                                    errors.push(format!("{name}: {error}"));
                                }
                                Err(error) => {
                                    errors.push(format!("{name}: seek task failed: {error}"));
                                }
                            }
                        }
                        if seek_count == 0 {
                            IpcResponse {
                                success: false,
                                message: Some(format!(
                                    "Seek failed on all outputs: {}",
                                    errors.join("; ")
                                )),
                            }
                        } else if !errors.is_empty() {
                            IpcResponse {
                                success: true,
                                message: Some(format!(
                                    "Seeked {} output(s) to {}ms, {} failed: {}",
                                    seek_count,
                                    timestamp_ms,
                                    errors.len(),
                                    errors.join("; ")
                                )),
                            }
                        } else {
                            IpcResponse {
                                success: true,
                                message: Some(format!(
                                    "Seeked {} output(s) to {}ms",
                                    seek_count, timestamp_ms
                                )),
                            }
                        }
                    }
                    IpcCommand::Info { monitor } => {
                        let targets =
                            snapshot_named_targets(&render_states_map, monitor.as_deref()).await;
                        if targets.is_empty() {
                            return IpcResponse {
                                success: false,
                                message: match &monitor {
                                    Some(name) => Some(format!("unknown monitor: {name}")),
                                    None => Some("no outputs available".into()),
                                },
                            };
                        }

                        let mut lines = vec![
                            format!("wallr v{}", env!("CARGO_PKG_VERSION")),
                            String::new(),
                            format!("outputs: {}", targets.len()),
                        ];
                        for (name, _) in &targets {
                            lines.push(format!("  - {name}"));
                        }

                        // collect target output info
                        for (name, rs) in &targets {
                            let rs_lock = rs.lock().await;
                            // gpu state is lazy: a static-only output may never
                            // have initialized it. report that instead of
                            // panicking the ipc handler task.
                            let gpu_info = rs_lock.gpu.as_ref().map_or_else(
                                || "gpu: not initialized (static content)".to_string(),
                                |gpu| {
                                    crate::video::gpu::adapter_diagnostics(&gpu.renderer.adapter)
                                },
                            );

                            lines.push(String::new());
                            lines.push(format!("[{name}] {}x{}", rs_lock.width, rs_lock.height));
                            lines.push(gpu_info);

                            match rs_lock.video_playback.metadata() {
                                Some(meta) => {
                                    let decoder_info = rs_lock.video_playback.decoder_info();
                                    let hw = rs_lock.video_playback.hw_accel_in_use();
                                    let state = if rs_lock.video_playback.is_paused() {
                                        "paused"
                                    } else {
                                        "playing"
                                    };
                                    let position = rs_lock
                                        .video_playback
                                        .position()
                                        .map(|p| format!("{:.2}s", p.as_secs_f64()))
                                        .unwrap_or_else(|| "?".to_string());
                                    lines.push(String::new());
                                    lines.push("video:".into());
                                    lines.push(format!(
                                        "  resolution: {}x{}",
                                        meta.width, meta.height
                                    ));
                                    lines.push(format!("  fps: {:.2}", meta.fps));
                                    lines.push(format!(
                                        "  duration: {}",
                                        meta.duration.map_or_else(
                                            || "unknown".to_string(),
                                            |d| format!("{:.2}s", d.as_secs_f64())
                                        )
                                    ));
                                    lines.push(format!(
                                        "  codec: {}",
                                        decoder_info
                                            .as_ref()
                                            .map(|d| d.codec_name.as_str())
                                            .unwrap_or("unknown")
                                    ));
                                    lines.push(format!("  container: {}", meta.format));
                                    lines.push(format!("  decoder: {}", hw.name()));
                                    if let Some(info) = decoder_info.as_ref() {
                                        lines.push(format!("  decoder state: {}", info.state.name()));
                                    }
                                    lines.push(format!(
                                        "  gpu decode: {}",
                                        if hw == crate::video::HwAccel::Software {
                                            "disabled"
                                        } else {
                                            "enabled"
                                        }
                                    ));
                                    if let Some(info) = decoder_info.as_ref()
                                        && info.dropped_frames > 0
                                    {
                                        lines.push(format!(
                                            "  dropped frames: {}",
                                            info.dropped_frames
                                        ));
                                    }
                                    lines.push(format!("  state: {} @ {}", state, position));
                                }
                                None => {
                                    lines.push(String::new());
                                    lines.push("video: none active".into());
                                    lines.push("decoder: idle".into());
                                }
                            }
                        }

                        IpcResponse {
                            success: true,
                            message: Some(lines.join("\n")),
                        }
                    }
                    IpcCommand::MonitorList => {
                        let targets = snapshot_all_named(&render_states_map).await;
                        let mut lines = Vec::new();
                        for (name, rs) in &targets {
                            let lock = rs.lock().await;
                            lines.push(format!("{}: {}x{}", name, lock.width, lock.height));
                        }
                        if lines.is_empty() {
                            IpcResponse {
                                success: true,
                                message: Some("no monitors connected".into()),
                            }
                        } else {
                            IpcResponse {
                                success: true,
                                message: Some(lines.join("\n")),
                            }
                        }
                    }
                    IpcCommand::MonitorCurrent => {
                        // return info for the first output as "current".
                        // wayland has no real focus concept for a background
                        // layer, so this is the best we can do.
                        let targets = snapshot_all_named(&render_states_map).await;
                        if let Some((name, rs)) = targets.first() {
                            let lock = rs.lock().await;
                            IpcResponse {
                                success: true,
                                message: Some(format!("{}: {}x{}", name, lock.width, lock.height)),
                            }
                        } else {
                            IpcResponse {
                                success: false,
                                message: Some("no monitors connected".into()),
                            }
                        }
                    }
                    IpcCommand::Blank {
                        monitor,
                        effect,
                        duration_ms,
                    } => {
                        let targets =
                            snapshot_named_targets(&render_states_map, monitor.as_deref()).await;
                        if targets.is_empty() {
                            return IpcResponse {
                                success: false,
                                message: match &monitor {
                                    Some(name) => Some(format!("unknown monitor: {name}")),
                                    None => Some("no outputs available".into()),
                                },
                            };
                        }
                        let mut blanked_count = 0u32;
                        let mut errors = Vec::new();
                        let black_effect = effect.unwrap_or_else(|| {
                            crate::animation::Effect::Fade(crate::animation::FadeParams::default())
                        });
                        let duration = duration_ms.unwrap_or(800);
                        let mut blank_file = match tempfile::Builder::new()
                            .prefix("wallr_blank-")
                            .suffix(".png")
                            .tempfile()
                        {
                            Ok(file) => file,
                            Err(e) => {
                                return IpcResponse {
                                    success: false,
                                    message: Some(format!("failed to create blank image: {e}")),
                                };
                            }
                        };
                        let blank_path = blank_file.path().to_path_buf();
                        let blank = image::DynamicImage::ImageRgba8(
                            image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255])),
                        );
                        if let Err(e) = blank
                            .write_to(blank_file.as_file_mut(), image::ImageFormat::Png)
                        {
                            return IpcResponse {
                                success: false,
                                message: Some(format!("failed to write blank image: {e}")),
                            };
                        }

                        for (name, rs) in &targets {
                            let rs = Arc::clone(rs);
                            let blank_path = blank_path.clone();
                            let black_effect = black_effect.clone();
                            let blanked = tokio::task::spawn_blocking(move || {
                                let mut lock = rs.blocking_lock();
                                if lock.blanked {
                                    return Ok(false);
                                }
                                let previous = (
                                    lock.last_wallpaper.clone().unwrap_or_default(),
                                    lock.scaling_mode,
                                );
                                lock.set_wallpaper(&blank_path, &black_effect, duration, 0)?;
                                lock.pre_blank = Some(previous);
                                lock.blanked = true;
                                Ok::<bool, anyhow::Error>(true)
                            })
                            .await;
                            match blanked {
                                Ok(Ok(true)) => blanked_count += 1,
                                Ok(Ok(false)) => {}
                                Ok(Err(e)) => errors.push(format!("{name}: blank failed: {e}")),
                                Err(e) => errors.push(format!("{name}: blank task failed: {e}")),
                            }
                        }
                        if errors.is_empty() {
                            IpcResponse {
                                success: true,
                                message: Some(format!("blanked {blanked_count} output(s)")),
                            }
                        } else {
                            IpcResponse {
                                success: false,
                                message: Some(format!(
                                    "blanked {blanked_count} output(s), {} error(s): {}",
                                    errors.len(),
                                    errors.join("; ")
                                )),
                            }
                        }
                    }
                    IpcCommand::HistoryList { monitor, limit } => {
                        let store = match history_file.lock() {
                            Ok(guard) => guard.load(),
                            Err(err) => {
                                return IpcResponse::err(format!("failed to read history: {err}"));
                            }
                        };
                        let default_limit = engine.lock().await.config.history.limit;
                        let effective_limit = limit.unwrap_or(default_limit);
                        let entries = store.list(monitor.as_deref(), effective_limit);
                        let message = if entries.is_empty() {
                            "no wallpaper history".to_string()
                        } else {
                            entries
                                .into_iter()
                                .map(|(mon, idx, entry)| {
                                    format!(
                                        "[{mon}] #{idx}  {}  {}",
                                        entry.timestamp,
                                        entry.path.display()
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                        IpcResponse {
                            success: true,
                            message: Some(message),
                        }
                    }
                    IpcCommand::HistoryClear { monitor } => {
                        let result = history_file.lock().and_then(|guard| {
                            let mut store = guard.load();
                            store.clear(monitor.as_deref());
                            guard.save(&store)
                        });
                        match result {
                            Ok(()) => IpcResponse {
                                success: true,
                                message: Some("history cleared".to_string()),
                            },
                            Err(err) => IpcResponse {
                                success: false,
                                message: Some(format!("failed to clear history: {err}")),
                            },
                        }
                    }
                    IpcCommand::HistoryRestore {
                        index,
                        monitor,
                        effect,
                        duration_ms,
                    } => {
                        let lookup = history_file
                            .lock()
                            .map_err(|err| format!("failed to read history: {err}"))
                            .and_then(|guard| guard.load().get(monitor.as_deref(), index));
                        let (target_mon, entry) = match lookup {
                            Ok(pair) => pair,
                            Err(err) => {
                                return IpcResponse {
                                    success: false,
                                    message: Some(err),
                                };
                            }
                        };
                        let targets =
                            snapshot_named_targets(&render_states_map, Some(&target_mon)).await;
                        if targets.is_empty() {
                            return IpcResponse {
                                success: false,
                                message: Some(format!("unknown monitor: {target_mon}")),
                            };
                        }
                        let restore_effect = effect.unwrap_or_else(|| {
                            crate::animation::Effect::Fade(crate::animation::FadeParams::default())
                        });
                        let dur_ms = duration_ms.unwrap_or(500);
                        let config = engine.lock().await.config.clone();
                        let history_limit = config.history.limit;
                        let mut last_err = None;
                        for (name, rs_arc) in &targets {
                            if let Err(error) = run_before_hooks(&theme_jobs, &config).await {
                                last_err = Some(format!("restore before-hook failed: {error}"));
                                break;
                            }
                            let result = set_wallpaper_with_retry(
                                rs_arc,
                                &entry.path,
                                &restore_effect,
                                dur_ms,
                                0,
                            )
                            .await;
                            match result {
                                Ok(()) => {
                                    if paused.load(Ordering::Acquire) {
                                        let state = rs_arc.lock().await;
                                        state.video_playback.pause();
                                        state.gif_paused.store(true, Ordering::Release);
                                    }
                                    if let Err(err) = persist_wallpaper(name, &entry.path) {
                                        last_err = Some(format!(
                                            "wallpaper restored on {name}, but state persistence failed: {err}"
                                        ));
                                    }
                                    let history_result = history_file.lock().and_then(|guard| {
                                        let mut hist = guard.load();
                                        hist.record(name, &entry.path, history_limit);
                                        guard.save(&hist)
                                    });
                                    if let Err(err) = history_result {
                                        last_err = Some(format!(
                                            "wallpaper restored on {name}, but history persistence failed: {err}"
                                        ));
                                    }
                                    queue_after_hooks(
                                        &theme_jobs,
                                        &theme_gen,
                                        config.clone(),
                                        entry.path.clone(),
                                        SetOptions {
                                            no_theme: false,
                                            theme_provider: None,
                                            monitor: Some(name.clone()),
                                        },
                                    );
                                }
                                Err(err) => {
                                    last_err = Some(format!("restore failed on {name}: {err}"));
                                }
                            }
                        }
                        match last_err {
                            Some(err) => IpcResponse {
                                success: false,
                                message: Some(err),
                            },
                            None => IpcResponse {
                                success: true,
                                message: Some(format!(
                                    "restored {} on {target_mon}",
                                    entry.path.display()
                                )),
                            },
                        }
                    }
                    IpcCommand::Restore {
                        monitor,
                        effect,
                        duration_ms,
                    } => {
                        let targets =
                            snapshot_named_targets(&render_states_map, monitor.as_deref()).await;
                        if targets.is_empty() {
                            return IpcResponse {
                                success: false,
                                message: match &monitor {
                                    Some(name) => Some(format!("unknown monitor: {name}")),
                                    None => Some("no outputs available".into()),
                                },
                            };
                        }
                        let mut restored_count = 0u32;
                        let mut errors = Vec::new();
                        let restore_effect = effect.unwrap_or_else(|| {
                            crate::animation::Effect::Fade(crate::animation::FadeParams::default())
                        });
                        let duration = duration_ms.unwrap_or(800).min(crate::ipc::MAX_DURATION_MS);

                        for (name, rs) in &targets {
                            let (blanked, previous) = {
                                let state = rs.lock().await;
                                (state.blanked, state.pre_blank.clone())
                            };
                            if !blanked {
                                continue;
                            }
                            let Some((path, scaling_mode)) = previous else {
                                errors.push(format!("{name}: no previous wallpaper to restore"));
                                continue;
                            };
                            if !path.exists() {
                                errors.push(format!("{name}: wallpaper path no longer exists"));
                                continue;
                            }
                            let config = engine.lock().await.config.clone();
                            if let Err(error) = run_before_hooks(&theme_jobs, &config).await {
                                errors.push(format!("{name}: before hook failed: {error}"));
                                continue;
                            }
                            let pause_after_restore = paused.load(Ordering::Acquire);
                            match set_wallpaper_with_retry(
                                rs,
                                &path,
                                &restore_effect,
                                duration,
                                scaling_mode,
                            )
                            .await
                            {
                                Ok(()) => {
                                    restored_count += 1;
                                    let mut state = rs.lock().await;
                                    state.blanked = false;
                                    state.pre_blank = None;
                                    if pause_after_restore {
                                        state.video_playback.pause();
                                        state.gif_paused.store(true, Ordering::Release);
                                    }
                                    drop(state);
                                    queue_after_hooks(
                                        &theme_jobs,
                                        &theme_gen,
                                        config,
                                        path,
                                        SetOptions {
                                            no_theme: false,
                                            theme_provider: None,
                                            monitor: Some(name.clone()),
                                        },
                                    );
                                }
                                Err(error) => errors.push(format!("{name}: restore failed: {error}")),
                            }
                        }
                        if !errors.is_empty() {
                            IpcResponse {
                                success: restored_count > 0,
                                message: Some(format!(
                                    "restored {} output(s), {} error(s): {}",
                                    restored_count,
                                    errors.len(),
                                    errors.join("; ")
                                )),
                            }
                        } else {
                            IpcResponse {
                                success: true,
                                message: Some(format!("restored {restored_count} output(s)")),
                            }
                        }
                    }
                }
            }
        });

        let _wayland_dispatch = std::thread::Builder::new()
            .name("wallr-wayland".into())
            .spawn(move || {
                // the wayland event queue needs a blocking thread; all ipc and
                // render work happens in tokio tasks alongside it.
                loop {
                    if let Err(e) = event_queue.blocking_dispatch(&mut wayland_state) {
                        eprintln!("Wayland dispatch error: {e:?}");
                        break;
                    }
                }
                // the compositor connection is dead (e.g. the compositor exited
                // or killed our layer surface with a protocol error). rendering
                // can never recover, so exit and let the supervisor restart us.
                eprintln!("wallr: Wayland connection lost, exiting");
                std::process::exit(1);
            })
            .map_err(|error| {
                DaemonError::StartError(format!("failed to start Wayland dispatch thread: {error}"))
            })?;

        // park forever: the dispatch thread and ipc tasks keep the daemon
        // alive, this task just holds the runtime open.
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    }

    /// creates a LayerSurface, wgpu Surface, and RenderState for a single
    /// wayland output.
    #[allow(clippy::too_many_arguments)]
    async fn create_render_state_for_output(
        renderer: &std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Renderer>>>>,
        display_ptr: *mut std::ffi::c_void,
        wayland_state: &mut WaylandState,
        qh: &QueueHandle<WaylandState>,
        output: &OutputInfo,
        config: &WallrConfig,
        effects_config: Arc<std::sync::RwLock<crate::config::ImageEffectsConfig>>,
    ) -> Result<RenderState, DaemonError> {
        let wl_surface = wayland_state.compositor_state.create_surface(qh);
        let layer_surface = wayland_state.layer_shell.create_layer_surface(
            qh,
            wl_surface,
            Layer::Background,
            Some("wallr"),
            Some(&output.wl_output),
        );
        layer_surface.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        // -1 = don't reserve space for panels; we sit behind everything.
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);

        // empty input region so clicks pass through to the desktop.
        let empty_region = wayland_state.compositor.create_region(qh, ());
        layer_surface
            .wl_surface()
            .set_input_region(Some(&empty_region));
        let output_id = output.wl_output.id().protocol_id();
        let viewport = wayland_state
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(layer_surface.wl_surface(), qh, ()));
        let scale_factor = if viewport.is_some() {
            // with a viewport, logical sizing is the viewport's job - keep
            // the buffer at 1:1 and let wp_viewport scale it.
            1
        } else if output.scale_factor > 0 {
            // without one, the surface has to lie about its scale instead.
            output.scale_factor
        } else {
            1
        };
        layer_surface.wl_surface().set_buffer_scale(scale_factor);
        layer_surface
            .wl_surface()
            .set_buffer_transform(output.transform);
        // initial commit so the compositor sends a configure.
        layer_surface.commit();
        empty_region.destroy();
        if let Some(viewport) = viewport {
            wayland_state.viewports.insert(output_id, viewport);
        }
        if let Some(manager) = wayland_state.fractional_scale_manager.as_ref() {
            let fractional_scale = manager.get_fractional_scale(layer_surface.wl_surface(), qh, ());
            wayland_state
                .fractional_scales
                .insert(output_id, fractional_scale);
            layer_surface.wl_surface().set_buffer_scale(1);
        }

        // mode.dimensions already returns physical pixels; do not multiply by scale.
        let width = output.width;
        let height = output.height;

        // the raw surface pointer is only valid while `layer_surface` is
        // alive; it's stored in `surfaces` right below and the matching wl
        // proxy clone goes into the render state.
        let raw_surface = layer_surface.wl_surface().id().as_ptr() as *mut std::ffi::c_void;
        let shm_surface = layer_surface.wl_surface().clone();
        wayland_state.surfaces.push((output_id, layer_surface));

        Ok(RenderState {
            gpu: None,
            renderer: renderer.clone(),
            display_ptr: SendDisplayPtr(display_ptr),
            raw_surface: SendDisplayPtr(raw_surface),
            render_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            render_worker: std::sync::Mutex::new(None),
            playback_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            pacer: std::sync::Arc::new(LivePacer::new()),
            current_bind: None,
            current_tex: None,
            width,
            height,
            current_width: 0,
            current_height: 0,
            video_playback: std::sync::Arc::new(crate::video::VideoPlayback::new()),
            hw_accel: crate::video::HwAccel::from_config(&config.video.hw_decode),
            preferred_gpu: config.video.preferred_gpu.clone(),
            preload_frames: clamp_preload_frames(config.video.preload_frames),
            max_fps: clamp_max_fps(config.daemon.max_fps),
            default_max_fps: clamp_max_fps(config.daemon.max_fps),
            scaling_mode: 0,
            current_effect: None,
            image_effects: effects_config,
            current_image_effects: None,
            last_wallpaper: None,
            last_wallpaper_source: None,
            pre_blank: None,
            blanked: false,
            gif_paused: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            shm_surface,
            shm_server: wayland_state.shm.wl_shm().clone(),
            shm_pool: SlotPool::new(INITIAL_SHM_POOL_BYTES, &wayland_state.shm).map_err(|e| {
                DaemonError::StartError(format!("shared-memory pool creation failed: {e}"))
            })?,
            shm_buffers: [None, None, None, None],
            shm_index: 0,
            shm_width: 0,
            shm_height: 0,
            cached_shm_image: None,
            shm_reaper: wayland_state.shm_reaper.clone(),
            gpu_surface_used: false,
            cached_video_texture: None,
            loop_video: config.wallpaper.loop_video,
        })
    }
}

/// synchronous version of `Daemon::create_render_state_for_output` for
/// hotplug. reuses the existing adapter from the renderer instead of
/// requesting a new one, avoiding the async requirement. the body is
/// deliberately duplicated - wayland callbacks are sync and can't await.
#[allow(clippy::too_many_arguments)]
fn create_render_state_for_output_sync(
    renderer: &std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Renderer>>>>,
    display_ptr: *mut std::ffi::c_void,
    wayland_state: &mut WaylandState,
    qh: &QueueHandle<WaylandState>,
    output: &OutputInfo,
    config: &WallrConfig,
    effects_config: Arc<std::sync::RwLock<crate::config::ImageEffectsConfig>>,
) -> Result<RenderState, DaemonError> {
    let wl_surface = wayland_state.compositor_state.create_surface(qh);
    let layer_surface = wayland_state.layer_shell.create_layer_surface(
        qh,
        wl_surface,
        Layer::Background,
        Some("wallr"),
        Some(&output.wl_output),
    );
    layer_surface.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer_surface.set_exclusive_zone(-1);
    layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);

    let empty_region = wayland_state.compositor.create_region(qh, ());
    layer_surface
        .wl_surface()
        .set_input_region(Some(&empty_region));
    let output_id = output.wl_output.id().protocol_id();
    let viewport = wayland_state
        .viewporter
        .as_ref()
        .map(|viewporter| viewporter.get_viewport(layer_surface.wl_surface(), qh, ()));
    let scale_factor = if viewport.is_some() {
        1
    } else if output.scale_factor > 0 {
        output.scale_factor
    } else {
        1
    };
    layer_surface.wl_surface().set_buffer_scale(scale_factor);
    layer_surface
        .wl_surface()
        .set_buffer_transform(output.transform);
    layer_surface.commit();
    empty_region.destroy();
    if let Some(viewport) = viewport {
        wayland_state.viewports.insert(output_id, viewport);
    }
    if let Some(manager) = wayland_state.fractional_scale_manager.as_ref() {
        let fractional_scale = manager.get_fractional_scale(layer_surface.wl_surface(), qh, ());
        wayland_state
            .fractional_scales
            .insert(output_id, fractional_scale);
        layer_surface.wl_surface().set_buffer_scale(1);
    }

    // mode.dimensions already returns physical pixels; do not multiply by scale.
    let width = output.width;
    let height = output.height;

    let raw_surface = layer_surface.wl_surface().id().as_ptr() as *mut std::ffi::c_void;
    let shm_surface = layer_surface.wl_surface().clone();
    wayland_state.surfaces.push((output_id, layer_surface));

    Ok(RenderState {
        gpu: None,
        renderer: renderer.clone(),
        display_ptr: SendDisplayPtr(display_ptr),
        raw_surface: SendDisplayPtr(raw_surface),
        render_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        render_worker: std::sync::Mutex::new(None),
        playback_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        pacer: std::sync::Arc::new(LivePacer::new()),
        current_bind: None,
        current_tex: None,
        width,
        height,
        current_width: 0,
        current_height: 0,
        video_playback: std::sync::Arc::new(crate::video::VideoPlayback::new()),
        hw_accel: crate::video::HwAccel::from_config(&config.video.hw_decode),
        preferred_gpu: config.video.preferred_gpu.clone(),
        preload_frames: clamp_preload_frames(config.video.preload_frames),
        max_fps: clamp_max_fps(config.daemon.max_fps),
        default_max_fps: clamp_max_fps(config.daemon.max_fps),
        scaling_mode: 0,
        current_effect: None,
        image_effects: effects_config,
        current_image_effects: None,
        last_wallpaper: None,
        last_wallpaper_source: None,
        pre_blank: None,
        blanked: false,
        gif_paused: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        shm_surface,
        shm_server: wayland_state.shm.wl_shm().clone(),
        shm_pool: SlotPool::new(INITIAL_SHM_POOL_BYTES, &wayland_state.shm).map_err(|e| {
            DaemonError::StartError(format!("shared-memory pool creation failed: {e}"))
        })?,
        shm_buffers: [None, None, None, None],
        shm_index: 0,
        shm_width: 0,
        shm_height: 0,
        cached_shm_image: None,
        shm_reaper: wayland_state.shm_reaper.clone(),
        gpu_surface_used: false,
        cached_video_texture: None,
        loop_video: config.wallpaper.loop_video,
    })
}
