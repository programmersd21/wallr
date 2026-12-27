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
        // wallpaper.mute=false is not supported; video audio stays muted.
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

        // niri workspace switching is opt-in by environment: only niri
        // sessions export NIRI_SOCKET, everywhere else this is a no-op and
        // per-output wallpapers behave exactly as before.
        let workspace_overrides = std::sync::Arc::new(crate::niri::WorkspaceOverrides::new());
        if std::env::var_os("NIRI_SOCKET").is_some_and(|v| !v.is_empty()) {
            let niri_handle = tokio::runtime::Handle::current();
            crate::niri::spawn(
                niri_handle,
                self.config_path.clone(),
                socket_path.clone(),
                workspace_overrides.clone(),
            );
        }

        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty()) {
            let hyprland_handle = tokio::runtime::Handle::current();
            crate::hyprland::spawn(
                hyprland_handle,
                self.config_path.clone(),
                socket_path.clone(),
                workspace_overrides.clone(),
            );
        }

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
        let renderer_shared = renderer.clone();
        let workspace_overrides_shared = workspace_overrides.clone();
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
            let renderer_shared = renderer_shared.clone();
            let workspace_overrides = workspace_overrides_shared.clone();
            async move {
                match cmd {
                    IpcCommand::EffectsReload => {
                        let active_renderer = renderer_shared
                            .lock()
                            .ok()
                            .and_then(|renderer| renderer.clone());
                        if let Some(renderer) = active_renderer {
                            match tokio::task::spawn_blocking(move || {
                                renderer.reload_custom_effects()
                            })
                            .await
                            {
                                Ok(Ok(diagnostics)) if diagnostics.is_empty() => IpcResponse {
                                    success: true,
                                    message: Some("custom effects reloaded".into()),
                                },
                                Ok(Ok(diagnostics)) => IpcResponse {
                                    success: false,
                                    message: Some(format!(
                                        "some custom effects were not reloaded:\n{}",
                                        diagnostics.join("\n")
                                    )),
                                },
                                Ok(Err(error)) => IpcResponse {
                                    success: false,
                                    message: Some(format!("could not reload custom effects: {error}")),
                                },
                                Err(error) => IpcResponse {
                                    success: false,
                                    message: Some(format!("custom effect reload failed: {error}")),
                                },
                            }
                        } else {
                            match crate::effects::effects_dir().and_then(|directory| {
                                crate::effects::validate_directory(&directory)
                            }) {
                                Ok((count, diagnostics)) if diagnostics.is_empty() => IpcResponse {
                                    success: true,
                                    message: Some(format!(
                                        "validated {count} custom effect(s); GPU pipelines compile when selected"
                                    )),
                                },
                                Ok((_, diagnostics)) => IpcResponse {
                                    success: false,
                                    message: Some(format!(
                                        "custom effect validation failed:\n{}",
                                        diagnostics.join("\n")
                                    )),
                                },
                                Err(error) => IpcResponse {
                                    success: false,
                                    message: Some(format!("could not read custom effects: {error}")),
                                },
                            }
                        }
                    }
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
                         // wallpaper.mute=false is not supported; video audio stays muted.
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
                                    workspace_overrides.record_manual(name, &p.to_string_lossy());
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
                                    workspace_overrides.record_manual(
                                        name,
                                        &entry.path.to_string_lossy(),
                                    );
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
