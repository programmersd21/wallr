<div align="center">

<img src="https://raw.githubusercontent.com/programmersd21/wallr/main/assets/logo.png" alt="wallr" width="340">

**animated wallpapers for wayland**

image, gif, and video wallpapers for layer-shell compositors.

[view demo](#demo) · [documentation](docs/README.md) · [contribute](CONTRIBUTING.md)

</div>

## demo

<p align="center">
  <img src="https://raw.githubusercontent.com/programmersd21/wallr/main/assets/demo.gif" alt="wallr applying a wallpaper with a transition" width="800">
</p>

## overview

wallr is a rust wallpaper daemon and command-line client for linux wayland sessions. it places a background surface on each output through `wlr-layer-shell`, then uses shared-memory buffers for eligible static images and wgpu for transitions and live media.

wallr supports image and gif playback, ffmpeg video, per-output scaling, transitions, wallpaper history, and optional color-theme hooks. its wgpu device and rendering pipelines are shared across outputs. video decoders and video textures are currently per output.

## features

- static images through a low-overhead `wl_shm` path when the surface allows it
- animated gif and ffmpeg video wallpapers
- timestamp-paced video, pause, resume, seek, and an optional `--fps` cap
- fill, fit, stretch, center, and tile scaling modes
- gpu transitions and image effects
- optional matugen, wallust, and pywal theme integration
- multiple outputs, hotplug handling, and per-output wallpaper state
- a daemon and a small ipc-based command-line client

## installation

### arch linux

install [`wallr-bin` from the aur](https://aur.archlinux.org/packages/wallr-bin) with an aur helper, for example:

```sh
paru -S wallr-bin
```

the aur package and prebuilt release archive currently target x86_64 linux.

### github release

the release archive contains the `wallr` client, `wallr-daemon`, and documentation. current prebuilt archives are for x86_64 linux.

```sh
curl -fL https://github.com/programmersd21/wallr/releases/latest/download/wallr-linux-amd64.tar.gz -o wallr-linux-amd64.tar.gz
tar -xzf wallr-linux-amd64.tar.gz
sudo install -m 755 wallr wallr-daemon /usr/local/bin/
```

release binaries statically link ffmpeg. wayland libraries and a working gpu driver are still required at runtime.

### nix

run the flake package on linux:

```sh
nix run github:programmersd21/wallr
```

### cargo

install a published crates.io release:

```sh
cargo install wallr
```

cargo builds link against system ffmpeg. install rust 1.90 or newer, ffmpeg development libraries for libavcodec, libavformat, libavutil, and libswscale, wayland development files, pkg-config, and libclang first. package names vary by distribution.

## quick start

```sh
wallr set ~/Pictures/wallpaper.jpg
wallr set ~/Videos/loop.mp4 --fps 30
wallr set ~/Pictures/wallpaper.jpg --effect grow --duration 850ms
wallr monitor list
wallr ipc info
```

the first wallpaper command starts the daemon when `daemon.auto_start` is enabled. to run it in a terminal, use `wallr daemon` or `wallr-daemon`.

## compositor compatibility

wallr requires a wayland compositor that implements `wlr-layer-shell`. support depends on the compositor exposing that protocol:

| compositor | status |
|:--|:--|
| hyprland | supported |
| sway | supported |
| niri | supported, including per-workspace wallpapers; add the layer rule below so the wallpaper sits behind the desktop |
| mangowm | supported |
| kde plasma wayland | conditional on layer-shell support in the compositor version |
| gnome/mutter | unsupported; the required protocol is not provided |
| x11 | unsupported |

for niri, add this to `~/.config/niri/config.kdl`:

```kdl
layer-rule {
    match namespace="^wallr$"
    place-within-backdrop true
}
```

see [compositor support](docs/compositor-support.md) for notes and reporting guidance.

## video and gpu rendering

video decoding and gpu rendering are separate parts of the pipeline. ffmpeg decodes frames. wgpu renders them and uses vulkan or gles on linux. a gpu-backed renderer does not mean the video decoder is hardware-accelerated.

with `video.hw_decode: auto`, wallr tries a compatible nvdec or va-api device when available and falls back to software decoding. you can select `nvdec`, `vaapi`, or `software` in the configuration. hardware decoding requires a compatible gpu, driver, and ffmpeg build. the active decoder is shown by:

```sh
wallr ipc info
```

the video pipeline and per-output decoder behavior are described in [video and animated wallpapers](docs/video-wallpaper.md).

## cli

| command | purpose |
|:--|:--|
| `wallr set <path>` | apply an image, gif, or video |
| `wallr monitor list` | list connected outputs |
| `wallr history` | list recent wallpapers |
| `wallr history restore <index>` | restore a saved wallpaper |
| `wallr config get <key>` | read a configuration value |
| `wallr config set <key> <value>` | update a configuration value |
| `wallr reload` | reload configuration |
| `wallr doctor` | check the wayland session and dependencies |
| `wallr ipc pause` / `resume` | control live playback |
| `wallr ipc seek <time>` | seek video playback |
| `wallr ipc info` / `status` | inspect daemon and output state |
| `wallr quit` | stop the daemon |

set-specific options include `--monitor`, `--mode`, `--fps`, `--theme`, `--no-theme`, `--effect`, and `--duration`. run `wallr --help` or see the [cli reference](docs/cli-reference.md) for all commands and options.

## configuration

the default configuration file is `~/.config/wallr/config.yaml`. create or inspect it with:

```sh
wallr config path
wallr config get wallpaper.mode
```

a minimal configuration looks like this:

```yaml
wallpaper:
  mode: fill
  loop_video: true

theme:
  provider: matugen

daemon:
  auto_start: true
  max_fps: 60

video:
  hw_decode: auto
  preferred_gpu: auto
  preload_frames: 2
```

see [configuration](docs/config-reference.md) for all settings and defaults. video audio is not supported and remains muted.

## supported formats

| kind | formats |
|:--|:--|
| still images | png, jpeg, webp |
| animation | gif |
| video files | mp4, webm, mkv, mov, avi, m4v |

video file extensions are recognized by wallr; actual codec support depends on the ffmpeg libraries and decoder available on the system. animated apng is not supported.

## building from source

source builds require rust 1.90 or newer, ffmpeg development libraries, wayland development files, pkg-config, and libclang. then build both binaries with:

```sh
git clone https://github.com/programmersd21/wallr.git
cd wallr
cargo build --workspace --release --locked
```

the optional `static-ffmpeg` feature is for static ffmpeg builds. see [the setup script](scripts/install-static-ffmpeg.sh) and [release workflow](.github/workflows/release.yml) for the pinned linux release toolchain.

## architecture

```text
wallr client ── unix socket ── wallr-daemon ── wayland compositor
                                  ├── wl_shm for eligible static images
                                  └── shared wgpu renderer
                                       ├── transitions and image effects
                                       └── per-output live media playback
```

the daemon owns output state and surfaces. one wgpu device and the rendering pipelines are reused across outputs; surfaces and video textures remain output-specific. video decoding uses ffmpeg. identical video outputs currently use separate decoders. static images can avoid gpu initialization when the shared-memory path is available.

see [architecture](docs/architecture.md) for resource ownership and platform details.

## troubleshooting

- **wallr reports a missing layer-shell protocol:** use a compositor listed above. gnome/mutter and x11 are not supported.
- **the wallpaper is not behind niri windows:** add the niri layer rule shown above.
- **video does not start or hardware decoding is unavailable:** run `wallr ipc info`; try `video.hw_decode: software` to check the software path.
- **a theme tool is missing:** install the selected provider or set `theme.provider: none`.

for a useful bug report, include the compositor and driver versions, the output of `wallr doctor`, and relevant daemon logs. see [contributing](CONTRIBUTING.md).

## documentation

- [cli reference](docs/cli-reference.md)
- [configuration reference](docs/config-reference.md)
- [compositor support](docs/compositor-support.md)
- [video and animated wallpapers](docs/video-wallpaper.md)
- [transitions and effects](docs/effects-reference.md)
- [cookbook](docs/cookbook.md)
- [matugen integration](docs/matugen-integration.md)
- [architecture](docs/architecture.md)
- [benchmarks and methodology](docs/benchmarks.md)
- [0.13.0 release readiness](docs/release-readiness.md)
- [changelog](CHANGELOG.md)

## contributing

bug reports and pull requests are welcome. read [contributing](CONTRIBUTING.md) before opening a pull request.

## license

wallr is licensed under the mit license. see [license](LICENSE).
