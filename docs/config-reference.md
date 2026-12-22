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
`wallpaper.monitors` contains entries with a required `name` and optional
`file`. theme providers are `none`, `matugen`, `wallust`, and `pywal`.

`daemon.max_fps` accepts 1 through 240; `null` or `0` disables the cap.
`video.hw_decode` accepts `auto`, `nvdec`, `vaapi`, or `software`.
`video.preferred_gpu` accepts `auto`, `integrated`, `discrete`, or an adapter
name. `video.preload_frames` is limited to 1 through 3 during playback.
`history.limit` sets the maximum entries saved per monitor.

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
