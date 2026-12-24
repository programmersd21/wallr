# Wallr 0.10.0 stability audit

Source-reading audit of the 0.9.0 tree (no running daemon was used; every
verdict below rests on file:line evidence in the tree as audited). Status
legend: **CONFIRMED** = the described defect exists in the code as written;
**PARTIALLY CONFIRMED** = part of the claim is already handled and the rest
is real; **NOT REPRODUCIBLE / ALREADY FIXED** = the code already does the
right thing on that path (remaining gap, if any, is noted).

Line numbers refer to the tree at audit time (pre-fix).

## Phase 0 — worker architecture

### 1. Four blocking threads; Wayland + 3 animations starve later commands — CONFIRMED

- `wallr/src/bin/wallr-daemon.rs:33-36` builds a current-thread runtime with
  `max_blocking_threads(4)`.
- Wayland dispatch permanently occupies one: `wallr-core/src/daemon/mod.rs:3902-3916`
  (`spawn_blocking(move || loop { blocking_dispatch })`).
- Each animated output permanently occupies another:
  `daemon/mod.rs:1646-1679` (`spawn_transition` → `spawn_blocking(render_transition)`),
  and `render_transition` synchronously runs the unbounded `play_live`
  (`daemon/mod.rs:2027-2036`, loop at `:2258`) or `play_video`
  (`:2038-2046`, loop at `:2431`) for the life of the animation.
- 1 + 3 = 4 exhausts the pool. All later work queues on the same pool:
  wallpaper sets (`:1767-1790`), Blank (`:3660-3674`), Restore
  (`:3850-3873`), Reload (`:3110`, `:3143`), theme (`:3343-3363`).
  Tokio cannot cancel a queued blocking closure, so the 120 s IPC timeout
  (`wallr-core/src/ipc/mod.rs:25`) only drops the awaiting future; a stale
  queued task can still execute afterwards.
- There is no worker manager: no `WorkerManager` type exists anywhere in
  `wallr-core/src`, and the transition/Wayland `spawn_blocking` handles are
  dropped (`daemon/mod.rs:1665`, `:3902`), so those tasks cannot be joined,
  cancelled, or prioritized. `RenderState` owns no `JoinHandle`.

## Phase 1 — playback

### 2. Scheduler and decoder loop independently; wrap heuristics freeze a loop — CONFIRMED

- The scheduler clock is independent wall-clock time with modulo looping for
  reporting: `wallr-core/src/video/scheduler.rs:59-78`.
- The decoder loops independently on demuxer EOF (seek 0 + flush):
  `wallr-core/src/video/decoder.rs:1035-1041`. No shared loop counter links
  the two.
- `VideoPlayback::commit` builds the scheduler from header duration only:
  `wallr-core/src/video/playback.rs:130-135`.
- Wrap heuristics in `should_display` suppress near-end frames after a wrap
  (`scheduler.rs:145-150`) and backward-PTS frames once the clock passes them
  (`scheduler.rs:154-159`); a test codifies the wait-for-clock behaviour
  (`scheduler.rs:264-272`).
- `take_due_frame` returns immediately when the pending frame is not due
  without draining the decoder queue (`playback.rs:342-346`), so a frame held
  by a heuristic blocks everything behind it (bounded queue of 1–3 frames,
  `decoder.rs:355`, fills and the decode thread parks at `decoder.rs:892-904`).

### 3. Unknown duration becomes 3600 s — CONFIRMED

`decoder.rs:469-486`: when neither stream nor container duration is positive
and finite, the code substitutes `3600.0` with an explanatory comment,
instead of representing "unknown". `VideoError::UnknownDuration`
(`video/error.rs:57-58`) is never constructed. The fabricated hour drives
scheduler modulo and seek bounds (`scheduler.rs:37`, `:72-73`, `:104-105`).

### 4. GIF frames beyond the 32 MB cache cannot upload; opaque fast path never fills the cache — CONFIRMED

- Budget: `wallr-core/src/animated/mod.rs:22` (`CACHE_BUDGET = 32 MiB`).
  Raw frames are only inserted when the whole animation fits
  (`animated/mod.rs:176-178`, `:289-291`); zstd frames only while
  `cache_bytes + len <= CACHE_BUDGET` (`:295-298`). Frames beyond the budget
  stay uncached by design.
- Opaque fast path never caches: `animated/mod.rs:246-248` copies the frame
  to the canvas and jumps to `next_index += 1` (`:322`); all cache insertion
  (`:287-300`) and disposal (`:302-319`) live only in the compositing `else`
  branch. A fully opaque full-canvas GIF therefore leaves every cache slot
  `None` forever.
