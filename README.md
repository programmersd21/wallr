 <div align="center">

<img src="https://raw.githubusercontent.com/programmersd21/wallr/main/assets/logo.png" alt="wallr" width="340">

**animated wallpapers for wayland**

images, gifs, and videos for wayland compositors.

[demo](#demo) · [documentation](docs/README.md) · [contributing](CONTRIBUTING.md)

[![release](https://img.shields.io/github/v/release/programmersd21/wallr?style=for-the-badge&logo=github&logoColor=white&color=%23cba6f7&labelColor=%2311111b)](https://github.com/programmersd21/wallr/releases)
[![downloads](https://img.shields.io/github/downloads/programmersd21/wallr/total?style=for-the-badge&logo=github&logoColor=white&color=%2389b4fa&labelColor=%2311111b)](https://github.com/programmersd21/wallr/releases)
[![latest downloads](https://img.shields.io/github/downloads/programmersd21/wallr/latest/total?style=for-the-badge&logo=github&logoColor=white&color=%2374c7ec&labelColor=%2311111b)](https://github.com/programmersd21/wallr/releases)
[![license](https://img.shields.io/github/license/programmersd21/wallr?style=for-the-badge&logo=github&logoColor=white&color=%2394e2d5&labelColor=%2311111b)](LICENSE)

[![stars](https://img.shields.io/github/stars/programmersd21/wallr?style=for-the-badge&logo=github&logoColor=white&color=%23f9e2af&labelColor=%2311111b)](https://github.com/programmersd21/wallr/stargazers)
[![forks](https://img.shields.io/github/forks/programmersd21/wallr?style=for-the-badge&logo=github&logoColor=white&color=%23f5c2e7&labelColor=%2311111b)](https://github.com/programmersd21/wallr/forks)
[![last commit](https://img.shields.io/github/last-commit/programmersd21/wallr?style=for-the-badge&logo=github&logoColor=white&color=%23fab387&labelColor=%2311111b)](https://github.com/programmersd21/wallr/commits)
[![activity](https://img.shields.io/github/commit-activity/y/programmersd21/wallr?style=for-the-badge&logo=github&logoColor=white&color=%23a6e3a1&labelColor=%2311111b)](https://github.com/programmersd21/wallr/graphs/commit-activity)

[![rust](https://img.shields.io/badge/rust-1.90%2B-dea584?style=for-the-badge&logo=rust&logoColor=white&labelColor=%2311111b)](https://www.rust-lang.org)
[![wayland](https://img.shields.io/badge/wayland-wlr--layer--shell-b4befe?style=for-the-badge&logo=wayland&logoColor=white&labelColor=%2311111b)](https://wayland.freedesktop.org)
[![wgpu](https://img.shields.io/badge/wgpu-31-89dceb?style=for-the-badge&labelColor=%2311111b)](https://wgpu.rs)
[![ffmpeg](https://img.shields.io/badge/ffmpeg-dynamic%20%2F%20static-007808?style=for-the-badge&logo=ffmpeg&logoColor=white&labelColor=%2311111b)](https://ffmpeg.org)
[![linux](https://img.shields.io/badge/linux-x86__64-f38ba8?style=for-the-badge&logo=linux&logoColor=white&labelColor=%2311111b)](https://www.kernel.org)

</div>

## demo

<p align="center">
  <img src="https://raw.githubusercontent.com/programmersd21/wallr/main/assets/demo.gif" alt="wallr applying a wallpaper with a transition" width="800">
</p>

## about

wallr is a wallpaper daemon and cli for linux wayland sessions, written in rust.

it supports static images, animated gifs, and video wallpapers through `wlr-layer-shell`. static images use shared-memory buffers when possible, while wgpu handles transitions, effects, and live media rendering.

wallr is designed around shared rendering resources, independent output state, and a lightweight daemon-client architecture.

## features

- static images with a low-overhead `wl_shm` rendering path
- animated gif and ffmpeg-powered video wallpapers
- timestamp-based video playback with pause, resume, and seeking
- configurable frame-rate limits
- fill, fit, stretch, center, and tile scaling modes
- gpu-accelerated transitions, image effects, and your own custom WGSL effects (drop a shader in `~/.config/wallr/effects/`, no rebuild)
- multiple outputs, hotplug handling, and per-output or per-workspace (niri/hyprland) wallpaper state
- monitor-aware video: decoded frames are downscaled to each output's size before queueing and upload
- optional matugen, wallust, and pywal integration
- wallpaper history and restoration
- daemon and ipc-based cli

## ✨ what's new in 0.13.0

- **custom WGSL effects:** write one fragment shader, put it in
  `~/.config/wallr/effects/`, select it with `--effect <name>`. validate and
  hot-reload it with `wallr effects validate|reload`. see
  [custom effects](docs/custom-effects.md) and the examples in
  `samples/effects/`.
- **per-workspace wallpapers:** a different wallpaper per workspace on niri
  and hyprland, switched automatically as you move between them. see
  [workspace wallpapers](docs/workspace-wallpapers.md).
- **monitor-aware video scaling:** a 4k source on a 1080p monitor is
  downscaled decoder-side, so frame memory tracks the monitor, not the
  source. video queues are byte-capped at 128 mib per decoder.

## installation

### arch linux

install [`wallr-bin` from the aur](https://aur.archlinux.org/packages/wallr-bin):

```sh
paru -S wallr-bin
```

### github releases

download the latest prebuilt archive:

```sh
curl -fL https://github.com/programmersd21/wallr/releases/latest/download/wallr-linux-amd64.tar.gz -o wallr-linux-amd64.tar.gz
tar -xzf wallr-linux-amd64.tar.gz
sudo install -m 755 wallr wallr-daemon /usr/local/bin/
```

the release archive includes the `wallr` client, `wallr-daemon`, and documentation. prebuilt binaries currently target x86_64 linux.

ffmpeg is statically linked in release binaries. wayland libraries and a working gpu driver are still required at runtime.

### nix

run wallr directly through its flake:

```sh
nix run github:programmersd21/wallr
```

### cargo

install the published crates.io release:

```sh
cargo install wallr
```

cargo builds link against system ffmpeg. you'll need rust 1.90 or newer, ffmpeg development libraries (`libavcodec`, `libavformat`, `libavutil`, and `libswscale`), wayland development files, `pkg-config`, and `libclang`.

## 🚀 quick start

```sh
# static image
wallr set ~/Pictures/wallpaper.jpg
# looping video, capped at 30 fps
wallr set ~/Videos/loop.mp4 --fps 30
# image with a transition
wallr set ~/Pictures/wallpaper.jpg --effect grow --duration 850ms
# inspect your setup
wallr monitor list
wallr ipc info
```

the first wallpaper command starts the daemon when `daemon.auto_start` is enabled.

to start it manually:

```sh
wallr daemon
```

## compositor support

wallr requires a wayland compositor implementing `wlr-layer-shell`.

| compositor | support |
|:--|:--|
| hyprland | supported, including per-workspace wallpapers |
| sway | supported |
| niri | supported, including per-workspace wallpapers |
| mangowm | supported |
| kde plasma wayland | depends on compositor layer-shell support |
| gnome/mutter | unsupported |
| x11 | unsupported |

### niri configuration

add the following layer rule to `~/.config/niri/config.kdl` to place wallpapers behind desktop windows:

```kdl
layer-rule {
    match namespace="^wallr$"
    place-within-backdrop true
}
```

see [compositor support](docs/compositor-support.md) for additional details.

## video and gpu rendering

wallr uses ffmpeg for video decoding and wgpu for rendering. these are separate parts of the pipeline.

with `video.hw_decode: auto`, wallr attempts compatible nvdec or va-api hardware decoding when available, falling back to software decoding when necessary.

available decoder options:

- `auto`
- `nvdec`
- `vaapi`
- `software`

hardware decoding depends on the gpu, driver, and ffmpeg build.

inspect the active decoder and output state with:

```sh
wallr ipc info
```

see [video and animated wallpapers](docs/video-wallpaper.md) for implementation details.

## cli reference

| command | description |
|:--|:--|
| `wallr set <path>` | apply an image, gif, or video |
| `wallr monitor list` | list connected outputs |
| `wallr history` | list recent wallpapers |
| `wallr history restore <index>` | restore a wallpaper |
| `wallr config get <key>` | read a configuration value |
| `wallr config set <key> <value>` | update a configuration value |
| `wallr reload` | reload configuration |
| `wallr doctor` | check session and dependencies |
| `wallr ipc pause` / `resume` | control playback |
| `wallr ipc seek <time>` | seek video playback |
| `wallr ipc info` / `status` | inspect daemon state |
| `wallr quit` | stop the daemon |

additional `wallr set` options include `--monitor`, `--mode`, `--fps`, `--theme`, `--no-theme`, `--effect`, and `--duration`.

run `wallr --help` for the complete command reference.

## configuration

the default configuration file is:

```text
~/.config/wallr/config.yaml
```

inspect its location and current values with:

```sh
wallr config path
wallr config get wallpaper.mode
```

example configuration:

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

see the [configuration reference](docs/config-reference.md) for all available settings and defaults.

video audio is not supported. video wallpapers remain muted.

## supported formats

| type | formats |
|:--|:--|
| images | png, jpeg, webp |
| animation | gif |
| video | mp4, webm, mkv, mov, avi, m4v |

actual video codec support depends on the ffmpeg libraries and available decoders. animated apng is not supported.

## building from source

requirements:

- rust 1.90+
- ffmpeg development libraries
- wayland development files
- `pkg-config`
- `libclang`

build both binaries:

```sh
git clone https://github.com/programmersd21/wallr.git
cd wallr
cargo build --workspace --release --locked
```

the optional `static-ffmpeg` feature is intended for static ffmpeg builds.

see [the setup script](scripts/install-static-ffmpeg.sh) and [release workflow](.github/workflows/release.yml) for the release build configuration.

## architecture

```text
wallr client
    │
    └── unix socket
          │
          ▼
      wallr-daemon
          │
          ▼
    wayland compositor
          │
          ├── wl_shm
          │    └── eligible static images
          │
          └── shared wgpu renderer
                ├── transitions and effects
                └── per-output live media
```

the daemon owns output state and wayland surfaces.

a shared wgpu device and rendering pipelines serve all outputs, while surfaces and video textures remain output-specific. video decoding currently uses separate ffmpeg decoders per output, including when multiple outputs display the same video.

eligible static images can bypass gpu initialization through the shared-memory rendering path.

see [architecture](docs/architecture.md) for more details.

## troubleshooting

- **missing layer-shell protocol:** check whether your compositor supports `wlr-layer-shell`.
- **wallpaper appears above niri windows:** add the niri layer rule shown above.
- **video fails to start:** inspect `wallr ipc info` and check your ffmpeg build.
- **hardware decoding unavailable:** try `video.hw_decode: software` to verify the software decoding path.
- **theme integration fails:** install the selected provider or set `theme.provider: none`.

when reporting a bug, include your compositor and driver versions, the output of `wallr doctor`, and relevant daemon logs.

## 📚 documentation

- [cli reference](docs/cli-reference.md)
- [configuration reference](docs/config-reference.md)
- [compositor support](docs/compositor-support.md)
- [video and animated wallpapers](docs/video-wallpaper.md)
- [transitions and effects](docs/effects-reference.md)
- [custom WGSL effects](docs/custom-effects.md)
- [workspace wallpapers](docs/workspace-wallpapers.md)
- [cookbook](docs/cookbook.md)
- [matugen integration](docs/matugen-integration.md)
- [architecture](docs/architecture.md)
- [benchmarks and methodology](docs/benchmarks.md)
- [0.13.0 release readiness](docs/release-readiness.md)
- [changelog](CHANGELOG.md)

## contributing

bug reports, feedback, and pull requests are welcome.

read [contributing](CONTRIBUTING.md) before submitting changes.

## ai transparency

ai tools are used as part of the development process. code, documentation, and proposed changes are reviewed and tested before being included in releases.

development decisions, project direction, testing, and release responsibility remain with the human maintainer(s).

## license

wallr is licensed under the [mit license](LICENSE).
