# changelog

## [0.13.0] - 2026-12-27

### added

- custom WGSL transition effects: drop a `.wgsl` fragment shader (`fs_main`)
  into `$XDG_CONFIG_HOME/wallr/effects/` and select it by filename with
  `--effect <name>`. no manifests, no rebuild. see `docs/custom-effects.md`
  and the working examples in `samples/effects/`.
- `wallr effects list`, `wallr effects validate <file>` and
  `wallr effects reload`. reload recompiles custom shaders in the running
  daemon; a shader that fails to compile keeps its previous working pipeline
  and reports diagnostics instead of interrupting playback.

### added

- per-workspace wallpapers on niri and hyprland: assign a wallpaper per
  workspace and wallr switches automatically on activation (niri event
  stream; hyprland socket2 events with authoritative monitor queries).
  matched by name or id. inert on other compositors. see
  `docs/workspace-wallpapers.md`.
- monitor-aware video scaling: decoded frames are downscaled decoder-side
  to the target output size before queueing/upload, so a 4k source on a
  1080p monitor costs 1080p frame memory. aspect preserved, never upscaled.

### performance

- workspace switching is instant and cheap: hyprland fast-path events skip
  the monitors re-query, config assignments are mtime-cached, and applies
  use zero-duration sets (theming still follows each workspace wallpaper).
- video frame queues are now capped at 128 MiB of decoded data per decoder
  (byte-checked before a frame is accepted), down from 256 MiB, with the
  memory accounting documented in `docs/video-wallpaper.md`.
- the theme worker thread now starts lazily on first use instead of at
  daemon startup, trimming idle thread and stack overhead for daemons that
  only display static wallpapers.

## [0.12.0] - 2026-12-26

### fixed

- stale theme-worker completions can no longer overwrite status from a newer wallpaper request.
- scheduler resume accounting now uses the same injected monotonic clock as playback position calculations, with deterministic coverage for repeated pause/resume cycles.
- frames without presentation timestamps now use the stream's nominal frame interval, preventing fallback-timeline drift on non-30-fps media.
- video integration fixtures now fail with diagnostics when FFmpeg is unavailable or fixture generation fails instead of silently skipping coverage.

### build

- stable and MSRV CI jobs install the FFmpeg command-line tool required by video integration tests.
- Nix package checks are enabled so the package build runs the workspace test suite, with the FFmpeg CLI available to integration fixtures.
- Nix builds include zstd development metadata required by `zstd-sys`.
- workspace crate and Nix package versions are aligned at 0.12.0.

### changed

- wallpaper benchmark output reports measured latency and resource values without declaring an overall winner. Failed runs do not replace the last successful report.

### documentation

- documented the ffmpeg-next 9.1.0 upstream FFmpeg 9.0/9.1 build matrix, wallr's pinned FFmpeg 9.0 release toolchain, and the FFmpeg CLI requirement for integration tests.
- added a 0.12.0 release-readiness checklist separating completed CI validation from outstanding Nix and real-compositor testing.
- standardized the local endurance check on a 2-hour default with 30-second sampling; 4 hours is optional for major playback changes.

## [0.11.0] - 2026-12-25

### fixed

- FFmpeg decoder input and output errors now distinguish `EAGAIN`, drained
  EOF, invalid packet/frame data, and fatal failures. Packets remain owned by
  the decoder loop while output is drained, and contradictory no-progress
  states fail with an error instead of retrying forever.
- loop duration now tracks decoded timestamps even when the configured fps cap
  skips frames, preventing the loop timeline from ending early.
- video playback waits for frame and queue changes instead of polling at a
  fixed 2 ms interval while idle or under backpressure.
- video startup and recovery wait for the first decoded frame through queue
  notifications instead of waking every 5 ms.
- the soak script exits with failure when a required wallpaper or IPC
  operation fails.

### changed

- removed FFmpeg software-resampling support and its build requirements; wallr
  does not use audio resampling.
- documented current multi-output resource sharing and the limits of sharing
  video decoders across independently scheduled outputs.

## [0.10.0] - 2026-12-24

### changed

- video scheduling uses a monotonic timeline and represents unknown duration without inventing a one-hour duration.
- decoder loop timestamps remain continuous; EOF drains delayed frames, and pause preserves an already-read packet.
- decoder scaler resources are rebuilt when frame dimensions or pixel format change.
- hardware device contexts use RAII ownership.
- GIF playback no longer loses a resume or replacement notification while entering its paused wait.
- GIF frames beyond the cache budget and opaque fast-path frames now remain uploadable.
- ended non-looping video decoders now park until control input instead of polling.
- setting a wallpaper after blanking clears the output's blank state.
- center scaling now uses native pixels, and fit/center margins render black.
- output resize now reapplies the active wallpaper at the new dimensions.
- failed static image preparation no longer stops the current animated wallpaper.
- APNG files now report that animated APNG playback is unsupported.
- `wallr config set` can repair malformed configuration while preserving a backup.
- implicit reload signals are limited to Waybar; other targets require an explicit command.
- timed-out hook and theme commands start in an isolated process group for cleanup.
- explicit reload command failures are returned instead of being silently discarded.
- transition completion retries a timed-out final frame until it is presented.
- restore and history restore preserve the daemon-wide pause state for video and GIF playback.
- config reload updates active video loop policy and the default FPS while preserving explicit FPS overrides; changing an initialized GPU still requires restart.
- duplicate output names are disambiguated, and output renames rekey daemon state.
- stdin wallpapers use a durable, size-bounded cache so history and restore keep working after the client exits.
- startup applies `wallpaper.monitors` and `wallpaper.default` when no saved wallpaper exists; unsupported audio unmute requests are reported.
- theme jobs use a dedicated worker with a single replaceable pending request.
- render and live-playback loops run outside Tokio's bounded blocking pool.
- decoder teardown now waits up to two seconds before detaching a stalled FFmpeg worker.
- repeated hardware-frame transfer failures reopen playback with software decoding and update the reported active backend.
- visible video playback detects prolonged frame stalls and retries decoder startup with bounded backoff before reporting failure.
- output transform changes update buffer orientation and dimensions; integer scale changes resize and redraw the active wallpaper.
- fractional output scaling uses the compositor's preferred scale with `wp_fractional_scale_v1` and `wp_viewporter`, when available.
- transition rendering uses one replaceable task per output instead of spawning an unbounded thread for each update.
- Wayland event dispatch runs on an owned OS thread, outside Tokio's blocking pool.
- `scripts/soak.sh` cycles media and records process resource counts and per-output playback state.
- `wallr ipc status` reports the latest post-apply hook or theme failure for the current wallpaper.
- seek acknowledgements have a five-second bound and stale timed-out seeks are rolled back.
- `hooks.before` now runs before wallpaper rendering, and a failed hook aborts the change.
- restore and history restore now run the same hooks and theme pipeline as wallpaper changes.
- output scaling mode and video FPS cap are restored after daemon restart.

