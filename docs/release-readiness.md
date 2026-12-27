# 0.13.0 release readiness

status recorded: 2026-12-27
repository: `programmersd21/wallr`
baseline: `98bd50ec9ee909dc84e3b4988881920bdc5324d8` (the v0.12.0 tag)
current code audit head: `6122f00` (docs commit for niri/readme; see git log)

this checklist records what has actually been validated for 0.13.0. a green
ci run is necessary, but it does not establish compositor, gpu-ha, niri, or
dual-output behaviour, which need a matching live session.

## completed

- [x] workspace crate versions, lockfile metadata, publish workflow default,
      and nix package version identify 0.13.0.
- [x] `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
      -- -D warnings`, and `cargo test --workspace --locked` passed
      (35 wallr-common + 121 wallr-core tests, including custom-effect,
      video-scaling and niri parsing tests).
- [x] release binaries built and smoke-tested: `wallr effects list` /
      `effects validate` against the shipped examples under a scratch
      `XDG_CONFIG_HOME`.
- [x] wallpaper benchmark rerun in a live wayland session
      (`benchmarks/wallr-vs-awww.md`, wallr 0.13.0): idle rss 32.7 mib /
      pss 13.4 mib, 0.0% cpu; see `docs/benchmarks.md` for the breakdown.
- [x] video probe rerun (`benchmarks/video-20261227-072357.md`, generated
      1080p30 clip): software 171 fps / 0 dropped, vaapi hardware-active,
      nvdec unavailable on this host and reported as software fallback.
- [x] changelog, custom-effects, workspace-wallpapers, video, architecture,
      benchmarks and configuration docs describe the 0.13.0 behaviour.

## still required before calling 0.13.0 release-ready

### nix and packaging

- [x] `nix flake check` passed (all checks, x86_64-linux); derivation is
      `wallr-0.13.0`.
- [x] `nix build --no-link --print-out-paths` passed; `wallr --help` reports
      0.13.0 and `wallr-daemon` runs.
- [ ] verify the release archive build through the release workflow before
      tagging.

### live-session validation

- [x] hyprland (this host): a 0.13.0 test daemon with scratch config
      applied the workspace-1 assignment on startup via live monitor query
      (history shows the sample image), and quit cleanly afterwards with the
      original daemon untouched. switching workspaces via hyprctl could not
      be driven to completion because this hyprland build's lua dispatcher
      syntax rejects the documented forms, so the switch-triggered apply is
      covered by unit tests + the live query/startup path only.
- [ ] niri: live workspace switching with per-workspace wallpapers
      (development host runs hyprland; niri parsing is unit-tested only).
- [ ] dual-output: two outputs with the same and with different video
      sources (development host has a single attached output).
- [ ] 4k source on a 1080p output, checking decoder-side scaling visually
      and for frame pacing.
- [ ] soak run with representative image, gif and video media
      (`scripts/soak.sh`, 2h default).

## release decision

do not create the `v0.13.0` tag or publish release assets until the nix,
packaging, and applicable runtime checks above have been completed and
reviewed. record checks that cannot be run on the release machine as
limitations rather than marking them complete.

no release tag or public 0.13.0 release is recorded by this checklist.
