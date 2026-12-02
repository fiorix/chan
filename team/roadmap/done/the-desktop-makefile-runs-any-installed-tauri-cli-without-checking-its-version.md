# The desktop Makefile runs any installed tauri-cli without checking its version

Status: shipped in v0.137.0: `desktop/Makefile` checks `tauri --version` against its pin and reinstalls the pinned CLI under `.build-tools` when another version answers, in the owner's baseline commit `f0dba0b10` (reviewed in ReviewA1 report 1); read in an sdme guest with tauri-cli 2.13.0 installed globally, where `make -C desktop ci-linux` installed 2.12.6 under `.build-tools` and bundled with it (acceptance 3, at `5e7508dd2`), and on the Windows test VM in session 323, where make installed and ran the pinned 2.12.6 and left the global 2.12.4 unchanged (acceptance 4); closed at [v0.137.0](../../release/release-v0.137.0.md). Record before the close: accepted for v0.137.0 by the owner on 2026-11-29, after the v0.136.0 release ("create them too, all of them"); not started.

Record: found at the v0.136.0 release, in the review of the tauri-cli pin that release merged (`60ec60f54`): tauri-cli 2.13.0, published 2026-11-28, bundles an AppImage whose root desktop file is linuxdeploy's, and the pin to 2.12.6 is the repair ([release-v0.136.0](../../release/release-v0.136.0.md), "The tauri-cli pin", and its candidate rows). This row is the first of those candidates: the pin holds only where no other CLI is installed.

## What is there now

Read at `a66aa5b7d`, by reading.

- `desktop/Makefile:10` sets `TAURI_CLI_VERSION ?= 2.12.6`, and the install root is `.build-tools/tauri-cli` (`:15-16`).
- The `tauri-cli` target (`desktop/Makefile:49-55`) installs that version only when `command -v cargo-tauri` finds nothing on `PATH` and `.build-tools/tauri-cli/bin/cargo-tauri` is not executable. A found CLI's version is never read.
- The recipes pick the tool by file existence (`desktop/Makefile:30-31`): the `.build-tools` binary when it exists, at whatever version it was built, otherwise `cargo tauri`, which runs any `cargo-tauri` on `PATH` or in the cargo home. The comment above it says so (`:23-29`: "a stale global with no local install runs as is, by design", and "File-test picking ... rather than running the tool to validate it").
- That contradicts the house rule in `.agents/desktop.md:10`: "validate a tool by running it, not by testing for its file". `desktop/README.md:15` still says the Makefile installs "`tauri-cli` v2" if `cargo-tauri` is not already on `$PATH`.
- Every bundling target goes through it: `dev` (`:70`), `build` (`:75`, behind root `make chan-desktop`), `windows-installer` (`:88`), `ci-linux` (`:102`), `ci-macos` (`:114`), `ci-windows` (`:125`), `app-signed` (`:361`) and `app-notarized` (`:378`).
- Two ways a stale or floating CLI wins: a `.build-tools/tauri-cli` left by an earlier build at another version (a developer's local machine that built while the pin read `^2`, or a kept container: `packaging/sdme/build-chan-desktop.sh:93-117` reuses a running container and `:128-130` extracts the tree over `/root/chan` without removing `.build-tools`); or no `.build-tools` (a fresh checkout, or after root `make clean`, `Makefile:1101`) and a global `cargo-tauri` at another version. Both were met during the v0.136.0 release, outside its record: a kept gate guest had built 2.13.0 into its `.build-tools`, and the Windows test VM's `make -C desktop ci-windows` ran the VM's preinstalled 2.12.4.
- CI is not exposed today: every workflow that bundles installs `tauri-cli@2.12.6` on `PATH` first (the sites are listed in [the pin's contract row](nothing-holds-the-tauri-cli-pins-copies-equal-or-to-the-locked-tauri-runtime.md)), and a fresh runner has no `.build-tools`.
- `scripts/test-desktop-package-version.py` drives the target with stand-ins (`check_pinned_calls`, `:180-197`, with a `.build-tools` stand-in and a `PATH` stand-in) and checks which tool runs, not its version.

The Windows row that made the pinned tool run by its path ([the-desktop-makefiles-local-tauri-fallback-fails-on-windows](../done/the-desktop-makefiles-local-tauri-fallback-fails-on-windows.md)) required that the pinned tool outrank a stale one; it does once it is installed, but nothing installs it while another CLI is present.

## Desired contract

1. Every `desktop/Makefile` recipe that runs tauri runs a CLI whose `--version` reports `TAURI_CLI_VERSION`. A CLI on `PATH` at that version is used as today (CI installs it there, so CI compiles nothing).
2. A CLI at another version, under `.build-tools` or on `PATH`, is not run: the target installs the pinned version under `.build-tools/tauri-cli` (with `--force` over a stale one) and the recipes run that.
3. The Windows path keeps working: the pinned tool is still run by its path, with no `PATH` list.

## Boundaries

- `desktop/Makefile`'s `tauri-cli` target and its tool selection, their comments, `scripts/test-desktop-package-version.py`, and `desktop/README.md:15`.
- Not changed: the pinned version, the workflows' install steps, the iOS targets ([their own row](the-ios-targets-and-the-xcode-build-phase-run-an-unpinned-cargo-tauri.md)).

## Acceptance

1. Cases in `scripts/test-desktop-package-version.py`, red at the base: a `.build-tools` stand-in answering another version, and a `PATH` stand-in answering another version with no `.build-tools`, each lead to the pinned install and the pinned tool's run; a `PATH` stand-in answering the pinned version is run and nothing is installed.
2. A mutant that drops the version comparison fails those cases.
3. On a Linux guest with tauri-cli 2.13.0 installed globally and no `.build-tools`, `make -C desktop ci-linux` runs 2.12.6 and its AppImage entries check passes; at the base the same run uses 2.13.0 and the check fails.
4. A native Windows run of `make -C desktop ci-windows` on the Windows test VM, whose preinstalled CLI is 2.12.4, runs the pinned 2.12.6.