- Direct-upload path depends on the cache: the daemon's direct GIF upload
  calls `decompress_into` (`daemon/mod.rs:2197-2211`), which returns `false`
  for uncached frames (`animated/mod.rs:389-404`). On failure the loop keeps
  the old frame and retries every 2 ms without advancing
  (`daemon/mod.rs:2295-2303`) — an opaque GIF on that path freezes on the
  first frame needing upload. The non-direct path uses `frame_at`
  (`daemon/mod.rs:2242-2246`) and is unaffected, which is why this is
  width-dependent.
- Disposal methods are handled only in the compositing branch
  (`animated/mod.rs:302-319`: Previous restore, Background clear, Keep/Any
  no-op) and cached before disposal (`:284-287`), which is correct there.
  On the opaque path disposal is skipped; if a later sub-rectangle frame
  flips `opaque` to false (`:250-255`), the previous frame's disposal was
  never applied. Also `frame_at`'s uncached fallback returns the
  post-disposal canvas (`:377-383`), so budget-evicted frames with
  Background/Previous disposal can be returned in their disposed state.
- Adjacent bug: if zstd compression fails, raw canvas bytes are stored in
  the `Zstd` variant (`animated/mod.rs:293-294`), which later decompression
  will fail on (`:368-379`, `:397-401`).

### 5. Current animation stops before the new file loads — PARTIALLY CONFIRMED

Already fixed on the main paths: video prepares and validates the new
decoder before swapping (`daemon/mod.rs:1473-1492`, commit at `:1532-1534`);
GIF/static GPU decodes and uploads before stopping the old playback
(`:1574-1620`, stop at `:1596`).

Still real on the zero-duration SHM path: `daemon/mod.rs:1207-1209` bumps
the generation, notifies the pacer, and stops video playback **before**
`commit_static_shm` decodes the file (`:1211-1216`, decode at `:1286-1296`).
If the SHM commit then falls back (e.g. `try_lock` failure at `:1263-1265`),
the old animation was already stopped.

### 6. Missed wakeup on GIF resume can sleep 24 h — CONFIRMED

`LivePacer` (`daemon/mod.rs:866-902`) stores no predicate: `notify()` locks
and `notify_all()`s (`:880-883`); `wait_until()` locks and plain
`wait_timeout`s (`:887-900`). The paused-GIF path checks the `gif_paused`
atomic outside the pacer lock (`:2264`), then parks for 86 400 s
(`:2270`). Resume stores `false` then notifies (`:3096-3098`). If the
resume's `notify_all` lands between the atomic check and the waiter actually
sleeping, the notification is lost and the GIF sleeps up to 24 h (same gap
for generation-supersede notifies during a paused GIF). The comment at
`:893-899` acknowledges the 24 h case but no state is rechecked under the
lock.

### 7. No runtime software fallback when hardware negotiation fails — PARTIALLY CONFIRMED

Startup fallback exists: `build_decoder` tries Auto backends in order then
software (`decoder.rs:636-655`, `:674-680`) and explicit backends then
software (`:660-671`). But `build_decoder` is called exactly once before the
decode loop (`decoder.rs:728`); a mid-stream hardware failure (transfer
error at `:948-951`) only warns and skips the frame forever — no rebuild, no
`Failed` transition, no software reopen. `VideoError::HardwareDecoderFallback`
(`video/error.rs:36-37`) is never constructed in the pipeline.

### 8. `seek` blocks the only async thread — CONFIRMED

The Seek handler runs synchronously in the async IPC closure:
`daemon/mod.rs:3421-3425` locks the per-output tokio mutex and calls
`video_playback.seek(...)` inline. `VideoPlayback::seek` holds
decoder+scheduler+pending std mutexes across the blocking decoder seek
`playback.rs:190-211`, and `VideoDecoder::seek` blocks on `ack_rx.recv()`
with no timeout (`decoder.rs:1131-1150`, comment at `:1137-1140`). On the
current-thread runtime (`wallr-daemon.rs:33`) this freezes the sole async
thread — IPC accept, timers, signals — until the decoder acks. The video
render thread also stalls on the same std mutexes.

### 14. Mid-video size change breaks the scaler — CONFIRMED (non-NV12 path)

The scaler cache is keyed only on pixel format:
`decoder.rs:736-737` initializes `(scaler, scaler_src)`, and `convert_frame`
rebuilds only when `*scaler_src != Some(src_format)` (`decoder.rs:1563-1581`)
— never on width/height change. A same-format size change reuses a scaler
built for the old dimensions (`:1583-1587`); conversion errors are caught
and the frame skipped (`:984-988`), and because `scaler_src` still matches,
every later frame fails the same way. The NV12 branch bypasses the scaler
(`:1546-1562`) and is unaffected. Downstream texture recreation in
`play_video` (`daemon/mod.rs:2451-2480`) never sees frames if the decoder
drops them all.

