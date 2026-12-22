# architecture

`wallr` is the command-line client. `wallr-daemon` owns the wayland
connection, wallpaper state, rendering, and media playback. the client sends
commands over a unix socket and starts the daemon directly when configured.
the daemon uses sctk 0.21 for wayland integration.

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

saved static wallpapers are restored on daemon startup. after committing a
shared-memory wallpaper buffer, the daemon flushes the wayland connection so
the compositor receives it even when no further events wake the daemon.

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

## live media

gif frames follow their timing metadata. ffmpeg decodes video using a bounded
frame queue and timestamp-based presentation. old frames may be dropped when
playback falls behind. requested hardware decoding is reported as active only
after a hardware frame is received; software fallback remains available.

## outputs and state

each output has its own wayland surface, scaling, and render state. the daemon
tracks output changes and stores the last successfully applied wallpaper for
restore after restart. rendering resources are reused until output dimensions
or media format require a change.

## crates

- `wallr-common`: shared cli, configuration, effects, and ipc types.
- `wallr-core`: daemon, wayland integration, rendering, playback, and themes.
- `wallr`: the client and daemon executable entry points.
