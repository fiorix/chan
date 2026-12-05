# chan-desktop

Desktop edition of [chan](https://chan.app), a supercharged terminal emulator. What chan is, and where the desktop fits in it, is in the root [README](../README.md) and in [`../design.md`](../design.md); the desktop's own design is [`design.md`](design.md).

chan-desktop is a Tauri shell: it puts chan's windows on the desktop, embeds the server for local work, reaches devservers over a TCP tunnel or through a self-hosted gateway, and is the `chan` and `cs` command line at the same time. One process supervises every standalone terminal, every local workspace and every connected devserver, so their windows sit side by side and share one launcher. Every window shows the workspace app the standalone `chan` binary also serves; the desktop adds native windows, menus, dialogs and transfers around it.

## Download

Notarized macOS builds, signed Windows installers, and Linux builds (`.AppImage`, `.deb`, `.rpm`) are published on https://chan.app. End users should grab the build from there rather than building from source.

chan-desktop requires macOS 14.4 (Sonoma) or later, the first macOS whose WebKit runs Chan's pages. Its self-updater refuses an update whose published macOS minimum exceeds the running version and keeps the installed app. See [Self-update](design.md#self-update) for the update metadata and checks.

## Build and run

Requirements: stable Rust (pinned in `rust-toolchain.toml`) and npm for the embedded web build. The Makefile builds the embedded web bundle (`web/dist`) and installs the pinned `tauri-cli` version under the repository's `.build-tools/tauri-cli` unless `cargo-tauri` on `$PATH` or under `.build-tools` already reports that version.

Linux AppImage builds also require Python 3 and curl, with network access the first time the tools are seeded. [`packaging/desktop/linuxdeploy-tools.json`](../packaging/desktop/linuxdeploy-tools.json) pins AppRun, linuxdeploy, its AppImage plugin, and the type 2 runtime for each architecture by URL and SHA-256. [`seed-linuxdeploy-tools.py`](../packaging/desktop/seed-linuxdeploy-tools.py) verifies the downloads and places them under `.build-tools/tauri-appimage-cache`; the Makefile passes that isolated cache and pinned runtime to Tauri, then checks the bundler's tool names and bytes and verifies that the output AppImage embeds the pinned runtime. Linux `make build` requires Tauri's AppImage output under `<repo>/target/release/bundle/appimage`, so a custom `CARGO_TARGET_DIR` elsewhere is unsupported for this target. A later build re-verifies the pristine source copies and restores linuxdeploy after the bundler modifies it.

When bumping `tauri-cli`, inspect the new `tauri-bundler` AppImage cache names, its linuxdeploy mutation and runtime handoff, update the manifest and seeder contract together, then run `make build-matrix-check` and a network-disabled AppImage bundle after seeding. A changed cache name, tool byte pattern or runtime must fail the post-bundle verification until the pins are updated.

After changing a desktop sdme rootfs template, set `REBUILD_ROOTFS=1` for the first `packaging/sdme/build-chan-desktop.sh` run; an existing rootfs otherwise retains its old packages, including a missing Python 3 installation.

```bash
make dev      # cargo tauri dev (launch the desktop app in dev mode)
make build    # compile and package release bundles for the host platform
make check    # cargo check
make clean    # cargo clean
```

On Linux, use `make build` to package the AppImage with the shared `chan-desktop.desktop` identity; its bundle-only configuration and public asset filename are applied by the Makefile. The packaging details are in the [contributor guide](../.agents/desktop.md#dev-loop).

The desktop app stores its config at `~/.chan/desktop/config.json` -- the same `~/.chan` home as the CLI registry, not a separate OS app-data directory.

## Runtime shapes

- Local: desktop serves this machine's standalone terminals and workspaces from its embedded `chan-server` host.
- Devserver: desktop connects to a configured `chan devserver` and mirrors its library-managed windows.
- Gateway: desktop signs in to a gateway and projects its authenticated devserver roster into the launcher.

There is no local sidecar fallback mode and no arbitrary URL attachment. A standalone `chan serve` remains an independent browser-served process; when a desktop is already running, the CLI handoff asks it to open the registered workspace instead.

## License

Apache 2.0. See [LICENSE](./LICENSE).