### 15. Non-looping video polls every 2 ms forever — CONFIRMED

There is no "Ended" decoder state (`decoder.rs:40-47`). At EOS the decoder
thread just sleeps 50 ms and loops (`decoder.rs:1042-1047`).
`play_video` exits only on generation change, decoder `Failed`, or present
error (`daemon/mod.rs:2513-2516`); at EOS `time_until_next_frame…` returns
`None` (no pending frame, `playback.rs:272-275`) → `.unwrap_or(2ms)`
(`daemon/mod.rs:2517-2519`) → ~500 lock-heavy iterations/s holding the
render lock and a blocking-pool thread forever.

### 16. EOF never calls `send_eof`; delayed frames are discarded — CONFIRMED

There is no `send_eof()` call anywhere in `decoder.rs` (contrast
`theme/mod.rs:244`, which does call it). At packet EOF the loop drains
`receive_frame` into the void (`decoder.rs:1027-1031`): frames the decoder
still held (delayed/reordered) are overwritten/discarded instead of going
through PTS conversion, transfer, and the queue. Looping then reseeks and
flushes (`:1035-1041`); non-looping just sleeps (`:1042-1047`).

### 17. Pause discards a packet — CONFIRMED

The packet loop pulls the next `(stream, packet)` in the `for` header
(`decoder.rs:814`), drains control messages (`:819-834`), and if
`paused || pending_seek.is_some()` breaks (`:838-840`) — dropping the
already-pulled `packet` without `send_packet` (the only send is
`:851-854`). On resume a fresh `ictx.packets()` iterator continues past the
consumed-but-unsent packet: one packet is lost per pause transition landing
at that check. (For seek the same break is benign: seek flushes and
repositions. The already-decoded frame in the queue-full wait is *not*
discarded on pause — pause there only delays processing, `:896-903`.)

### 18. Failed hardware setup can leak the device context — CONFIRMED (pre-transfer paths)

`init_hw_device`/`init_vaapi_device` return a raw `*mut AVBufferRef` with no
RAII wrapper and there is no `av_buffer_unref` anywhere in `decoder.rs`
(`:507-546`, `:548-582`). Ownership transfers only at
`(*context.as_mut_ptr()).hw_device_ctx = device_ctx` (`:598-599`). Two leak
paths sit between creation (`:589`) and transfer: `Context::from_parameters`
failing (`:591-592`) and `hardware_decoder(...)` finding no match (`:594`)
both return `None` with the device context unreferenced. Post-transfer open
failure (`:618-621`) is presumably freed by FFmpeg's context free, but that
relies on FFmpeg ownership, not on any Rust guard in this codebase.

### Extras (Phase 1)

- **Missing-PTS fallback persists across loops — CONFIRMED.** Missing PTS
  falls back to `frame_index / 30.0` (`decoder.rs:1361-1367`); `frame_index`
  is never reset on loop wrap (`:1035-1041`) or seek (`:777-786`), so on
  loop 2+ the synthetic PTS continues past the duration and fights the
  scheduler's modulo clock (`scheduler.rs:72-73`, `:160`).
- **Hardware transfer errors only logged and skipped — CONFIRMED.**
  `av_hwframe_transfer_data` failure warns and `continue`s (`decoder.rs:940-951`):
  no retry, no counter, no state change. Persistent failure skips every HW
  frame forever (issue 7/15 amplifier). Conversion failures share the
  pattern (`:984-988`).
- **Full decoder queue vs pending frame — PARTIALLY CONFIRMED.** No hard
  circular deadlock: the queue-full wait polls stop/seek every 2 ms
  (`decoder.rs:867-904`) and the final push drops oldest
  (`push_bounded_video_frame`, `:283-305`). But `take_due_frame`'s early
  return (`playback.rs:342-346`) plus an unreachable pending PTS (missing-PTS
  across loops, fabricated 3600 s duration, wrap heuristics) is a real
  freeze/livelock: presentation stalls, the 1–3 frame queue stays full, and
  only seek/stop breaks it.
- **`VideoDecoder::drop` joins without a timeout — CONFIRMED.**
  `impl Drop` (`decoder.rs:1665-1674`) does `let _ = thread.join()` —
  unbounded. Drop often happens while holding `VideoPlayback`'s decoder
  mutex (`playback.rs:146-151`, `:155-167`), and `stop()` is called from
  async IPC/signal paths (`daemon/mod.rs:3377`, `:3034`), so a decoder stuck
  in an FFmpeg call freezes those callers.
