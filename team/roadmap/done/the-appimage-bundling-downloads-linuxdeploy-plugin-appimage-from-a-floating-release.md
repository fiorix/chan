# The AppImage bundling downloads linuxdeploy-plugin-appimage from a floating release

Status: shipped in v0.137.0: the bundling seeds linuxdeploy-plugin-appimage `1-alpha-20250213-1` from its upstream versioned release, checked by SHA-256, with no chan-hosted copy (the owner's survey answer), merged at `e87b29b75` with the runtime pin and bundle-cache verification at `573a01a76`; read by the seeding test red at the base, the arm64 shipped job green in a dry run, and `make ci-linux` green in CI; closed at [v0.137.0](../../release/release-v0.137.0.md). Record before the close: accepted for v0.137.0 by the owner on 2026-11-29, after the v0.136.0 release ("create them too, all of them"); not started.

Record: found at the v0.136.0 release, in the review of the tauri-cli pin, as one of its candidate rows ([release-v0.136.0](../../release/release-v0.136.0.md), "Candidate rows for the owner"): pinning the CLI does not pin every tool its AppImage bundling uses.

## What is there now

Read at `a66aa5b7d` and in the Tauri bundler's source, by reading, and in CI logs.

- Tauri's AppImage bundling downloads three tools at bundle time. In the `tauri-bundler` 2.10.4 source (the copy in the local cargo registry; tauri-cli 2.12.6 ships 2.10.6), `prepare_tools` in `src/bundle/linux/appimage/linuxdeploy.rs` fetches `AppRun` from the `apprun-old` release of `tauri-apps/binary-releases`, `linuxdeploy` from that repository's `linuxdeploy-07333c6` release, and `linuxdeploy-plugin-appimage-<arch>.AppImage` from the `continuous` release of `linuxdeploy/linuxdeploy-plugin-appimage` (`:208-262`). `continuous` is a release its project replaces with each build.
- Each is fetched with a plain download and no checksum, and only when the file is missing from the tools directory, which is `$XDG_CACHE_HOME/tauri` (`~/.cache/tauri`) by default (`:46-50`). A failed plugin download is logged and linuxdeploy falls back to its built-in plugin (`:250-262`).
- The bundler reads `TAURI_BUNDLER_TOOLS_GITHUB_MIRROR` and `TAURI_BUNDLER_TOOLS_GITHUB_MIRROR_TEMPLATE` to rewrite those GitHub URLs (`src/utils/http_utils.rs:20`, `:36`); that changes where a file comes from, not whether it is verified.
- Under the pinned CLI the plugin still comes from `continuous`: `release.yml`'s dry run 46227691588 with tauri-cli 2.12.6, its `linux validation` job, logs `Downloading https://github.com/linuxdeploy/linuxdeploy-plugin-appimage/releases/download/continuous/linuxdeploy-plugin-appimage-x86_64.AppImage`, as the runs under 2.13.0 did.
- Nothing in the repository controls it: no file names `linuxdeploy-plugin-appimage`, `~/.cache/tauri` or the bundler's mirror variables, no workflow caches or seeds the tools directory, and `desktop/src-tauri/tauri.conf.json`'s `bundle.linux.appimage` sets only `files`. Every CI runner and fresh guest downloads the plugin anew, while a developer's local machine keeps the first one it fetched.

## Desired contract

1. An AppImage that chan builds in CI, or through `desktop/Makefile`, is bundled with a `linuxdeploy-plugin-appimage` the repository names by version and SHA-256, for amd64 and arm64; a file that does not match fails the build before bundling.
2. The two other tools are held the same way if the same mechanism covers them at no extra cost.

## Boundaries

- A seeding step, in `desktop/Makefile` before its Tauri bundle or in the workflows, that places verified copies in the bundler's tools directory, with the versions and hashes in one place; or another mechanism the design finds.
- Not changed: the bundler, the tauri-cli pin, the AppImage's content beyond the tools' own effect.

## Acceptance

1. A test of the seeding step, red at the base: a wrong hash fails before Tauri runs; a right one leaves the bundler's log with no `Downloading` line for the plugin.
2. `make ci-linux` green with the seeded plugin, its AppImage entries check passing, and the shipped arm64 job green with its own.

## Open points for the owner

- Which plugin build to pin. `continuous` holds one build at a time, so the repository needs a copy it controls (a release asset of its own, or a pinned upstream build with its hash, if upstream keeps one). Recommended: a copy attached to a chan release or a tools release in this repository, named by hash, since an upstream `continuous` asset can vanish.
- Whether to hold the plugin at all, given linuxdeploy's built-in fallback. Recommended: hold it, because a tool that changes with no commit is the shape that let 2.13.0 change the AppImage unseen.
