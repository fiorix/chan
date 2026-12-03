# The Windows desktop's build id says dirty in every release

Status: not started; found by the v0.137.0 release smoke on the Windows VM (PlatformA 340, 2026-12-03).

## What exists

`release.yml`'s Windows packages job builds `chan.exe`, then creates `staging/` and `release-artifacts/` inside the checkout, then builds `chan-desktop`. The two folders are untracked and not ignored, and `desktop/src-tauri/build.rs` counts any `git status --porcelain` output as dirty, so the shipped desktop prints `chan-desktop X.Y.Z (build git-<sha>-dirty)` while the shipped CLI, built before the folders exist, prints a clean id. Read on the published 0.135.0 (`git-1bbdb2e47e90-dirty`) and 0.136.0 (`git-943464231434-dirty`) installers and on the 0.137.0 release installer (`git-e675e4252a92-dirty`), each by extracting `chan-desktop.exe` on a Linux host. Nothing reads the suffix but people and checks; it says the release was built from a changed tree when it was not.

## To do

- Stage the CLI zip and the installer outside the checkout (or ignore the two folders), so the desktop's build id is clean.
- Read the published desktop's `--version` at the next release, on Windows or by extraction.

Next: build.