- **Watchdog — CONFIRMED absent.** No stall detector exists in the video
  pipeline; the only mention is a stale comment at `daemon/mod.rs:2498-2500`.
  A decode thread alive but producing nothing is polled every 2 ms forever
  (issue 15). The only frame-wait timeout is startup-only
  (`playback.rs:98-112`, 5 s from `daemon/mod.rs:1481-1483`).

## Phase 2 — rendering and outputs

### 9. `center` behaves like `fit` — CONFIRMED

The enum maps correctly (`wallr-common/src/types.rs:14`;
`daemon/mod.rs:3266`), and CPU sizing treats center as native-size
(`renderer/mod.rs:1153` returns original dimensions). But shader
`center_uv` (`wallr-core/shaders/effects.wgsl:128-138`) computes
`scale = min(screen/image ratios)` — contain/fit scaling — not native 1:1.
Small images are upscaled until one dimension touches the screen; large
images are downscaled until they fit. Visually identical to `fit_uv`
(`effects.wgsl:108-120`).

### 10. `fit` and `center` smear edge pixels — CONFIRMED

All samplers use `ClampToEdge` (`renderer/mod.rs:438`, `:449`, `:459`).
`fit_uv`/`center_uv` intentionally produce UVs outside `0..1`
(`effects.wgsl:106-107` comment admits clamp paints the border), and the
fragment shader never checks for out-of-range UVs before sampling; several
effects additionally clamp UVs (`effects.wgsl:401` et al.). The black
render-pass clear (`renderer/mod.rs:1039-1042`) is overwritten by the
fullscreen fragment. Result: smeared edge pixels instead of black bars.

### 11. Resolution changes do not redraw or resize — CONFIRMED

`update_output` reconfigures the wgpu surface and updates
`RenderState.width/height` (`daemon/mod.rs:698-787`) but does not re-run the
wallpaper set, redraw a completed static frame, recreate SHM buffers, bump
the playback generation, or wake live players. Completed static wallpapers
have no render loop left to present at the new size; SHM wallpapers show
the old buffer scaled by the viewport; live loops keep stale
`CommitData.width/height` (also in their Outdated/Lost reconfigures,
`:2337`, `:2553`). If the output is still in pending-restore, the resize
task finds no map entry (`:754-759`) and even the size update is lost.

### 12. Rotated monitors keep unrotated dimensions — CONFIRMED

`OutputInfo` (`daemon/mod.rs:99-105`) has no transform field. New/updated
outputs take `mode.dimensions` directly (`:630-633`, `:708-710`) without
swapping width/height for 90°/270° orientations, `transform_changed` is an
empty stub (`:192-199`), and no `set_buffer_transform` call exists.
Normal/180°/270°/flipped/flipped-rotated transforms are all unrepresented.

### 13. A timeout can leave the last transition frame unfinished — CONFIRMED

In `render_transition`, `progress` is computed before `render_frame`, and
`if progress >= 1.0 { break; }` (`daemon/mod.rs:1987-1989`) runs **before**
`TimedOut`/`Outdated`/`Lost` handling (`:1990-2017`). A timeout on the final
iteration (mapping at `renderer/mod.rs:1010-1015`) exits without presenting
the progress-1.0 frame or reconfiguring. With a stalled compositor,
wall-clock progress still advances, so a late timeout is especially likely
to be the final iteration. A render error likewise breaks (`:1980-1985`).

### Phase 2 extras

- **Fractional scale: PARTIALLY CONFIRMED.** Buffer scale is set once at
  creation (1 with viewporter, else integer `scale_factor`;
  `daemon/mod.rs:3960-3970`, `:4071-4078`); `scale_factor_changed` is empty
  (`:184-191`), `update_output` records integer scale changes without
  calling `set_buffer_scale`, and there is no `wp_fractional_scale_v1`
  handling. The daemon itself warns fractional outputs fall back to integer
  scaling without viewporter (`:2862-2866`).
- **Hotplug: present with gaps.** Create/destroy paths exist
  (`daemon/mod.rs:609-689`, `:792-859`), but layer-shell `closed()` is empty
  (`:596`), creation failure is only logged with no retry (`:685-687`), and
  hotplugged outputs use the startup config snapshot (§21).
- **Suspend/resume: no explicit handling.** No SIGSTOP/SIGCONT/logind
  handling; occluded surfaces map to timeout (`renderer/mod.rs:1013-1015`)
  and loops retry/sleep. On resume there is no forced redraw for completed
  static wallpapers.
