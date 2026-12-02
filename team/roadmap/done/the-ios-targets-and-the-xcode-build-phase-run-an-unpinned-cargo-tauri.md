# The iOS targets and the Xcode build phase run an unpinned cargo tauri

Status: shipped in v0.137.0: the iOS targets and Xcode's build phase resolve the pinned tauri-cli through `desktop`'s target, in the owner's baseline commit `f0dba0b10` (reviewed in ReviewA1 report 1); read by the stand-in suite in `make build-matrix-check` on every gate of the round and on the owner's Mac at `e21408128`, where `ios-build` passed with the pinned 2.12.6 (acceptance 2); closed at [v0.137.0](../../release/release-v0.137.0.md). Record before the close: accepted for v0.137.0 by the owner on 2026-11-29, after the v0.136.0 release ("create them too, all of them"); not started.

Record: found at the v0.136.0 release, in the review of the tauri-cli pin, as one of its candidate rows ([release-v0.136.0](../../release/release-v0.136.0.md), "Candidate rows for the owner").

## What is there now

Read at `a66aa5b7d`, by reading; nothing was run on a Mac.

- The root `Makefile`'s `ios-dev` (`Makefile:225-226`), `ios-build` (`:229-230`) and `ios-install-device` (`:264-268`) run a bare `cargo tauri ios ...` in `mobile/ios`. `ios-install-sim` runs through `ios-build` (`:254`).
- None of them depends on `desktop/Makefile`'s `tauri-cli` target or runs the repository's `.build-tools/tauri-cli/bin/cargo-tauri`. So on a Mac with only the pinned install, `cargo tauri` is not a known command, and with a global `cargo-tauri` at any version that one runs.
- The Xcode project's build phase runs `cargo tauri ios xcode-script ...` (`mobile/ios/gen/apple/project.yml:85`, generated into `mobile/ios/gen/apple/chan-ios.xcodeproj/project.pbxproj:270`), which resolves the same way from the environment `xcodebuild` inherits.
- `mobile/ios` is a workspace member (`Cargo.toml:26`) and builds against the same locked runtime as the desktop, `tauri` 2.12.4 (`Cargo.lock:7634-7635`). No workflow builds the iOS app, so no CI run reads which CLI these targets use.

## Desired contract

1. `make ios-dev`, `ios-build`, `ios-install-sim` and `ios-install-device` run the CLI that `desktop/Makefile` pins, installing it under `.build-tools/tauri-cli` when needed, on the same terms as the desktop targets ([the version-check row](the-desktop-makefile-runs-any-installed-tauri-cli-without-checking-its-version.md)).
2. The Xcode build phase, run from those targets, reaches the same CLI.

## Boundaries

- The root `Makefile`'s `ios-*` recipes, and `mobile/ios/gen/apple/project.yml` with its generated project only if the build phase cannot reach the pinned CLI through the environment the targets give it.
- Not changed: the iOS app, the iOS crate, the pinned version.

## Acceptance

1. A stand-in test in the shape of `scripts/test-desktop-package-version.py`, red at the base: with only a pinned `.build-tools` stand-in, `make -n` or a run of each `ios-*` target that bundles calls the pinned tool; with a global stand-in at another version, the global one is not run.
2. On the owner's Mac, `make ios-build` with no global `cargo-tauri` builds the simulator app, and with a global 2.13.0 present it reports and runs 2.12.6, in the build phase too.

## Open points for the owner

- Acceptance 2 needs the owner's Mac or a macOS guest with Xcode; the team has none. Recommended: the stand-in test merges first, and the Mac reading is a short owner-step brief at the next release.
