# contributing

wallr is a rust wayland wallpaper engine. builds require rust 1.90 or newer,
wayland development headers, and ffmpeg development libraries. static ffmpeg
builds are optional; prepare their toolchain with
`scripts/install-static-ffmpeg.sh`.

## build and test

install the matching packages for your distribution, then run:

```sh
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --release --locked
```

for a static-ffmpeg release build, run the helper above and then use the
export and cargo commands it prints.

the workspace contains three crates:

- `wallr-common`: shared cli, configuration, effect, and ipc types.
- `wallr-core`: daemon, wayland integration, rendering, media, and themes.
- `wallr`: the `wallr` client and `wallr-daemon` binaries.

for performance changes, record the wallr revision, compositor, gpu, driver,
display layout, input files, and tool versions. run benchmarks from a wayland
session and do not generalize results beyond the measured setup.

## code changes

add tests for behavior at public boundaries and regressions. keep errors
useful, avoid unused dependencies, and preserve configuration and ipc
compatibility unless a change is necessary.

new transitions usually require coordinated changes to the shader, effect
type, uniform mapping, and tests. new theme providers need a runner and a
`wallr doctor` availability check.

## preparing a release

prepare releases on a branch and open a pull request against `main`:

1. update the workspace version and internal dependency versions in
   `Cargo.toml`, then regenerate `Cargo.lock` with `cargo check --workspace`.
2. match the version in `flake.nix`, the crate readme dependency examples,
   the ci version checks, and the publish workflow's default version.
3. add a dated `CHANGELOG.md` entry describing the user-visible changes.
4. refresh nix inputs with `nix flake update`, review `flake.lock`, and run
   `nix flake check` and `nix build` on linux.
5. run the build and test checks above and merge the release pull request.
6. run the 2-hour runtime soak check with representative image, GIF, and video media in a real Wayland session; use the optional 4-hour run for major playback changes. See [release readiness](docs/release-readiness.md) for the command and remaining platform checks.
7. create and push a release tag from the merged release commit using
   `v<version>`, using the version being released. the version must match the cargo workspace
   version and have a matching changelog entry; the release workflow verifies
   these and that the checkout matches the tag before building binaries.
8. dispatch the separate **publish crates** workflow against the same release
   tag and workspace version, for example:

   ```sh
   gh workflow run publish.yml --ref vX.Y.Z -f version=X.Y.Z
   ```

   verify that both workflows succeed. the tag-triggered release workflow
   publishes github release assets; it does not publish crates to crates.io.

keep failed release tags intact and prepare a new patch version when correcting
release metadata. the release workflow does not check every preparation step,
including the version in `flake.nix`.

## pull requests

use a short commit subject that describes the change. summarize user-visible
behavior and link related issues in the pull request. run formatting, clippy,
tests, and relevant runtime checks before requesting review.

contributions are licensed under the [mit license](LICENSE).
