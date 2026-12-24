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
`wallr config path`. the daemon uses a current-thread tokio runtime. static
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

render transitions use one lazily started worker per output. Each worker has a
single replaceable pending task, exits after an idle period, and has bounded
shutdown waiting. Wayland event dispatch has its own named OS thread. These
workers stay outside Tokio's bounded blocking pool, so slow rendering does not
consume the pool used by command handling.

## live media

gif frames follow their timing metadata. ffmpeg decodes video using a bounded
frame queue and timestamp-based presentation. old frames may be dropped when
playback falls behind. requested hardware decoding is reported as active only
after a hardware frame is received. Repeated hardware-frame transfer failures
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

Output transform changes update the surface transform and swap render
dimensions for quarter turns. Integer scale changes update the buffer scale
and redraw the wallpaper. When the compositor advertises
`wp_fractional_scale_v1` and `wp_viewporter`, Wallr uses the preferred
120ths scale to size the render buffer and keeps the viewport destination in
logical surface units. Compositors without those protocols use integer scale.

## crates

- `wallr-common`: shared cli, configuration, effects, and ipc types.
- `wallr-core`: daemon, wayland integration, rendering, playback, and themes.
- `wallr`: the client and daemon executable entry points.