- **Surface lost reconfigures; device lost does not rebuild.** The shared
  renderer is created once and cached (`daemon/mod.rs:2912`, `ensure_gpu`
  at `:1086-1108` reuses it forever); no `on_uncaptured_error`/device-lost
  callback exists. After first GPU presentation `gpu_surface_used` stays
  true (`:1236`), disabling the SHM fallback (`:1211`).
- **Temporary allocations: mostly bounded.** Static decode (512 MiB) and
  texture (256 MiB) caps at `renderer/mod.rs:6`, checked multiplication at
  `:1103`; SHM cache ~4 MiB (`daemon/mod.rs:1727`); GIF working-set limits
  (`animated/mod.rs:25`); IPC bounds (`wallr-common/src/ipc.rs:6`).
  Remaining unbounded reads: config load (`wallr-common/src/config.rs:348`
  `read_to_string`), history load (`history/mod.rs:69` `fs::read`), mask
  cache get (`mask/mod.rs:151`). GPU→CPU→GPU transfer cost was not measured
  in this audit (see release gate).

## Phase 3 — state, config, storage

### 19. Set after `blank` leaves the output marked blank — CONFIRMED (GPU path)

Blank saves `pre_blank` and sets `blanked=true` (`daemon/mod.rs:3665-3671`).
The SHM set path clears `blanked` (`:1226`), but the GPU path
(`:1234-1244`) never clears `blanked`/`pre_blank`, and the Preview handler
doesn't either. Consequences: output stays marked blank (idempotent-set is
disabled by `!self.blanked` at `:1177`), a second Blank silently no-ops
(`:3662-3664`, still reporting success), and Restore replays the saved
`pre_blank` instead of the newest wallpaper (`:3852-3870`). Also: blank
state is not persisted, an empty pre-blank path (`unwrap_or_default()`,
`:3666`) makes Restore fail without clearing `blanked` (`:3864`), and a
reload on a blanked output redraws from the deleted blank temp PNG.

### 20. Restart loses scaling mode and FPS overrides — CONFIRMED

Persistence stores only the raw path (`daemon/mod.rs:1871-1874` writes path
bytes; `:1909-1912` writes just last/previous paths). Restore hardcodes
`scaling_mode=0` (Fill), fade effect, zero duration (`:1683-1694`).
Per-set FPS is memory-only (`:3277-3282`); new states reinit from config
(`:4007-4009`, `:4111-4113`). A restart restores neither the scaling mode
nor the last per-wallpaper FPS.

### 21. Reload ignores `loop_video`, `preferred_gpu`, default FPS — CONFIRMED

Reload applies only `preload_frames`, `daemon.max_fps`, `hw_decode`
(`daemon/mod.rs:3134-3137`, `:3171-3173`). It never updates `loop_video`
(creation `:4031`, use `:1480`), `preferred_gpu` (creation `:4005`, use
`:1102`), or `default_max_fps` (creation `:4008`) — so the next FPS-less
Preview restores the stale default (`:3280-3281`). The hotplug snapshot
`DaemonHotplug.config` (`:2976-2982`) is fixed at startup, so hotplugged
outputs also miss reload changes. (Current decoders bake `loop_video` in
at prepare time, `playback.rs:92`, so even the field alone would only
affect the next commit.)

### 22. Global pause misses `restore` and `blank` wallpapers — CONFIRMED

The global `paused` flag is checked only in Preview (`daemon/mod.rs:3227-3232`)
and Status (`:3391`). Blank (`:3608-3697`), Restore (`:3824-3897`), and
HistoryRestore (`:3745-3823`) never apply it; a Restore of a video installs
a fresh unpaused decoder/scheduler (`playback.rs:130-135`) and plays despite
global pause. Per-output pause is likewise not inherited by workers created
through these paths.

### 23. Stdin wallpapers enter history, then the file is deleted — CONFIRMED

The CLI stages stdin to `/tmp/wallr-stdin-{pid}-…`
(`wallr/src/main.rs:137-164`), sends Preview, then deletes the file right
after the IPC round trip (`main.rs:389-393`). Before returning, the daemon
persists that temp path as last wallpaper (`daemon/mod.rs:3295-3299`) and
records it in history (`:3301-3310`). Restart-restore then reads a dead
path and falls back to previous (`:1685-1715`); HistoryRestore later fails
on the missing file (`:3779-3786`). The detached theme task validates the
same path (`wallr-core/src/wallpaper/mod.rs:198-207`) — a race with the
CLI's deletion. (Current display usually survives: static is uploaded
during the awaited set, GIF is an in-memory snapshot
`animated/mod.rs:97-101`, video holds an open fd.) Also: a failed staging
write leaves the partial temp file behind (`main.rs:160`).

