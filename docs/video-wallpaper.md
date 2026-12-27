# video and animated wallpapers

wallr supports video through ffmpeg and animated gif playback. the daemon
applies output scaling and uses its rendering pipeline to display frames.

## decoding

set `video.hw_decode` to:

- `auto` (default): try a detected compatible hardware backend, then software.
- `nvdec` or `vaapi`: request that backend, with software fallback.
- `software`: disable hardware decoding.

hardware acceleration is reported as active only after wallr receives a
hardware-decoded frame. `wallr ipc info` shows the decoder state. nvidia
decoding requires a working nvidia driver; vaapi requires a supported device
and driver. software decoding remains available but can use more cpu.

Repeated hardware-frame transfer failures trigger a software decoder restart.
If visible playback stops advancing, wallr retries the decoder up to three
times with bounded backoff, then logs an error and stops that playback.

the decoder queues a bounded number of frames, capped at three frames and
128 mib of decoded frame data per decoder (checked in bytes before a frame
is accepted, so frame size matters, not just frame count). playback can hold
one additional pending frame on top of the queue; a single frame is bounded
by a 128 mib sanity cap, and a 4k rgba frame is about 33 mib (12 mib as
nv12), so the realistic per-decoder footprint stays well under the queue cap
plus one frame. multiple active outputs multiply this per-decoder bound:
each output still runs its own decoder, deliberately, so per-output timing,
fps limits and looping stay independent. if playback falls behind, stale
frames are dropped instead of allowing the queue to grow. this budget does
not cover ffmpeg internal buffers, hardware frame pools, conversion buffers,
gpu textures, or per-output renderer resources. large frame allocations use
the allocator's mmap path (threshold tuned at startup), so freed frames
return to the OS instead of lingering in the heap.

decoded frames are downscaled decoder-side (swscale, fast bilinear) to fit
the target output's pixel size before they are queued or uploaded, so a 4k
source on a 1080p monitor costs 1080p queue/texture memory instead of 4k;
aspect ratio is preserved and frames are never upscaled. the decode itself
still runs at source resolution (that is what the bitstream contains), and
hardware-downloaded frames keep their native size because scaling them would
need the cpu copies hardware decoding exists to avoid. on resolution or
scale changes the scaler rebuilds for the new size; decoders are not shared
between outputs, so each output adapts independently.

backend notes: vaapi is used when the device actually produces hardware
frames (reported active only then, with software fallback). drm prime /
dma-buf zero-copy sharing and vulkan video were evaluated and not integrated:
dma-buf import of vaapi surfaces depends on modifier/format negotiation per
driver, and vulkan video adds a second decode stack for no measured gain on
the hardware wallr targets; both would need per-driver validation this
project cannot do in ci. software decoding remains the reliable baseline.

presentation follows video timestamps. when a frame has no presentation
timestamp, wallr derives its fallback position from the stream's nominal frame
interval rather than assuming every source runs at 30 fps. the decoder sleeps
on queue changes while paused or under backpressure instead of polling. startup
and decoder recovery also wait for queue notifications when preparing a frame.
each output currently has an independent decoder and queue; identical streams
are not shared between displays. `wallpaper.loop_video` controls looping, and
`wallpaper.mute` keeps audio muted.

set a per-wallpaper frame-rate ceiling with `--fps`:

```sh
wallr set video.mp4 --fps 30
```

the supported range is 1 to 240 fps. this caps presentation work; it does not
change the media's encoded frame rate.

Watchdog and restart behavior is implemented in the daemon. Recovery under
prolonged system load and on hardware-decoding systems still requires runtime
validation; passing unit and CI tests does not replace those checks.

## theme generation

theme providers use a still frame from gif and video. extraction does not
replace or pause live playback:

```sh
wallr set video.mp4 --theme matugen
wallr set animation.gif --theme matugen
```

the extracted frame is cached and refreshed when the source changes.

## playback controls

```sh
wallr ipc pause
wallr ipc resume
wallr ipc seek 1:30
wallr ipc info
```

seeks wait for the decoder to confirm the operation. a failed seek returns an
error and leaves the previous playback position in place. a newer seek
supersedes a queued seek rather than being applied out of order.

use `--monitor <output>` to target an output where supported. without it,
playback controls apply to all outputs.

## limits and troubleshooting

wallr validates frame dimensions and memory before allocating. actual resolution
limits depend on available memory and gpu limits. hardware decoding does not
remove the need to transfer or render frames in all driver configurations.
Fractional output scaling uses the compositor's preferred scale when both
`wp_fractional_scale_v1` and `wp_viewporter` are available; otherwise wallr
uses integer output scaling.

if video does not play, first test a still image and run `wallr ipc info`.
for hardware issues, try `video.hw_decode: software`. source builds need the
ffmpeg development libraries for dynamic builds. static builds are optional;
run `scripts/install-static-ffmpeg.sh` to prepare the pinned static toolchain.

## FFmpeg compatibility

wallr uses `ffmpeg-next` 9.1.0 and `ffmpeg-sys-next` 9.1.1. The
`ffmpeg-next` README still describes compatibility through FFmpeg 8.0, but
the v9.1.0 upstream CI matrix builds and tests against FFmpeg 9.0 and 9.1.
wallr's static release workflow uses a pinned FFmpeg 9.0.x vcpkg toolchain;
the Nix flake resolves FFmpeg from its locked nixpkgs revision. FFmpeg 9.1 is
covered upstream but is not part of wallr's release build matrix yet.

Use a matching FFmpeg 9.0.x development package for local dynamic builds. The
FFmpeg command-line tool is also required by video integration tests.
