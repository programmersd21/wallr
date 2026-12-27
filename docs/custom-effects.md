# custom WGSL effects

drop a `.wgsl` file into the effects directory and wallr can use it as a
transition, no rebuild and no extra metadata:

```text
$XDG_CONFIG_HOME/wallr/effects/     (usually ~/.config/wallr/effects/)
├── smooth-wipe.wgsl
└── aurora-reveal.wgsl
```

the filename is the effect name: `smooth-wipe.wgsl` is selected with
`--effect smooth-wipe`. names are lowercase letters, digits and single
hyphens. working examples live in `samples/effects/`.

## writing an effect

one file, one fragment entry point named `fs_main`. wallr supplies the
fullscreen-triangle vertex shader, so there is no vertex boilerplate to write.
the fragment input mirrors it:

```wgsl
struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,   // screen-space 0..1, (0,0) top-left
}
```

bindings are fixed:

| group/binding | contents |
|---|---|
| `@group(0) @binding(0)` | previous wallpaper texture |
| `@group(0) @binding(1)` | previous wallpaper sampler |
| `@group(1) @binding(0)` | next wallpaper texture |
| `@group(1) @binding(1)` | next wallpaper sampler |
| `@group(2) @binding(0)` | uniforms below |

```wgsl
struct Uniforms {
    progress: f32,               // 0..1, eased by the transition's curve
    _padding: f32,
    resolution: vec2<f32>,       // output size in pixels
    image_resolution: vec2<f32>, // next wallpaper size in pixels
    old_image_resolution: vec2<f32>,
}
```

textures arrive already sized for the output by the normal image pipeline,
so sampling with `uv` directly is the common case. a shader should return the
previous texture at `progress == 0` and the next texture at `progress == 1`
exactly, like the shipped examples do.

sources are capped at 256 KiB. that is far more than a transition needs and
keeps a stray huge file from stalling the daemon.

## using, checking and reloading

```sh
wallr effects list                    # built-ins + discovered customs
wallr effects validate ./mine.wgsl    # parse/validate one file, no GPU touched
wallr set ~/Pictures/forest.jpg --effect aurora-reveal
wallr effects reload                  # recompile in the running daemon
```

compilation errors are reported, not fatal: the daemon keeps the previous
working pipeline for that effect (or falls back to reporting the error for a
first-time selection), playback continues, and `effects reload` prints the
diagnostics. deleting a file and reloading removes the effect; transitions
already running keep the pipeline they started with.