### 24. `wallpaper.default`, `wallpaper.monitors`, `mute` are unused — CONFIRMED

The schema defines all three (`wallr-common/src/config.rs:32-42`,
`MonitorConfig` at `:91-96`) but nothing reads them: startup restore uses
persisted state files only (`daemon/mod.rs:1683-1716`), no consumer of
`config.wallpaper.monitors` exists anywhere, and `mute` has no read site —
audio packets are demuxed and ignored (`decoder.rs:843-846`), so muting is
hard-coded by omission. Docs nevertheless promise all three
(`docs/config-reference.md:8-12`, `docs/video-wallpaper.md:27-28`).

### 25. Identical fallback monitor names overwrite each other — CONFIRMED

Name resolution falls back to description, then `"{make} {model}"`
(`daemon/mod.rs:635-649`) — identical monitors collide. Render states are
keyed by that name and inserted unconditionally (`:2954` at startup, `:590`
on hotplug); the second insert overwrites the first, making it unreachable
via IPC. The initial `output-{id}` name (`:619`) is unique but the fallback
replaces it. The name is also used unsanitised as a state filename
component (`:1822`).

### 26. Renamed outputs keep the old key — CONFIRMED

`update_output` resolves a new name into `info.name` only (`daemon/mod.rs:713-741`).
It never renames the `render_states` key or `output_lifecycles[id].name`
(set at `:675-682`, `:2955-2962`), and pure renames are excluded from the
`changed` flag (`:744-746`). IPC keeps targeting the old name, and the
resize lookup by the **new** name (`:754-759`) silently misses.

### 27. `config set` cannot repair a broken default config — PARTIALLY CONFIRMED

Missing-file creation works (explicit-`-c` load errors are swallowed for
`config set`, `main.rs:289-300`; absent file materializes defaults,
`main.rs:442-446`). But: a broken **default-path** config still fails
before reaching `config set` (leniency requires explicit `-c`); an existing
syntactically corrupt YAML re-parses with `?` and no fallback
(`main.rs:442-443`); a partial file missing a key cannot be repaired
because `set_config_value` bails on unknown intermediate/final keys
(`main.rs:26-47`); and the write is a non-atomic `std::fs::write`
(`main.rs:455`) with no post-edit typed validation.

### Phase 3 extras

- **Atomic writes: present except `config set`.** History
  (`history/mod.rs:94-136`), wallpaper state (`daemon/mod.rs:1861-1885`),
  and mask cache (`mask/mod.rs:167`) all use temp + fsync + rename.
- **History bounds: partial.** Per-monitor entry limit is enforced on
  record (`history/mod.rs:170`, default 50 at `config.rs:197`), but load
  does not prune to the current limit, monitor count is unbounded, and
  `HistoryStore::load` reads the whole file (`history/mod.rs:68-91`) — no
  streaming. `HistoryList` builds one joined message that can exceed the
  client's 1 MiB response bound (`daemon/mod.rs:3699-3722`).
- **Theme cache unbounded.** Entries under `~/.cache/wallr/theme` are never
  pruned (`theme/mod.rs:75-93`), unlike the mask cache (`mask/mod.rs:236`).
- **Panic in history path resolution — CONFIRMED.**
  `HistoryStore::default_path()` calls `.expect()` on `dirs::cache_dir()`
  (`history/mod.rs:59-64`); daemon startup calls it directly
  (`daemon/mod.rs:2994`). Same pattern in `MaskCache::default()`
  (`mask/mod.rs:121`). Other subsystems fall back to temp paths.
- **File locks on the async thread — CONFIRMED.** `HistoryFile::lock` is a
  blocking `flock(LOCK_EX)` (`history/mod.rs:302-311`) and save fsyncs
  (`:122-124`); async IPC handlers call lock/load/save inline (Preview
  `daemon/mod.rs:3301-3305`, HistoryList `:3699`, HistoryClear `:3729`,
  HistoryRestore `:3751-3754`, `:3794-3798`) on the current-thread runtime.
  `persist_wallpaper` (fsync writes) is likewise called inline in async
  handlers (`:3295`, `:3789`). While waiting on another process's flock,
  the daemon's sole async thread stalls.
- **Theme cache invalidation by content hash: missing for theme frames.**
  `theme_cache_key` hashes path + mtime-nanos + size (`theme/mod.rs:138-156`)
  and reuse trusts `dest_mtime >= src_mtime` (`:96-110`); same-size content
  replaced with a restored mtime reuses the stale frame. (Mask cache does
  hash content, `mask/mod.rs:89`.)
