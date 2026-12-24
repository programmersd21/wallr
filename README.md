<div align="center">

# wallr

wallpaper playback for wayland

<p align="center">
  <a href="https://github.com/programmersd21/wallr"><img src="https://raw.githubusercontent.com/programmersd21/wallr/main/assets/demo.gif" alt="wallr transition demo" width="800"></a>
</p>

</div>

wallr sets image, gif, and video wallpapers on wayland compositors that support
`wlr-layer-shell`. a small command line client talks to a background daemon.
the daemon handles outputs, playback, rendering, and transitions.

## try it

```sh
wallr set wallpaper.jpg
wallr set video.mp4 --fps 30
wallr ipc status
```

the installed client reports its version like this:

```text
$ wallr --version
wallr 0.10.0
```

## install

with cargo:

```sh
cargo install wallr
```

on arch linux, install `wallr-bin` from the aur. with nix:

```sh
nix run github:programmersd21/wallr
```

release archives are on the [github releases page](https://github.com/programmersd21/wallr/releases).
they contain `wallr` and `wallr-daemon`.

## build

source builds need rust 1.90 or newer, wayland development headers, and ffmpeg
development libraries.

```sh
git clone https://github.com/programmersd21/wallr.git
cd wallr
cargo build --workspace --release --locked
```

the [static ffmpeg script](scripts/install-static-ffmpeg.sh) prepares the
toolchain used for static release builds.

## common commands

```sh
wallr set wallpaper.jpg -e grow -o center -d 850ms
wallr set video.mp4 --fps 30
wallr monitor list
wallr history
wallr history restore 2 --monitor DP-1
wallr ipc pause
wallr ipc seek 1:30
wallr doctor
```

`wallr --help`, `wallr set --help`, and `wallr ipc --help` show the available
options. the [cli reference](docs/cli-reference.md) has the full command list.

## configuration

the default file is `~/.config/wallr/config.yaml`. use `wallr config path` to
print the active path, or `wallr config get <key>` to read a setting. the
[configuration reference](docs/config-reference.md) lists fields and defaults.

## limits

wallr needs a wayland compositor with `wlr-layer-shell`; it does not support
x11. hardware video decoding depends on the device and driver. software
decoding is available as a fallback. static source builds use the system ffmpeg
development libraries; release archives use static ffmpeg.

## help

run `wallr doctor` for local diagnostics. for a bug report, include the
compositor version and `wallr doctor` output. see [contributing](CONTRIBUTING.md)
for build and test commands.

## more

- [transitions](docs/effects-reference.md)
- [video and animated wallpapers](docs/video-wallpaper.md)
- [compositor support](docs/compositor-support.md)
- [architecture](docs/architecture.md)
- [changelog](CHANGELOG.md)

wallr is available under the [mit license](LICENSE).
