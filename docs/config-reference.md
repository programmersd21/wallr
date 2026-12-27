# configuration

wallr reads `~/.config/wallr/config.yaml` by default. pass `--config <path>`
to use another file. missing fields use these defaults:

```yaml
wallpaper:
  default: null
  mode: fill
  monitors: []
  loop_video: true
  mute: true
  workspaces:
    - name: code
      file: ~/Pictures/code.jpg

theme:
  provider: matugen

matugen:
  enabled: true
  mode: dark
  scheme: scheme-tonal-spot
  contrast: 0
  wait: true
  args: []

hooks:
  before: []
  after: []
  error: []

reload: []

daemon:
  auto_start: true
  socket: "$XDG_RUNTIME_DIR/wallr.sock"
  max_fps: 60

video:
  hw_decode: auto
  preferred_gpu: auto
  preload_frames: 2

history:
  limit: 50

effects:
  brightness: 0
  contrast: 1
  saturation: 1
  gamma: 1
  blur: 0
  grayscale: 0
  sepia: 0
  vignette: 0
```

`wallpaper.mode` accepts `fill`, `fit`, `stretch`, `center`, or `tile`.
`fill` covers and crops, `fit` preserves the full image with black margins,
and `center` displays at native pixel size, cropping oversized images. `stretch`
matches the output dimensions.
`wallpaper.monitors` contains entries with a required `name` and optional
`file`. On startup, a saved wallpaper takes priority; otherwise wallr uses the
matching monitor file, then `wallpaper.default`. `wallpaper.mute` remains
accepted for compatibility. Setting it to `false` prints a warning because
video audio is not supported and stays muted. Theme providers are `none`,
`matugen`, `wallust`, and `pywal`.

`daemon.max_fps` accepts 1 through 240; `null` or `0` disables the cap.
`video.hw_decode` accepts `auto`, `nvdec`, `vaapi`, or `software`.
`video.preferred_gpu` accepts `auto`, `integrated`, `discrete`, or an adapter
name. `video.preload_frames` is limited to 1 through 3 during playback.
`history.limit` sets the maximum entries saved per monitor.

`hooks.before` runs before a requested wallpaper is applied. If it fails,
wallr reports the error and leaves the current wallpaper in place. After-hooks,
theme generation, and reload commands run after a successful apply.

the `effects` values are validated when the config loads and applied to image,
gif, and video output. non-neutral effects use the gpu shader path, including
for zero-duration static wallpaper changes.

their accepted ranges are: brightness `-1` to `1`, contrast and saturation `0`
to `3`, gamma `0.1` to `4`, blur `0` to `32`, and grayscale, sepia, and
vignette `0` to `1`.

use `wallr config get <key>` and `wallr config set <key> <value>` to inspect
or change a setting. `wallr reload` validates the file before applying
supported live settings; invalid changes leave the current configuration in
place.