## [0.9.0] - 2026-12-22

### added

- wallpaper history is saved per monitor with timestamps and a configurable
  `history.limit`. `wallr history` lists entries; `wallr history restore`
  restores one; `wallr history clear` removes them.
- added the `liquid_glass`, `cross_zoom`, `rgb_glitch`, `liquid_warp`,
  `light_sweep`, `mosaic_dissolve`, `ripple_wipe`, `doorway`, `swirl`,
  `pixelize`, `tracing`, `character_trace`, and `colony` transitions.
- image effects now apply brightness, contrast, saturation, gamma, blur,
  grayscale, sepia, and vignette settings to image, gif, and video wallpapers.

### fixed

- updated `ffmpeg-next` to 9.1.0 and `ffmpeg-sys-next` to 9.1.1.
- history updates now use a process-shared lock, so concurrent wallpaper
  changes do not overwrite one another's entries.
- `daemon.max_fps: 0` disables the cap as documented; values above 240 are
  rejected when the config loads or reloads.
- video timestamp comparisons and long-running gif loop timing no longer
  narrow large values before doing arithmetic.
- failed gif staging-buffer maps keep the current frame instead of unwrapping
  a failed gpu operation.

## [0.8.12] - 2026-11-08

### fixed

- static wallpaper commits are flushed to the wayland compositor so saved
  backgrounds appear on daemon startup without waiting for another event.
- release metadata, crate documentation, and nix package version are aligned
  with the release version. the v0.8.11 release failed tag verification because
  its workspace version was still 0.8.10; no release binary was built.

### docs

- documented startup restoration and the release preparation checklist.

## [0.8.10] - 2026-10-31

### fixed

- unknown or zero video durations no longer break timestamp scheduling.

### changed

- readme license badge now uses a dark color.

## [0.8.9] - 2026-10-31

### fixed

- gif global colour table parsing now respects the global colour table flag.
- gif frames are cached before disposal is applied.
- gif animation restart resets canvas and previous-frame state.
- extension checks for animated wallpapers are case-insensitive.
- gpu adapter names can be used directly in configuration.

### tests

- added gif colour-table and disposal regression coverage.
- added gpu selection deserialization tests.

## [0.8.8] - 2026-10-30

### fixed

- failed and superseded seeks no longer leave the decoder treating the request
  as permanently pending.
- seek completion is acknowledged by request generation; caller-side timeouts
  can no longer let an abandoned seek execute later.
- successful seeks clear queued frames before reporting completion.
- seek timestamps remain in ffmpeg AV_TIME_BASE microseconds.
- initial presentation timestamps are normalized from the stream start time.

### tests

- added real ffmpeg seek tests covering beginning, middle, near-end, failed
  seeks and recovery.
- added playback seek error tests and queue budget tests.

## [0.8.7] - 2026-10-29

### fixed

- ffmpeg seek timestamps now use AV_TIME_BASE microseconds.
- failed decoder seeks are reported instead of appearing successful.
- video frame queues enforce a 256 mib total byte budget in addition to
  their frame-count limit.

### tests

- added seek timestamp conversion and overflow tests.
- added bounded video frame queue tests.

## [0.8.6] - 2026-10-27

### fixed

- monitor listing and current-output selection are now deterministic.
- invalid effect origins, directions, and numeric parameters are rejected
  before wallpaper state changes.
- wallpaper source validation was renamed to describe its actual role.
- static decode limits are covered by regression tests.

### tests

- added regression tests for deterministic monitor targets, effect validation,
  and static decode validation.

## [0.8.5] - 2026-10-27

### fixed

- same-path wallpaper replacements are no longer treated as no-ops when the
  source file changes.
- `wallr doctor` exits with status 1 when a diagnostic check fails.

### tests

- added regression tests for wallpaper source identity and doctor exit status.

## [0.8.4] - 2026-10-26

### fixed

- `WallpaperEngine::set_wallpaper` no longer runs blocking hook/theme work on
  the async executor thread.
- `WallpaperEngine::apply_wallpaper` no longer reports success while only
  checking file existence; wallpaper state validation remains explicit.
- gpu adapter enumeration is shared between detection and selection.

### changed

- unsafe wayland handle wrappers now document their lifetime invariants.

