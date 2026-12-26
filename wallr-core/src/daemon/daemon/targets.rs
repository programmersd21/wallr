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

