# wallr-core

wallr's wayland daemon and rendering engine. it contains output management,
wgpu rendering, animated image and video playback, theme providers, and ipc.

```toml
[dependencies]
wallr-core = "0.10.0"
```

the optional `static-ffmpeg` feature enables static ffmpeg linking when the
required build libraries are available. in the repository, run
`scripts/install-static-ffmpeg.sh` to prepare the pinned linux toolchain.

- `static-ffmpeg`: statically link ffmpeg

## license

mit. see [license](../LICENSE).