the format follows [keep a changelog](https://keepachangelog.com/en/1.1.0/),
and versions follow [semantic versioning](https://semver.org/).

## [0.8.3] - 2026-10-21

### added

- added a linux helper to build the pinned static ffmpeg toolchain used by
  release binaries.

### changed

- both benchmark scripts support dynamic ffmpeg by default or static ffmpeg via
  `BENCHMARK_FFMPEG_LINKAGE=static`, and record the verified linkage. the
  wallpaper benchmark resets both daemons before timed switches and reports
  rss change after the workload.
- fill-mode static images are center-cropped to output dimensions before
  `wl_shm` presentation, avoiding gpu promotion for that case.

### performance

- shared-memory buffer cleanup now wakes only after a static commit and reaps
  pools after a quiet interval instead of polling continuously.
- shared-memory buffers remain bounded while allowing short switch bursts.

## [0.8.2] - 2026-10-21

### changed

- raised the minimum supported rust version to 1.90 and updated shader
  validation to naga 30, matching wgpu.
- `wallr-daemon` now has direct options and its own help screen. `wallr daemon`
  remains available and starts it as a foreground service.
- wallpaper auto-start launches `wallr-daemon` directly.
- cli, configuration, video, benchmark, and architecture documentation has
  been shortened and updated to match the current commands and behavior.

### performance

- `wallr config path` prints the selected path without loading configuration or
  creating an async runtime.
- daemon help and version requests are parsed before the runtime is created.
- the daemon blocking worker pool is capped at four threads to bound transient
  work under command bursts.

### fixed

- `--max-fps` now rejects values outside the supported 1 to 240 range in both
  daemon command forms.
- `wallr set --fps` now validates the same 1 to 240 range before sending a
  wallpaper request.
- the release ffmpeg cache key no longer changes with unrelated workflow edits.
- the wallpaper benchmark now starts the daemon with its current cli.

## [0.8.1] - 2026-10-20

### fixed

- release builds now check out and verify the exact tagged commit. manual
  releases require an existing tag and cannot create one from a branch.
- static ffmpeg verification checks `wallr-daemon`, the binary that uses
  ffmpeg, and the release archive is checked for both expected binaries.
- portable builds no longer force machine-specific cpu features or the `lld`
  linker; local tuning remains available through `RUSTFLAGS`.
- updated the architecture diagram to sctk 0.21 and added a ci consistency
  check against the workspace dependency version.
- narrowed the raw wayland handle boundary and documented the connection,
  surface-proxy, and output-teardown lifetime requirements.

## [0.8.0] - 2026-10-20

### added

- split the command-line client from the rendering daemon. `wallr` is now a
  lightweight ipc client, while `wallr-daemon` owns wayland, wgpu, ffmpeg, and
  live-media resources.

### changed

- `wallr daemon` remains the public command and launches `wallr-daemon`, so
  existing user commands and configuration remain compatible.
- release archives now contain both `wallr` and `wallr-daemon`.

### performance

- static ipc commands no longer load the daemon's ffmpeg and renderer stack.
- the benchmark harness measures the actual `wallr-daemon` process rather than
  the client wrapper.
- software video frames are converted to nv12 instead of full-resolution rgba
  before queueing and upload, reducing cpu conversion work and frame traffic.
- hardware decoding now selects an ffmpeg decoder that advertises support for
  the requested device backend, avoiding software-only decoder selection.
- the configured video fps cap now skips unnecessary hardware-frame transfers
  and cpu frame conversion, not only final presentation.

## [0.7.1] - 2026-10-20

### added

- `wallr set --fps <n>` caps per-wallpaper video presentation work from 1 to
  240 fps without duplicating frames or changing the source media.
- static `wl_shm` switches use one signature-checked compressed image cache per
  output, avoiding repeated decode work without retaining another full-size
  framebuffer or growing without bound.
- removed the forced mimalloc global allocator so idle daemons do not reserve a
  large allocator arena before any wallpaper is displayed.
- video pts conversion now normalizes valid negative-start timelines and rejects
  nan or out-of-range timestamps instead of panicking (release builds use
  `panic = abort`).
- high-resolution video dimensions and decoded-frame memory are validated before
  playback starts, allowing 8k streams while rejecting unsafe allocations.
- `FrameScheduler::should_display` no longer underflows on videos shorter than
  100 ms.
- theme frame extraction (gif/video) now validates dimensions, input size,
  strides, and row counts before allocating.
- theme providers can consume gif and video wallpapers through a cached first
  frame, so matugen, wallust, and pywal continue to work with animated media.
- subprocess timeouts now kill the whole process group, preventing orphaned
  descendants.
- video pause/resume no longer trips the stall watchdog or replays a burst
  of stale frames.
- msrv verification job and locked builds in ci.

### changed

- interactive cli and ipc status output now uses lowercase labels and consistent
  terminal colors while preserving exact config and path output for scripts.
- msrv documentation corrected to 1.88 (CONTRIBUTING.md).
- ci now runs `cargo fmt`, `cargo check`, `clippy`, and `cargo test` with
  `--locked`, plus a dedicated msrv (1.88) job.
- release workflow validates that the tag matches the workspace version and
  changelog, and publishes SHA-256 checksums.

### fixed

- video playback no longer stops solely because a decoder queue is temporarily
  empty under heavy load or during a long stream; it stops only after a decoder
  reports a permanent failure.
- static wallpaper switching avoids repeated source decoding when the same
  image and output geometry are reused.
- video playback speedup/stall after pause+resume.
- rapid pause/resume commands now coalesce to the latest requested state
  instead of accumulating stale decoder commands.

## [0.7.0] - 2026-10-19

### added

- `wallr-common` now reports missing environment variables while expanding
  configured paths instead of silently dropping them.
- ipc sockets are now created with mode `0600`, guarded by an advisory
  startup lock, and removed only when the daemon still owns the original
  inode.
- ipc requests, responses, handler execution, and client connections now have
  timeouts; malformed or flooding clients can no longer stall the daemon.
- gif frame timing now aligns each graphic control extension with the next
  image descriptor, including repeated or trailing extensions.
- `wallr ipc seek` accepts `HH:MM:SS`, `MM:SS`, seconds, and fractional
  seconds with overflow checks.
- regression tests cover ipc ownership, theme cache identity, duration
  overflow, gif timing, and video metadata bounds.

### changed

- theme providers, hooks, reload commands, config reload, and post-render
  theme work now run on blocking workers instead of the tokio runtime.
- external theme/hook/reload commands are killed after bounded timeouts.
- gif decoding validates input size, frame count, screen dimensions, and frame
  rectangles before allocating canvases or compositing.
- video metadata conversion and frame copying now reject malformed dimensions
  and truncated planes instead of panicking.
- `FrameScheduler` uses an offset-based clock so seeking beyond system uptime
  cannot underflow.
- ipc socket defaults now use `$XDG_RUNTIME_DIR/wallr.sock` consistently.
- `DaemonConfig.auto_start` and `ThemeConfig.provider` now have serde
  defaults that match their programmatic defaults.
- static wallpaper state paths are read and written as raw bytes, preserving
  non-utf-8 paths.
- `wallr set -` stages stdin with a bounded read and private temp files.

### fixed

- duration parsing no longer panics for extreme finite values and no longer
  truncates milliseconds during narrowing conversions.
- theme cache keys now include sub-second mtime, file size, and raw path
  bytes, preventing collisions within one timestamp granularity and
  non-utf-8 aliasing.
- gif graphic control delays are no longer misaligned with image frames.
- `wallr set` no longer invokes the removed `IpcCommand::Preview` variant.
- `wallr config set` rejects unknown final config keys.
- `wallr reload`, `monitor`, and `quit` propagate daemon failures instead of
  ignoring them.
- wayland surface handles are documented and retained by `Arc` instead of
  being leaked.
- `FrameScheduler::seek` no longer underflows when the requested position
  exceeds elapsed runtime.

### security/hardening

- ipc sockets are mode `0600` and validated as owned sockets before reuse.
- theme/hook/reload subprocesses have bounded runtimes.
- gif and video input limits bound memory before expensive allocations.
- ipc concurrency is capped at 64 connections.
- client and server ipc operations are bounded by timeouts.
- `wallr set -` limits stdin to 256 mib.

### dependencies

- updated patch-level workspace dependencies reported by `cargo update
  --dry-run`; lockfile remains reproducible.

### breaking changes

- `expand_path` now returns `Result<PathBuf, ConfigError>`; callers must
  handle missing environment variables.
- `start_ipc_server` now requires an `IpcSocket` reservation through
  `IpcSocket::acquire` for safe ownership.
- `Daemon::new` accepts the same configuration; use `with_config_path` to
  preserve an explicit config path.

### changed

- msrv bumped to 1.88; dependencies upgraded to latest compatible releases
  (wgpu 30, smithay-client-toolkit 0.21, dirs 7, sha2 0.11, gif 0.14, zstd 0.14).
- release profile now uses fat lto, `panic = "abort"`, disabled overflow checks,
  and native cpu targeting via `.cargo/config.toml`.
- `wallr` binary now uses `mimalloc` as its global allocator.

### performance

- hot paths continue to avoid redundant allocations and blocking the ipc loop;
  release builds target maximum runtime performance.

## [0.6.4] - 2026-09-30

### fixed

- `video_probe` now exits non-zero when the decoder reports failure. it
  previously printed `result: FAIL` and still exited `0`, so a failed decoder
  could pass a script or ci step that only checked the exit status.
- the probe's pass/fail rule moved from the example into `wallr_core::video`
  as `probe_succeeded`. its test previously lived in the example, where
  `cargo test --workspace` never executes it; it now runs as part of ci, which
  also covers the low-frame-count case.
- `scripts/benchmark-video.sh` no longer loses its diagnostic message when the
  software probe fails. the probe's non-zero exit tripped the harness's early
  exit before the actionable `error: software probe failed` line could be
  printed.

### changed

- the published `wallr-core` package now includes `examples/`, so the
  `video_probe` example is available to downstream `cargo add wallr-core`
  users instead of only in the repository.

### documentation

- documented the video benchmark harness and the `video_probe` exit-code
  contract in `docs/benchmarks.md`, and linked it from the readme.

## [0.6.3] - 2026-09-28

### added

- `wallr-core` ships a `video_probe` example. `--capabilities` reports whether
  the linked ffmpeg exposes cuda (nvdec), vaapi, and videotoolbox, so a build
  can be checked without a wayland session or a gpu.
- release builds now verify static ffmpeg hardware support and fail the job when
  cuda is missing, so a release can no longer ship without nvdec.

### fixed

- linux release binaries now include ffmpeg nvcodec support, so configured
  nvdec playback no longer silently falls back to cpu decoding.
- explicit hardware decode failures are reported as software fallback
  immediately at initialization instead of waiting for the first frame to reveal
  the downgrade.
- a decoder that has fallen back to software keeps reporting a fallback even
  after hardware decoding recovers, so `wallr ipc info` no longer hides the
  downgrade on streams that alternate between backends.
- the video benchmark harness and `video_probe` now reject runs whose decoder
  failed or that mixed hardware and software backends, instead of reporting a
  partial run as a hardware result.

### documentation

- documented that official linux release binaries include ffmpeg nvcodec
  support, and that nvdec still loads the installed nvidia driver at runtime.

## [0.6.2] - 2026-09-24

### changed

- hardware-decoder setup now negotiates ffmpeg's hardware pixel format before
  accepting a hardware decoder.
- video queues remain bounded and replace stale frames under pressure instead
  of terminating the decoder after a timed send failure.
- decoder diagnostics now distinguish hardware negotiation, active hardware
  frames, software decoding, software fallback, and failure.
- `video.preferred_gpu` now selects the adapter actually used by wgpu instead
  of only influencing adapter discovery.

### performance

- video playback keeps the decode queue small and exposes dropped-frame counts
  through `wallr ipc info` for diagnosing overloaded outputs.

### fixed

- fixed false hardware-decoding reports when a decoder opened but produced no
  hardware frames.
- fixed decoder shutdown caused by transient queue pressure.

### documentation

- documented hardware pixel-format negotiation, fallback states, and bounded
  video queue behavior.

- removed the overshoot easings (`emphatic`, `spring`) and their complex
  shader curves. the easing set is now `linear`, `ease_in`, `ease_out`,
  `ease_in_out`, and `bezier`.
- `--angle` applies to `wipe` only; `slide` takes `--direction`.

### fixed

- `video.hw_decode: auto` now probes only the hardware this machine
  actually has: nvdec is skipped entirely unless an nvidia gpu is present,
  so amd and igpu systems no longer trigger a spurious
  "cannot load libcuda.so.1" warning while ffmpeg falls through to vaapi.
- video decoding is resilient: transient ffmpeg errors (corrupt packets,
  readback hiccups, conversion failures) skip a frame instead of killing
  the decode thread and silently freezing playback.
- `wallpaper.loop_video` is now honored. when disabled the stream plays
  once and holds the final frame; seek restarts it.
- a stalled or dead video decoder stops playback after a grace period
  instead of spinning and freezing the frame.
- interim gpu upload failures retry on the next video frame instead of
  ending playback.
- slow software decoders get a five-second window to produce the first
  frame before the black start fallback.
- directional wipes and slides were reversed and never completed: the
  sweep threshold ran the wrong way, so mid-frames showed mostly the old
  image and the new image snapped in at the end. `up`/`down` entered from
  the wrong edge too. wipes now enter from the named edge (left from the
  left, right from the right, top from the top, bottom from the bottom),
  sweep fully across by progress 1.0, and `--angle` follows awww's
  convention (`0` = right-to-left, `90` = top-to-bottom, `270` =
  bottom-to-top).
- gif playback no longer alternates between the old and new image when a
  frame upload fails. the double buffer only advances when the decoded
  frame actually reaches the gpu; failed uploads (decoder catch-up after a
  loop wrap or on uncached tails) keep the last good frame on screen and
  retry instead of flipping to a stale texture.
- gif playback yields briefly while waiting for the decoder to catch up
  instead of busy-spinning (heavy frame-by-frame staggering on large gifs).
- `--origin` is now honored by the `wave` effect; an `--angle` still takes
  precedence and derives the center from the sweep direction.

## [0.6.1] - 2026-09-19

### changed

- transition feel now follows awww: a new `bezier` easing implements
  awww's default cubic curve and is the default for every named effect.
  with no `--effect` flag the fade stays plain linear, like awww `simple`.
- reveal edges are pixel-scale sharp across wipe, slide, wave, grow, and
  outer (previously wide soft bands).
- slow presents no longer spin the transition loop or kill gif playback;
  timeouts yield briefly and playback continues.

## [0.6.0] - 2026-09-18

### removed

- removed the animation package system: yaml specs, timelines, variables,
  `extends`, the local registry, and remote install/fetch (`wallr install`,
  `wallr search`, `wallr new`).
- removed custom wgsl effects (`custom_effects` transpiler, `shader` effect).
- removed the preview window (`wallr preview`) and the `winit` dependency.
- removed directory watching (`wallr watch`) and the `notify` dependency.
- removed the disk image cache (`wallr cache`) and the `humansize` dependency.
- removed the `wallr validate` command.
- reduced transitions to six built-in effects: `fade`, `wipe`, `slide`,
  `wave`, `grow`, `outer` (plus `simple`, directional, `center`, `any`,
  and `random` aliases). removed `blur`, `zoom`, `pixelate`, `ripple`,
  `dissolve`, and `shader`, with their cli flags (`--speed`, `--scale`).
  reveal edges are pixel-scale sharp; the default with no `--effect` flag
  is now a plain linear crossfade, matching the feel of awww's default
  `simple` transition.
- removed the `animation`, `watch`, `cache`, and `plugins` config sections.
  existing config files still load; unknown keys are ignored.
- workspace now ships a `wallr-common` protocol crate (effects, ipc
  vocabulary, cli shapes, config schema) shared by the client and the
  engine, mirroring the `client`/`common`/`daemon` split. single `wallr`
  binary and ipc wire format unchanged.
- `wallr set -` reads image bytes from stdin, staged to a temp file.
- moved `naga` to dev-dependencies (wgsl validation in tests only).

### changed

- gif decoding now snapshots the file to memory once per set; loop wraps
  re-decode from ram instead of re-opening the file.
- static wallpapers ping-pong between two shared-memory buffers, so
  steady-state switching never allocates; flood pressure falls back to the
  gpu path instead of growing the pool without bound.
- settled outputs return their shared-memory pools to the os within about
  a second (the compositor already owns the displayed pixels), so idle
  memory drops back after each static wallpaper. quiescent heaps are also
  trimmed back at the same time.
- fixed `wallr ipc info` killing the daemon when no gpu was initialized;
  it now reports `not initialized` for static-only outputs.
- removed `panic = "abort"` from the release profile: a wallpaper daemon
  must survive unexpected states instead of aborting the process.
- repeated sets of the active wallpaper skip state-file persistence
  (previously two writes plus two fsyncs per call).
- the daemon tunes glibc malloc at startup (fixed 128 kib mmap threshold,
  64 kib trim threshold) so transient decode buffers return to the os.
- video decoder queue and preload clamp tightened to at most 3 frames in
  flight plus one pending frame; stale frames are dropped, not preserved.
- removed `Clone` from video frame types; frame bytes move from decoder
  through queue to gpu upload.
- added an offscreen gpu test that renders a real fade transition without
  a compositor and asserts the blended pixels, plus a test locking the
  effect-to-shader numbering.
- fixed gif playback stopping permanently on a single slow present; timeouts
  now yield briefly and playback continues.
- va-api now probes every `/dev/dri/renderD*` node instead of hardcoding
  `renderD128`.
- gpu backend probing tries vulkan alone before initializing the gl driver
  stack (about 15 ms saved on every cold start); gl-only systems still fall
  back automatically.
- static gpu uploads share the simd resize path with the `wl_shm` fast path.

### measured

- dependency closure: 341 to 258 crates. release binary: 11 mib to 8.8 mib.
- live wayland matrix (`benchmarks/`, same host, vs awww 0.12.1): wallr leads
  the latency rounds (static switches ~20 ms, gif submission ~25 ms).
  post-gif anonymous memory returns to ~24 mib (was ~76 mib); settled
  static outputs return their shm pools, idling near 30 mib rss.
- idle and post-workload rss still trail aww's minimal c daemon; process
  pss and private-dirty memory are sub-mib at idle. see the benchmark
  reports for full tables and methodology.

## [0.5.0] - 2026-09-16

### added

- added repeatable wayland benchmark coverage against awww.
- added short cli flags, including `-e`, `-d`, `-o`, `-a`, `-m`, `-t`, and `-c`.
- added the zero-duration static-image `wl_shm` fast path.
- added `WALLR_SOCKET` support for isolated daemon instances.

### changed

- made gpu initialization genuinely lazy: static daemon startup now avoids
  adapter/device discovery, shader and pipeline creation, swapchain surfaces,
  and per-output gpu uniform buffers until dynamic content is requested.
- shared the lazily-created renderer across outputs while retaining separate
  per-output surfaces and uniforms for correctness.
- verified the local release daemon through static and gif benchmark workloads;
  static-only rss dropped substantially after removing eager gpu residency.
- switched the long-lived daemon/cli executor to tokio's current-thread
  scheduler. blocking decode/render work already uses dedicated blocking tasks,
  so this removes idle worker threads without reducing rendering concurrency.
- reduced the animated-frame cache ceiling from 256 mib to 128 mib. this keeps
  normal 1080p gif playback cached and smooth while bounding the memory impact
  of unusually large animations.
- capped tokio's blocking pool at four workers so bursty ipc benchmarks cannot
  leave an unbounded number of sleeping workers resident.
- simplified the static `wl_shm` pixel swizzle to direct channel stores,
  removing a per-pixel temporary slice from the upload hot loop.
- replaced the scalar lanczos resize used for downscaled images with
  `fast_image_resize`'s cpu-accelerated implementation while preserving the
  same lanczos3 quality. a measured 3840×2160 static switch stayed around
  20–27 ms against awww's roughly 95–112 ms on the benchmark host.
- corrected benchmark baseline methodology by applying the same initial static
  image to both daemons before measuring resident resources.

- prevented explicit-sync protocol failures when a layer surface has already
  presented through wgpu: later static requests remain on that surface's gpu
  path instead of switching it to an incompatible `wl_shm` commit.
- benchmark reports now stop live animated playback before sampling final idle
  ram and cpu, separating settled daemon cost from intentional decoder state.
- added `BENCHMARK_INCLUDE_ANIMATED=0` for repeatable static-only residency
  measurements while evaluating renderer lifetime changes.
- cached static wallpapers now restore without an unnecessary startup
  transition, avoiding temporary gpu work during daemon initialization.
- static image switches now skip the gif scanner entirely for non-gif files,
  avoiding a redundant full-file read before normal image decoding.
- moved static `wl_shm` pixel preparation into a renderer-independent helper,
  establishing the boundary needed for lazy gpu initialization.
- grouped per-output gpu resources behind a dedicated ownership boundary,
  preparing safe optional gpu state without changing dynamic rendering behavior.

- **gpu animation overhaul (awww/swww parity & precision)**:
  - replaced radial wipe fallbacks with true directional linear sweep (`linear_wipe_reveal`) supporting angled sweeps and directional vectors (`-a <DEG>`, `--direction <X,Y>`).
  - upgraded gaussian blur from 8-sample radial ring to a 16-sample golden-angle circular bokeh disk, eliminating banding and aliasing.
  - implemented c2-continuous quintic smootherstep ($6t^5 - 15t^4 + 10t^3$) across cpu evaluation and wgsl shaders, guaranteeing zero velocity and acceleration at start/end frames.
  - added exact gpu mirrors of back-out overshoot (`emphatic`) and critically-damped harmonic settling (`spring`) without unwanted oscillations.
  - upgraded texture minification and mipmap filters from `Nearest` to `Linear` on static and video samplers to eliminate sub-pixel shimmer during zoom/scale transitions.
  - refined all 8 bundled animation packages (`crossfade`, `grow`, `outer`, `wave`, `liquid`, `wipe-blur`, `minimal`, `retro`) with non-overlapping, human-tuned parameters.
- **clean, minimal cli interface**:
  - added ergonomic short flags: `-e` (effect), `-d` (duration), `-o` (origin), `-a` (angle), `-m` (monitor), `-t` (theme), `-c` (config).
  - streamlined `wallr set` / `wallr img` flags and aligned command help strings.
  - redesigned cli terminal outputs (`doctor`, `validate`, `cache`, `monitor`, `search`) into clean, minimal, non-bloated tables and indicators.
- added a zero-duration static-image fast path backed by `wl_shm`: completed
  static images can bypass shader rendering, release their gpu texture, and
  remain compositor-owned until the next change. transitions, gifs, and video
  retain the wgpu path.
- linux renderer initialization now probes only vulkan and opengl, avoiding
  unrelated wgpu backend discovery while preserving a compatibility fallback.
- fixed static `wl_shm` replacement when the compositor still owns the
  previous buffer; wallr now allocates a released-aware slot instead of
  silently falling back to gpu textures and accumulating resident memory.
- static wallpaper requests are idempotent: repeating the active path, mode,
  and effect does not decode, upload, allocate, or start another transition.
- superseded transitions and live players check their generation before taking
  the render lock and during playback, releasing obsolete gpu resources early.
- paused and superseded gif/video pacing now wakes immediately when a new
  command arrives instead of waiting for the previous sleep deadline.
- gif playback presents at frame boundaries rather than once per display
  refresh, and static content has no animation wakeup path.
- daemon surfaces use a one-frame fifo latency target; the renderer requests a
  power-efficient adapter and memory-use-oriented device allocation policy.
- video decode backpressure is bounded without a tight 1 ms polling loop.
- added `scripts/benchmark-wallpapers.sh` for repeatable live wayland
  comparisons against `awww` using hot-path and distinct-image workloads.
- benchmark reports now include rss/pss, anonymous, private, and
  non-anonymous memory categories to diagnose renderer residency instead of
  relying on a single rss number.
- fixed startup registration of already-connected outputs so ipc commands use
  the live render states immediately instead of waiting for a hotplug event.
- added the `WALLR_SOCKET` process override and isolated benchmark daemon
  cleanup, allowing local-release comparisons beside an installed daemon.
- static wallpaper requests no longer block behind a gpu transition parked in
  a compositor present; they fall back to the nonblocking replacement path so
  ipc remains responsive during suspend, monitor disable, and compositor
  stalls.
- benchmark idle samples now wait for daemon startup, output discovery, and
  gpu initialization to settle, preventing startup cpu from being reported as
  steady-state idle usage.
- removed an unused source-image copy from the daemon wallpaper hot path;
  rendering and restore already use the original validated path, while cache
  inspection and clearing remain available explicitly.
- removed the unused cache manager from daemon-owned `WallpaperEngine` state;
  cache commands now initialize it only when explicitly requested.
- removed the unused package registry from daemon-owned `WallpaperEngine`
  state; package resolution and installation remain cli-owned.
- reduced initial per-output `wl_shm` pool allocation to 4 kib; smithay's
  `SlotPool` grows automatically when the first real wallpaper buffer is
  created, avoiding full-resolution shm reservation during daemon startup.

the benchmark harness reports measurements; it intentionally does not claim a
universal ranking because compositor, gpu, image dimensions, and workload all
change the result.

## 0.4.0 - 2026-09-15
planned sep 12-14, implemented sep 15

- **do less work**: static wallpapers submit once and sleep; transitions run only for their wall-clock duration; video/gif loops pace to frame boundaries instead of the refresh rate. no render-loop wakeups when nothing changes.
- **gpu resource sharing**: one shared sampler per use (static/video) instead of a new sampler per texture, and a per-format pipeline cache so the first frame per surface format pays for compilation exactly once.
- **ipc hardening**: requests capped at 64 kib, paths/monitors/durations validated before any decode or gpu work, malformed commands get an error response instead of a dropped connection.
- **path security**: package names are lexically contained in the registry (`..`, separators, absolute paths rejected); remote `owner/repo` refs restricted to safe characters.
- **daemon hot path**: the render-state map lock is held only to snapshot targets, never across decode/upload/theme work, so hotplug and concurrent ipc stay responsive. transitions reconfigure a stale swapchain and continue instead of blanking.
- **real config reload**: `reload` re-reads config from disk, validates it, keeps the last good config on failure, and live-applies `hw_decode`/`preload_frames`/`max_fps` without rebuilding gpu state.
- **async theme pipeline**: wallpaper pixels appear first; hooks/theme/reload run detached with a generation counter so rapid a→b→c switches supersede obsolete theme work.
- **watcher**: reacts to create/modify/close-write (not just create), skips temp/hidden files, debounces per path, ignores partially-written files, and supports video extensions.
- **bounded video config**: `preload_frames` clamped to 1..=8 and `max_fps` to 1..=240 at creation and reload, keeping decoder queues bounded.

## 0.3.4

- **`wallr install` now actually installs**: `wallr install <username/repo>` (or `github:username/repo`) downloads the package yaml from the repository root on github, validates it, resolves its `extends` chain, and stores it at `~/.local/share/wallr/packages/<repo>/wallr.yaml`. the previous command only re-passed the reference to the local registry resolver and reported success without installing anything.
- **remote fetch hardened**: packages are fetched from the `main` or `master` branch and validated before use; malformed and path-traversal references are rejected.
- **reference resolution fixed**: package references are now treated as registry paths instead of being force-split on `/`, which previously loaded the wrong package and silently dropped the second segment.
- **`extends` actually applied**: the base/child merge was implemented and tested but never invoked; package resolution and install now merge parents (base → package → current), with circular references rejected. `github:owner/repo` parents resolve remotely.
- **removed the placeholder `publish` command**, which printed an acknowledgment without doing anything. the registry surface is now `install`/`search` only.

## 0.3.3

- **video/gif wallpapers now theme correctly**: `wallr set` with a video (`mp4`, `webm`, `mkv`, `mov`, `avi`, `m4v`) or gif previously passed the original file straight to `matugen`/`wallust`/`pywal`, which cannot generate palettes from video. wallr now extracts the first frame (ffmpeg for video, `image` crate for gif) to a cached png under `~/.cache/wallr/theme/<hash>.png` and passes that to the theme provider. the cache is keyed on source path + mtime and reused until the source changes. all providers benefit with no manual step.
- **matugen config deprecation warning fixed**: `[config.wallpaper]` with separate `command` + `arguments` now emits `⚠ You should not define arguments inside of [config.wallpaper] anymore. Use the command instead and use the {{ image }} keyword`. updated docs to use the new single-string form `command = "wallr img --no-theme {{ image }}"` with `{{ image }}` templating and retained the old form as deprecated reference.

## 0.3.2

- **fix `libavutil.so.58: cannot open shared object file` on upgraded systems**: previously the linux release binary dynamically linked the system ffmpeg libraries, so it broke with `error while loading shared libraries` whenever the system ffmpeg abi moved on (e.g. `libavutil.so.58` → `libavutil.so.61` after an upgrade). release binaries are now built with **statically linked ffmpeg** via the new `static-ffmpeg` cargo feature (ffmpeg built statically through vcpkg in ci), making the artifact self-contained and immune to future system ffmpeg upgrades. source builds (`cargo install`) still link against the system ffmpeg and require a latest-but-matching ffmpeg.

## 0.3.1

- **recovering playback after surface stalls logic**: merged in pr #15 by @Luquatic

- **moved nv12 conversion to gpu**: merged in pr #14 by @Luquatic

- **fix publish-blocking workspace dependencies**: commit 96cbfb3 accidentally dropped `notify`, `dirs`, `glob`, `which`, `sha2`, `hex`, `humansize`, `ffmpeg-next` and `crossbeam-channel` from `[workspace.dependencies]` while `wallr-core` and `wallr` still inherited them via `.workspace = true`, breaking `cargo publish`. the dependencies are restored.

- **fix dead fps pacer in video playback**: the `--max-fps` pacing loop in the video path declared `last_present` without a type annotation and never assigned it, so the limit silently never activated and the crate failed to compile in a fresh package build. the variable is now typed and stamped after each presented frame.

- **prevent oversized wallpaper restart loops**: static images are reduced to render-appropriate output dimensions before gpu upload, texture allocations are validated against the adapter limit, and wallpaper state is persisted only after a successful commit. startup restoration can fall back to the previous valid wallpaper instead of repeatedly aborting on poisoned state.

## 0.3.0

- **stabilize explicit-sync and nvdec lifecycles** - merged in pr #13 from @Luquatic.

## 0.2.9

- **cinematic blank & restore transitions**: added support for custom transition effects and durations to `wallr ipc blank` and `wallr ipc restore` commands via cli effect flags (e.g. `wallr ipc blank --duration 1.5s --effect blur`).
- **smooth desktop startup fade-in**: daemon wallpaper restoration on startup and display hotplug now fades in smoothly over `1s` instead of snapping instantly.
- **daemon frame rate limit (`--max-fps`)**: added `--max-fps` cli flag to `wallr daemon` and `daemon.max_fps` configuration property to tune rendering performance and power consumption.

## 0.2.8

- **fix surface size crash on fractional scale**: compositors using non-integer scale factors (e.g. 1.25 on niri, hyprland) no longer multiply physical dimensions by `scale_factor`, which caused surfaces to exceed gpu texture limits (e.g. 3840x2160 at scale 1.25 was incorrectly rendered as 7680x4320). `mode.dimensions` already returns physical pixels; the redundant multiplication has been removed from all three surface creation paths.

## 0.2.7

- **fix restore command**: `wallr ipc restore` now properly tracks the last set wallpaper and validates paths before attempting restore. errors during restore are reported instead of being silently ignored.
- **gif pause/resume support**: `wallr ipc pause` and `wallr ipc resume` now correctly pause and resume gif playback in addition to video playback. gif timeline position is preserved when paused.
- **fix seek command**: `wallr ipc seek` without `--monitor` now applies to all connected outputs instead of arbitrarily selecting the first output from an unordered map.
- **hardware acceleration fallback improvements**:
  - new `auto` mode tries all hardware backends (nvdec, vaapi, videotoolbox) in priority order before falling back to software
  - explicit backend requests (e.g., `nvdec`, `vaapi`) now correctly try the requested backend first, then fall back to software
  - `software` mode now uses software-only decoding without attempting hardware backends first
  - active decoder backend is reported immediately after successful initialization instead of only when the decoder thread exits
- **better error reporting**: restore and seek commands now provide detailed error messages per-output when operations fail.

## 0.2.6

- **#7 full output hotplug**: outputs that connect after daemon startup are automatically detected, and a layersurface + wgpu surface + render state is created for them. disconnected outputs are cleaned up (playback stopped, render state removed, surfaces released). output resolution, scale, and transform changes reconfigure the wgpu surface on the fly. `wallr monitor list` stays synchronized without restarting the daemon. commands targeting disconnected outputs return an error.

## 0.2.5

- **#9 fix renderer race condition**: per-output uniform buffers eliminate cross-output gpu state races. each output renders independently with its own uniform bind group.
- **#6 fix monitor targeting**: unknown `--monitor` names now return an error instead of silently targeting the first output. without `--monitor`, `set`/`preview` applies to all connected outputs deterministically.
- **#8 monitor-scoped playback controls**: added `--monitor` to `pause`, `resume`, `seek`, and `info` ipc commands. info without `--monitor` reports all outputs.
- **#10 non-destructive blank/restore**: added `wallr ipc blank` and `wallr ipc restore` commands. blank displays black without replacing the persisted wallpaper; restore returns to the previous image. supports `--monitor` for per-output control.
- **#7 output hotplug**: disconnected outputs are cleaned up automatically. stale render states are removed when wayland signals output removal.

## 0.2.4

- fix output name resolution: compositor-provided names (e.g. `DP-1`, `HDMI-A-1`) are now correctly applied instead of always showing `output-{id}`.
- fallback chain for output names: name -> description -> make+model -> generated id.
- increase startup roundtrips from 2 to 5 to catch lazy compositor output events.
- added tracing for output detection debugging (`wallr -v daemon`).

## 0.2.3

- per-monitor wallpaper support: each wayland output gets its own layersurface, wgpu surface, and renderstate. wallpapers can be set per-output via `--monitor` on cli.
- `wallr monitor list` and `wallr monitor current` query the daemon via ipc for real output info.
- per-output last wallpaper persistence: `wallr/last_wallpaper/{output_name}` instead of a single file.
- file watcher applies new images to all connected outputs.
- ipc `Pause`/`Resume` affect all outputs simultaneously.

## 0.2.2

- shader-level scaling modes: `fill` (cover), `fit` (contain), `stretch`, `center` (1:1), `tile` (repeat). applied via `--mode` on cli or `wallpaper.mode` in config.
- fix nvidia hardware acceleration fallback: when both vaapi and nvdec are present, the decoder now tries all backends before falling back to software (fixes #4).
- pass `--mode` and `--monitor` through ipc instead of silently discarding them (fixes #3).
- remove dead `VideoSource` trait and duplicate impl blocks.
- remove unnecessary `catch_unwind` in decode thread.
- remove dead code (`let _ = newest`, `thread_sleep` wrapper).
- remove restating doc comments across all video module files.
- clean up ai-generated comment patterns across the codebase.

## 0.2.1

- pass `--mode` and `--monitor` through ipc instead of silently discarding them (fixes #3).
- fix nvidia hardware acceleration fallback.

## 0.2.0

- animated gif playback with zstd-compressed frame cache.
- video wallpaper support (mp4, webm, mkv) with hardware-accelerated decoding.
- 11 transition effects with circular reveal system.
- background daemon with unix ipc.
- animation package system with yaml timelines.
- theme pipeline integration (matugen, wallust, pywal).
- preview window for testing effects.
- gpu adapter selection for hybrid systems.

## 0.1.0

- initial release.