- **Stale theme job can overwrite a newer selection — CONFIRMED (partially
  mitigated).** The generation check happens once at task start
  (`daemon/mod.rs:3344`); a job already past the check runs to completion
  concurrently with a newer job and can finish last. Generation is also
  assigned only after rendering (`:3326-3327`), so concurrent Previews can
  get generations out of order.
- Latent panics on runtime-adjacent input: `clamp_max_fps(Some(fps)).unwrap()`
  at `daemon/mod.rs:3278` panics for `fps=0` (currently unreachable only
  because IPC validation rejects 0, `wallr-common/src/ipc.rs:220-224`);
  `LivePacer` lock `.unwrap()`s (`daemon/mod.rs:881`, `:888`) unlike the
  poison-recovering locks elsewhere. Release builds use `panic = "abort"`
  (`Cargo.toml:27`), so any of these aborts the daemon.
- No `todo!()`, `unimplemented!()`, placeholders, or disabled tests exist
  in production code; production `unwrap`/`expect` total 13 sites, all
  internal invariants or the environment assumptions above
  (`daemon/mod.rs` ×9, `theme/mod.rs:316`, `decoder.rs:1585`,
  `history/mod.rs:61`, `mask/mod.rs:121`).

## Phase 4 — hooks, themes, errors

### 28. Single-word reload entry gets SIGUSR2 — CONFIRMED

`run_reload_list` treats any entry without a literal space as a process
name and runs `pkill -SIGUSR2 <entry>` (`theme/mod.rs:479-501`, esp.
`:484-492`). A single-word executable/script intended to be *run* is never
executed; tabs are not recognised as separators; for processes with the
default SIGUSR2 disposition this terminates rather than reloads the target.

### 29. `hooks.before` runs after the change — CONFIRMED (daemon path)

Inside the engine the order is deliberate (`wallpaper/mod.rs:163-196`:
before → validate → theme → reload → after). But daemon Preview renders,
persists, and records first (`daemon/mod.rs:3283-3313`) and only then
spawns the detached engine task (`:3343-3363`), so `before` hooks fire
after the wallpaper is already visible — and after the IPC success response
is sent (`:3364`). A before-hook failure therefore cannot fail the set.

### 30. Hook timeout can leave children alive — PARTIALLY CONFIRMED

Process-group handling exists: `wait_with_timeout` does `setpgid` and
`killpg(SIGKILL)` on timeout (`theme/mod.rs:503-541`), used by hooks
(`:466`), reload (`:497`), and providers (`:366`, `:390`, `:409`). The race:
`setpgid` is called from the parent **after** `spawn()` (`:512-518` vs
spawn at `:465`), so descendants forked before the move stay in the
daemon's group and escape `killpg`. Return values are ignored, background
grandchildren of a hook that exits successfully are never cleaned up, and
the `which` invocation in `check_provider_available` (`:430-436`) has no
timeout or group at all. The existing test (`:625-633`) only proves a
direct `sleep` is killed.

### 31. Hook, theme, and reload failures are hidden — CONFIRMED

- Providers discard stdout/stderr (`theme/mod.rs:355-356`, `:386-387`,
  `:405-406`); failures collapse to generic `NonZeroExit` (`:367-371`).
- `run_reload_list` drops spawn errors, timeouts, and exit statuses and
  always returns `Ok` (`theme/mod.rs:493-500`); daemon Reload reports
  success even if every reload command failed (`daemon/mod.rs:3143-3161`
  only surfaces engine construction errors).
- Preview returns success before detached theme/hooks run
  (`daemon/mod.rs:3364-3367`); job failure is only `tracing::warn!`
  (`:3356-3362`), and auto-started daemons have stdio nulled
  (`main.rs:326-330`), so warnings may be invisible. CLI then exits 0
  (`main.rs:394-395`).
- Persist/history failures in Preview are warning-only
  (`daemon/mod.rs:3295-3310`) while HistoryRestore inconsistently fails the
  IPC response for the same class of failure (`:3788-3803`).
- Error hooks are best-effort with results ignored (`wallpaper/mod.rs:190-194`).

### 32. Slow theme jobs stall commands — CONFIRMED (no bounded queue)

Theme work is detached via `spawn_blocking` (`daemon/mod.rs:3343`) with a
generation check at start (`:3344`), so it doesn't block the Preview
response directly. But there is no bounded replacement queue: every
successful Preview enqueues another closure retaining config/path clones;
rapid switches accumulate arbitrarily many queued tasks that compete for
the 4-thread pool already exhausted by issue 1. Reload IPC awaits its
reload-command task before responding (`:3143-3146`) — sequential 15 s
entries stall reload for `15s × entries`. Synchronous flock/fsync history
work on the async thread (§ Phase 3 extras) is a further stall path.

