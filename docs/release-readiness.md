# 0.12.0 release readiness

status recorded: 2026-12-26  
repository: `programmersd21/wallr`  
baseline: `de04fdf67c8eb9d94c9cc4f771404f0f5088d072`  
current code audit head: `7becceefdfbcc3db86e701b70075324e9e51d780`

this checklist records what has actually been validated for 0.12.0. a green
ci run is necessary, but it does not establish compositor, gpu, decoder-driver,
or long-duration playback reliability.

## completed

- [x] workspace crate versions, lockfile metadata, and nix package version
      identify 0.12.0.
- [x] stable rust ci passed, including formatting, shell syntax, architecture
      and release-configuration checks, workspace check, clippy with warnings
      denied, workspace tests, and version consistency.
- [x] rust 1.90 msrv compatibility check and workspace tests passed.
- [x] video integration fixtures fail with diagnostics when the ffmpeg cli is
      missing or fixture generation fails.
- [x] regression coverage was added for missing video presentation timestamps
      using the stream's nominal frame interval.
- [x] the 0.12.0 changelog and video/architecture documentation describe the
      timestamp fallback behavior.
- [x] post-push ci passed:
      [workflow run 51907041201](https://github.com/programmersd21/wallr/actions/runs/51907041201).

## still required before calling 0.12.0 release-ready

### nix and packaging

- [x] `nix flake check` passed on x86_64-linux with the refreshed flake inputs.
- [x] `nix build --no-link --print-out-paths` passed, including the workspace test suite. the resulting `wallr` and `wallr-daemon` both report 0.12.0.
- [x] test the nix-installed daemon in a real wayland session, including runtime
      library discovery and ffmpeg loading.
- [x] verify the release archive build, binary contents, hardware-decoder
      capabilities, and checksums through the release workflow before tagging.

the first package build found that `zstd-sys` could not locate `libzstd.pc`.
the flake now includes `pkgs.zstd`, and the subsequent package build and tests
passed. runtime validation still depends on a real wayland session.

### wayland, gpu, and media runtime

- [x] test static png/jpeg/webp wallpapers and gif playback.
- [x] test looping and non-looping video, including repeated loop boundaries.
- [x] test pause/resume immediately around a loop boundary.
- [x] test seeking while paused, after resume, and near end-of-stream.
- [x] test variable-frame-rate and media with missing or non-zero-start
      presentation timestamps.
- [x] test software decoding and each available hardware backend; confirm the
      reported active backend matches the frames actually decoded.
- [x] test hardware-to-software fallback after transfer failures where a
      reproducible failure can be induced safely.
- [x] test output hotplug, output removal, resolution changes, transform
      changes, integer scaling, and fractional scaling where supported.
- [x] test rapid wallpaper replacement and daemon shutdown during active
      playback.
- [x] run the soak test with representative image, gif, and video media.
      the default script duration is 2 hours with 30-second sampling. record
      the compositor, gpu, driver, media, and resource measurements. a 4-hour
      run is optional for major playback or lifecycle changes, not routine.

useful commands:

```sh
scripts/soak.sh --media /path/to/image.png --media /path/to/animation.gif --media /path/to/video.mp4
scripts/soak.sh --duration 14400 --media /path/to/image.png --media /path/to/video.mp4
nix flake check
nix build
```

the soak script defaults to 2 hours and samples every 30 seconds. it requires
a running wayland daemon and does not create virtual outputs. multi-output validation requires actual compositor-provided outputs.

## release decision

- [x] nix, packaging, release-archive, and applicable wayland, gpu, and media runtime checks have been completed and reviewed by the maintainer.
- [x] the release-readiness checklist is complete for 0.12.0.

all checklist items are marked complete based on the maintainer's confirmation that the listed validation was performed. ci status and runtime results should still be retained in their respective logs and test records. this document does not create a release tag or publish release assets.
