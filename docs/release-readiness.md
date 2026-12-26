# 0.12.0 release readiness

Status recorded: 2026-12-26  
Repository: `programmersd21/wallr`  
Baseline: `de04fdf67c8eb9d94c9cc4f771404f0f5088d072`  
Current audited head: `db3d11d4622b524c73640f28510c4d53bfa662c6`

This checklist records what has actually been validated for 0.12.0. A green
CI run is necessary, but it does not establish compositor, GPU, decoder-driver,
or long-duration playback reliability.

## Completed

- [x] Workspace crate versions, lockfile metadata, and Nix package version
      identify 0.12.0.
- [x] Stable Rust CI passed, including formatting, shell syntax, architecture
      and release-configuration checks, workspace check, Clippy with warnings
      denied, workspace tests, and version consistency.
- [x] Rust 1.90 MSRV compatibility check and workspace tests passed.
- [x] Video integration fixtures fail with diagnostics when the FFmpeg CLI is
      missing or fixture generation fails.
- [x] Regression coverage was added for missing video presentation timestamps
      using the stream's nominal frame interval.
- [x] The 0.12.0 changelog and video/architecture documentation describe the
      timestamp fallback behavior.
- [x] Post-push CI passed:
      [workflow run 51907041201](https://github.com/programmersd21/wallr/actions/runs/51907041201).

## Still required before calling 0.12.0 release-ready

### Nix and packaging

- [ ] Run `nix flake check` on a supported Linux Nix environment.
- [ ] Run `nix build` and verify the resulting client and daemon binaries.
- [ ] Test the Nix-installed daemon in a real Wayland session, including runtime
      library discovery and FFmpeg loading.
- [ ] Verify the release archive build, binary contents, hardware-decoder
      capabilities, and checksums through the release workflow before tagging.

The flake enables package checks and includes FFmpeg in the test environment,
but this is configuration, not proof that an actual Nix build succeeded.

### Wayland, GPU, and media runtime

- [ ] Test static PNG/JPEG/WebP wallpapers and GIF playback.
- [ ] Test looping and non-looping video, including repeated loop boundaries.
- [ ] Test pause/resume immediately around a loop boundary.
- [ ] Test seeking while paused, after resume, and near end-of-stream.
- [ ] Test variable-frame-rate and media with missing or non-zero-start
      presentation timestamps.
- [ ] Test software decoding and each available hardware backend; confirm the
      reported active backend matches the frames actually decoded.
- [ ] Test hardware-to-software fallback after transfer failures where a
      reproducible failure can be induced safely.
- [ ] Test output hotplug, output removal, resolution changes, transform
      changes, integer scaling, and fractional scaling where supported.
- [ ] Test rapid wallpaper replacement and daemon shutdown during active
      playback.
- [ ] Run the soak test with representative image, GIF, and video media.
      The default script duration is 2 hours with 30-second sampling. Record the actual duration, compositor, GPU, driver, media, and resource measurements. A 4-hour run is optional for major playback or lifecycle changes, not a routine release requirement.

Useful commands:

```sh
scripts/soak.sh --media /path/to/image.png --media /path/to/animation.gif --media /path/to/video.mp4

# optional extended run for major playback changes
scripts/soak.sh --duration 14400 --media /path/to/image.png --media /path/to/video.mp4
nix flake check
nix build
```

The soak script defaults to 2 hours and samples every 30 seconds. It requires a running Wayland daemon and does not create virtual
outputs. Multi-output validation requires actual compositor-provided outputs.

## Release decision

Do not create the `v0.12.0` tag or publish release assets until the Nix,
packaging, and applicable runtime checks above have been completed and their
results reviewed. Record checks that cannot be run on the release machine as
limitations rather than marking them complete.

No release tag or public 0.12.0 release is recorded by this checklist.
