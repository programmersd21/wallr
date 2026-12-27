# architecture

`wallr` is the command-line client. `wallr-daemon` owns the wayland
connection, wallpaper state, rendering, and media playback. the client sends
commands over a unix socket and starts the daemon directly when configured.
the daemon uses SCTK 0.21 for wayland integration.

```text
wallr client ── unix socket ── wallr-daemon ── wayland compositor
                                  ├─ wl_shm for static images
                                  └─ wgpu for transitions and live media
```

## startup and idle

the client avoids creating an async runtime for simple local commands such as
`wallr config path`. the daemon uses a current-thread tokio runtime. the
theme worker thread starts lazily on first use, and the wgpu renderer is
created lazily on the first transition or live-media frame, so a daemon that
only ever shows settled static wallpapers pays neither cost. static
wallpapers use `wl_shm` when the surface protocol allows it; transitions, gif,
video, and surfaces already using the gpu path use wgpu. settled wallpapers do
not run a frame loop.

saved wallpapers are restored on daemon startup. if none is saved, configured
per-monitor and default wallpapers are used. after committing a shared-memory
wallpaper buffer, the daemon flushes the wayland connection so the compositor
receives it even when no further events wake the daemon.

## images and transitions

static images without transitions use bounded `wl_shm` buffers. fill images
are scaled and center-cropped to the output before the buffer is committed, so
large wallpapers do not initialize wgpu just because their aspect ratio differs.
image sizing and scaling are shared with the gpu renderer. a bounded compressed
cache can avoid decoding a recently used image again. shared-memory buffers are
reused after the compositor releases them. the pool is bounded and reclaimed
after a quiet interval; cleanup is woken by commits rather than polling while
the wallpaper is idle.

transitions use persistent wgpu resources and a fullscreen shader. progress
follows elapsed time rather than frame count. replacing a wallpaper cancels
obsolete transition work.

theme and hook work runs on a dedicated worker with one active job and one
replaceable pending request. rapid wallpaper changes do not build an unbounded
queue of blocking tasks.

render transitions use one lazily started worker per output. each worker has a
single replaceable pending task, exits after an idle period, and has bounded
shutdown waiting. Wayland event dispatch has its own named OS thread. These
workers stay outside Tokio's bounded blocking pool, so slow rendering does not
consume the pool used by command handling.

## live media

on niri/hyprland, a small worker thread consumes the compositor event
stream (spawned only when `NIRI_SOCKET` / `HYPRLAND_INSTANCE_SIGNATURE`
is set) and applies per-workspace wallpapers through the daemon's own ipc
socket, reusing the normal set/transition path.

gif frames follow their timing metadata. decoded gif frames live in a
byte-budgeted cache (32 mib; compressed-cache and decoded-memory limits are
separate) and larger animations stream-decode their tail on demand. ffmpeg
decodes video using a bounded frame queue (at most three frames and 128 mib
per decoder, byte-checked before accepting a frame) and timestamp-based
presentation. frames with valid presentation
timestamps are normalized onto the playback timeline; when timestamps are
missing, wallr derives fallback positions from the stream's nominal frame
interval. old frames may be dropped when playback falls behind. requested hardware decoding is reported as active only
after a hardware frame is received. repeated hardware-frame transfer failures
replace the decoder with software decoding. Visible playback watches frame
progress and retries a stalled decoder with bounded backoff; three failed
restarts stop playback and log an error.

## outputs and state

each output has its own wayland surface, scaling, and render state. the daemon
tracks output changes, reapplies the active wallpaper after a size change, and
stores the last successfully applied wallpaper, its scaling mode, and its
video FPS cap for restore after restart.
rendering resources are reused until output dimensions or media format require
a change.

## multi-output resource ownership

wallr follows useful skwd-wall v2 principles of daemon-owned lifecycle,
shared rendering infrastructure, and idle work reduction without adding
renderer processes. the wgpu instance, adapter, device, pipelines, and shared
samplers are owned by one daemon renderer and reused by output surfaces.
Wayland surfaces, presentation state, video textures, and playback schedulers
remain output-specific.

Reference: [skwd-wall v2](https://github.com/liixini/skwd-wall/tree/v2). Its
renderer groups outputs with the same video and transition into one multi-
surface run, while sharing a Vulkan device across groups. See the published
[multi-output renderer](https://github.com/liixini/skwd-paper/blob/ab6d71d6abaeb0f519003c11ff968c9dc296ed11/crates/paper-vk/src/app/multi.rs).

| area | wallr implementation | current boundary |
|---|---|---|
| orchestration | one daemon manages outputs and playback | no separate renderer processes |
| static images | per-output `wl_shm` buffers | settled static images do not render continuously |
| video | ffmpeg decoder and wgpu presentation | each output currently owns a decoder and video texture |
| gpu | shared wgpu device and pipelines | surfaces and video textures stay per output |
| idle playback | timestamp pacing and bounded frame queues | no cross-compositor visibility or power policy is implemented |
| output lifecycle | hotplug creates and removes output state | unrelated outputs retain their current state |

wallr does not yet group identical video outputs. Its single-consumer decoder
queue and per-output pause/seek controls need a bounded frame fan-out and
explicit ownership rules before sharing can preserve current behavior. Decode
therefore remains per output. dma-buf import and zero-copy presentation are
also unimplemented because wgpu does not provide a portable external-image
path across the supported backends.

Output transform changes update the surface transform and swap render
dimensions for quarter turns. Integer scale changes update the buffer scale
and redraw the wallpaper. When the compositor advertises
`wp_fractional_scale_v1` and `wp_viewporter`, wallr uses the preferred
120ths scale to size the render buffer and keeps the viewport destination in
logical surface units. Compositors without those protocols use integer scale.

## crates

- `wallr-common`: shared cli, configuration, effects, and ipc types.
- `wallr-core`: daemon, wayland integration, rendering, playback, and themes.
- `wallr`: the client and daemon executable entry points.

## source layout

The large implementation files are split by responsibility while retaining
their existing parent-module scope. This keeps private item access and runtime
behavior unchanged during the source reorganization.

- `daemon/wayland.rs`: Wayland protocol state, output callbacks, and worker setup.
- `daemon/playback.rs`: per-output render state, image/GIF/video playback, and presentation.
- `daemon/targets.rs`: monitor target resolution and shared render-state snapshots.
- `daemon/lifecycle.rs`: daemon startup, IPC handling, reload, and output render-state creation.
- `video/decoder/types.rs`: decoder state, metadata, frame types, and bounded queue primitives.
- `video/decoder/session.rs`: decoder session setup, controls, seeking, and decode-thread lifecycle.
- `video/decoder/ffmpeg.rs`: FFmpeg hardware setup, frame conversion, timing helpers, and teardown.
- `renderer/device.rs`: GPU device, pipeline, texture, and renderer resource setup.
- `renderer/image_prepare.rs`: CPU-side static image preparation.
- `renderer/frame.rs`: frame uniforms and surface presentation.
- `renderer/tests.rs`: renderer regression tests.
- `cli/config.rs`, `cli/output.rs`, `cli/stdin.rs`, `cli/process.rs`, and
  `cli/run.rs`: CLI configuration, output formatting, stdin staging, process
  setup, and command execution.

These source fragments are included into their existing parent modules. They
are deliberately not independent Rust privacy modules yet: preserving current
visibility avoids broad API changes during a behavior-preserving split. Any
future conversion to separate `mod` boundaries should make visibility changes
explicit and be validated independently.
