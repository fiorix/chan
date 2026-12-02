# The shipped AppImages are built without the desktop entries check

Status: shipped in v0.137.0: the release build checks each shipped AppImage's desktop entries before signing, merged at `e87b29b75` with the bundled-tool verification at `573a01a76` and its edge cases at `68201a17f`; read in `release.yml` and `release-desktop.yml` dry runs on both architectures, with a planted fault red at the check before signing (acceptances 2 and 3); closed at [v0.137.0](../../release/release-v0.137.0.md). Record before the close: accepted for v0.137.0 by the owner on 2026-11-29, after the v0.136.0 release ("create them too, all of them"); not started.

Record: found at the v0.136.0 release, in the review of the tauri-cli pin, as one of its candidate rows ([release-v0.136.0](../../release/release-v0.136.0.md), "Candidate rows for the owner"). At that release's first cut, under tauri-cli 2.13.0, `make ci-linux` failed the AppImage entries check while the release dry run's two Linux desktop package jobs, which build the AppImages that ship, were green.

## What is there now

Read at `a66aa5b7d`, by reading.

- `scripts/check-desktop-entries.py --appimage` checks that an AppImage's root and its `usr/share/applications` hold Chan's desktop file alone and that it carries chan's three other entries. It needs `desktop-file-validate` (`scripts/check-desktop-entries.py:200-205`).
- Only `desktop/Makefile`'s `ci-linux` target runs it (`desktop/Makefile:102-112`). That target is reached through root `make pre-push`'s `host-build-check` (`Makefile:591`, `:598-599`, `:606-609`) and so by `make ci-linux` in `ci.yml` and by `release.yml`'s `linux-validate` (`.github/workflows/release.yml:109`, `:188`), every one of them on an x86_64 runner, building an AppImage that is not shipped.
- The AppImages that ship come from `release.yml`'s `linux-desktop-artifacts` (`.github/workflows/release.yml:515`), on amd64 and arm64 (`:534-540`): it runs `make chan-desktop` (`:621`), that is `desktop/Makefile`'s `build` (`desktop/Makefile:75-86`), which bundles and checks nothing, then signs the AppImage (`:636-662`) and uploads it (`:664-694`). The job already installs `desktop-file-utils` (`:580`).
- `release-desktop.yml`, the manual desktop dry run, does the same on Linux (`.github/workflows/release-desktop.yml:255-258`, signed at `:260-285`), and its apt step does not install `desktop-file-utils` (`:66-74`).
- So the arm64 AppImage is checked nowhere, and an amd64 regression that `linux-validate` does not see (a different cache, a different download of the AppImage tools at bundle time) ships green.

## Desired contract

1. Each job that builds an AppImage it uploads runs `scripts/check-desktop-entries.py --appimage` on that file before it signs it, and fails if the check fails: `release.yml`'s `linux-desktop-artifacts` on amd64 and arm64, and `release-desktop.yml`'s Linux leg.
2. The check runs on the same file that is signed and uploaded.

## Boundaries

- The two workflows' Linux desktop steps, and `release-desktop.yml`'s apt list. Running the check inside `desktop/Makefile`'s `build` target instead is acceptable if it does not change a local `make chan-desktop` on macOS or Windows.
- `scripts/check-build-matrix.py` may hold the step in place, in the shape of its other workflow contracts.
- Not changed: the check itself, the bundle, the signing.

The workflow text contract rejects the named conditional and error-ignoring shapes, but arbitrary shell can still skip a check (for example an early `exit 0`, an uncalled function or here-document, `true; set +e`, `eval "set +e"`, or `shopt -u -o errexit`) or reassign the payload between check and sign. Closing that open class needs one executable check-and-sign script with behavioral tests, rather than more text patterns.

## Acceptance

1. A build-matrix case, red at the base: each of the three Linux AppImage legs without the check step fails the contract.
2. A `release.yml` dry run (publishing off) with both Linux desktop legs green, their logs showing the check's pass on the amd64 and the arm64 AppImage, and a `release-desktop.yml` dispatch with its Linux leg green and the same pass in its log.
3. The check red on a broken AppImage in the shipped job: the dry run on a branch that plants a second desktop file at the AppImage root (or restores tauri-cli 2.13.0) fails at the check, before signing.
