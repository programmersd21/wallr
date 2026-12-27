# transitions

choose a transition with `wallr set <path> --effect <name>`. without an
explicit effect, wallr uses a linear crossfade.

| effect | aliases | behavior |
|:--|:--|:--|
| `fade` | `simple` | crossfade |
| `wipe` | | directional reveal |
| `slide` | `left`, `right`, `top`, `bottom` | reveal from an edge |
| `wave` | | reveal with a moving edge |
| `grow` | `center`, `any` | expand from a point |
| `outer` | | contract toward a point |
| `liquid_glass` | `liquid-glass` | refract and ripple during the crossfade |
| `cross_zoom` | `cross-zoom` | zoom through a blurred crossfade |
| `rgb_glitch` | `rgb-glitch` | shift color channels during the crossfade |
| `liquid_warp` | `liquid-warp` | warp both images as they crossfade |
| `light_sweep` | `light-sweep` | reveal the new image under a moving beam |
| `mosaic_dissolve` | `mosaic-dissolve` | reveal the new image in tiles |
| `ripple_wipe` | `ripple-wipe` | reveal the new image with expanding ripples |
| `doorway` | | open from the center like two doors |
| `swirl` | | rotate the images around the center |
| `pixelize` | | change pixel size during the transition |
| `tracing` | `edge_trace`, `edge-trace` | step back stage, dual-pen contour trace, then smooth feathered reveal |
| `character_trace` | `character-trace` | trace a contour before revealing the image |
| `colony` | `organic_colony`, `organic-colony` | reveal the image in merging clusters |

`any` chooses a random origin for a circular transition. `random` chooses a
random transition.

## options

- `-d, --duration <time>`: length, such as `800ms` or `1.2s`.
- `-o, --origin <preset|x,y>`: origin such as `center`, `top_left`, or a
  normalized coordinate pair.
- `-a, --angle <degrees>`: sweep angle for `wipe`.
- `--direction <x,y>`: direction for `wipe` or `slide`.
- `--easing <curve>`: `linear`, `ease_in`, `ease_out`, `ease_in_out`, or
  `bezier`.
- `--from <value>` and `--to <value>`: fade endpoints.
- `--frequency <hz>` and `--amplitude <value>`: wave parameters.
- `--softness <value>`: softness of the wipe edge.

```sh
wallr set ~/Pictures/wallpaper.png -e grow -o center -d 850ms
wallr set ~/Pictures/wallpaper.png -e wipe -a 45
wallr set ~/Pictures/wallpaper.png -e liquid_warp -a 1.5
wallr set ~/Pictures/wallpaper.png --duration 0 --no-theme
```

## custom WGSL effects

any `.wgsl` fragment shader in `$XDG_CONFIG_HOME/wallr/effects/` is also a
transition, selected by its filename. custom effects take no transition
parameters (`--effect` only); everything else (duration, scaling, monitors)
works as usual. see [custom WGSL effects](custom-effects.md) for the
interface, and `samples/effects/` for working examples.
