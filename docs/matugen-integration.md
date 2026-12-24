# theme providers

the configured theme provider runs after a wallpaper change:

```yaml
theme:
  provider: matugen

matugen:
  enabled: true
  mode: dark
  scheme: scheme-tonal-spot
  contrast: 0
  wait: true
  args: []

reload:
  - waybar
```

`waybar` is an approved implicit `SIGUSR2` reload target. For other programs,
configure an explicit command, such as `my-barctl reload`.

wallr supports `matugen`, `wallust`, `pywal`, or `none`. install the selected
program separately. use `wallr doctor` to check which providers are available.

override the configured provider for one wallpaper:

```sh
wallr set wallpaper.jpg --theme matugen
wallr set video.mp4 --theme matugen
wallr set wallpaper.jpg --no-theme
```

for gif and video, wallr extracts a still frame for theme generation while
playback continues. the frame is cached and refreshed when the source file
changes.

## prevent loops

if matugen calls wallr to set its input image, disable theme generation on
that call:

```toml
[config.wallpaper]
command = "wallr set --no-theme {{ image }}"
set = true
```

otherwise matugen can invoke wallr, which invokes matugen again. matugen's
template hooks are separate from wallr's `reload` commands.