### 33. `restore` and history restore skip themes — CONFIRMED

Only Preview launches theme/hook work (`daemon/mod.rs:3320-3368`).
HistoryRestore (`:3745-3823`), Restore (`:3824-3897`), and startup/hotplug
restore (`:1683-1716`) never bump `theme_gen` nor run hooks/theme/reload
for the restored file — and don't cancel a pending Preview theme job,
which may then apply the wrong wallpaper's theme. Consequence: after a
history restore, generated themes correspond to the previous Preview image.

## Phase 5 — tests, CI, docs (as found)

- **Tests:** 133 runnable tests, all unit/in-module; no `tests/` directory,
  no doctests, no benches, no ignored/disabled tests. Two tests silently
  skip when their fixture precondition is absent: the offscreen wgpu render
  without an adapter (`renderer/mod.rs:1204-1219`) and the real-ffmpeg seek
  test without the `ffmpeg` CLI (`decoder.rs:1780-1783`; CI installs dev
  libraries, not the CLI). Fixture generation is the dominant pattern
  (in-memory GIFs via the `gif` crate, tempdirs, fake sysfs); exactly one
  helper generates video with the ffmpeg CLI (`decoder.rs:1819-1846`).
- **CI path filters omit `flake.nix`/`flake.lock`** in both push and PR
  lists (`.github/workflows/ci.yml:7-37`), so flake-only changes — including
  the version bump CI itself checks at `ci.yml:106` — trigger no CI. The
  version `0.9.0` is additionally hard-coded at `ci.yml:107` and
  `publish.yml:9`. No headless-compositor smoke test exists; no job builds
  the flake.
- **APNG accepted but not animated — CONFIRMED.** `.apng` is classified as
  an animated image only to skip the SHM still fast path
  (`daemon/mod.rs:1191-1196`); `AnimatedImage::decode` is GIF-only and
  returns `Ok(None)` for APNG (`animated/mod.rs:132-142`), so APNG falls
  through to a single-frame still decode (`daemon/mod.rs:1583-1592`) with
  no documentation anywhere.
- **`scripts/soak.sh` does not exist**; no long-duration endurance script
  exists in the repo.
- Docs/version state at audit time: workspace consistently 0.9.0
  (`Cargo.toml:6`, `flake.nix:32` hard-coded separately, `CHANGELOG.md:3`);
  MSRV 1.90 and SCTK 0.21 aligned and CI-enforced. Known doc/code mismatches
  beyond issue 24: `matugen.wait` serde default is `false` when a `matugen:`
  section omits it (`wallr-common/src/config.rs:124-125`) despite docs and
  `Default` saying true; `docs/effects-reference.md` overpromises `random`,
  `any` aliases, and a `--angle` example that is a no-op for that effect;
  `scripts/benchmark-wallpapers.sh:488` gates its GIF round on
  `samples/extra.gif`, which does not exist, and the committed benchmark
  report is truncated mid-section.

## Summary

| # | Verdict | # | Verdict |
|---|---|---|---|
| 1 | CONFIRMED | 18 | CONFIRMED (pre-transfer leaks) |
| 2 | CONFIRMED | 19 | CONFIRMED |
| 3 | CONFIRMED | 20 | CONFIRMED |
| 4 | CONFIRMED | 21 | CONFIRMED |
| 5 | PARTIALLY CONFIRMED (SHM path) | 22 | CONFIRMED |
| 6 | CONFIRMED | 23 | CONFIRMED |
| 7 | PARTIALLY CONFIRMED (runtime) | 24 | CONFIRMED |
| 8 | CONFIRMED | 25 | CONFIRMED |
| 9 | CONFIRMED | 26 | CONFIRMED |
| 10 | CONFIRMED | 27 | PARTIALLY CONFIRMED |
| 11 | CONFIRMED | 28 | CONFIRMED |
| 12 | CONFIRMED | 29 | CONFIRMED |
| 13 | CONFIRMED | 30 | PARTIALLY CONFIRMED (spawn race) |
| 14 | CONFIRMED (non-NV12) | 31 | CONFIRMED |
| 15 | CONFIRMED | 32 | CONFIRMED |
| 16 | CONFIRMED | 33 | CONFIRMED |
| 17 | CONFIRMED | | |

Extras: missing-PTS persistence CONFIRMED; HW-transfer-error handling
CONFIRMED absent; queue-vs-pending PARTIALLY CONFIRMED (livelock, not hard
deadlock); decoder `Drop` unbounded join CONFIRMED; watchdog CONFIRMED
absent; fractional scale PARTIALLY CONFIRMED; suspend/resume handling
absent; device-lost rebuild absent; APNG CONFIRMED not animated.
