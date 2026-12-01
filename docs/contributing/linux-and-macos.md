# Building and testing chan on Linux and macOS

chan's gates run on Linux (the canonical CI target) and macOS. The reproducible way to get a Linux environment locally on either host is `sdme`, the project's systemd-nspawn container manager: on a Linux host you run `sdme` directly; on macOS you run it inside a Linux VM via `lima`.

`sdme` is a local-development tool only. CI does not use it: GitHub Actions runs on its own ubuntu runners, natively, with apt-installed dependencies and service containers. The two setups are deliberately different; see "How this maps to CI" at the end.

This page covers the local Linux flow. The core build and test commands on your host (fmt, clippy, tests, web) are in [`CONTRIBUTING.md`](../../CONTRIBUTING.md); the gateway's Postgres-backed tests are in [`gateway/docs/dev-setup.md`](../../gateway/docs/dev-setup.md).

## Prerequisites

- **Linux**: install the systemd/nspawn host tooling sdme needs, then sdme itself. On Debian/Ubuntu:

  ```sh
  sudo apt install systemd-containers          # provides systemd-nspawn (systemd-container on older releases)
  curl -fsSL https://sdme.io/install.sh | sudo sh
  ```

  Run every `sdme ...` command below directly (no `limactl` prefix, no alias).
- **macOS**: sdme needs systemd, so it runs inside a Lima Ubuntu VM. Install Lima, start the VM, then install the same tooling and sdme inside it:

  ```sh
  brew install lima
  limactl start default                                   # Ubuntu, systemd, host networking
  limactl shell default -- sudo apt install -y systemd-containers
  limactl shell default -- sh -c 'curl -fsSL https://sdme.io/install.sh | sudo sh'
  alias sdme='limactl shell default sudo sdme'            # then the examples read verbatim
  ```

  Every command below uses the explicit `limactl shell default sudo sdme ...` form (substitute your VM name for `default`); the alias collapses it to `sdme ...` interactively. Scripts and agents use the explicit form, where an interactive alias does not resolve.

Two macOS specifics:

- `lima` exposes your home directory to the VM read-only via virtiofs, so the VM can read the repo at the same path. `sdme` containers have their own rootfs and do not inherit that mount: move files in with `sdme cp` (below).
- `sdme` containers use host networking, so a service listening on `:PORT` inside a container is reachable at `localhost:PORT` from macOS.

On Apple Silicon the containers are aarch64 Linux. That is enough for distro portability, dependency availability, clippy and tests; x86_64-specific issues still ride CI's `ubuntu-latest`.

## One-time: import a base image

```sh
limactl shell default sudo sdme fs import docker.io/ubuntu --name ubuntu
```

## Core: run the CI gate in a Linux container

CI runs `make ci-linux` on `ubuntu-latest` after installing the Tauri build dependencies and the Windows Rust target. The target runs `make pre-push`, then the build-matrix contracts and CLI, library, server and workspace suites under a symlinked `TMPDIR` (`make test-symlink-tmpdir`), then `make check-windows-test-target`: Windows GNU clippy over chan-workspace, chan-server, chan-library and chan-winpipe with `--tests`, and chan-desktop with `--all-targets` plus its workspace dependency graph, including chan's library; Cargo caps registry dependency lints. The desktop's production targets expose platform-gated code that is otherwise kept alive only by tests. The cross-target check requires MinGW and lints without running a Windows binary. Mirror it locally:

```sh
# create + start a build container from the ubuntu base
limactl shell default sudo sdme create --name chan-build -r ubuntu --storage btrfs
limactl shell default sudo sdme start  chan-build

# transfer the committed HEAD with its Git metadata: the gate uses git ls-files
git bundle create ~/chan-src.bundle HEAD
limactl shell default sudo sdme cp ~/chan-src.bundle chan-build:/tmp/chan-src.bundle

# install build dependencies and create the uid-1000 build user
limactl shell default sudo sdme exec chan-build /bin/bash -c '
  set -euo pipefail
  export DEBIAN_FRONTEND=noninteractive
  apt-get update
  apt-get install -y --no-install-recommends build-essential git curl \
    ca-certificates pkg-config python3 jq ripgrep xz-utils unzip zip dbus \
    util-linux libwebkit2gtk-4.1-dev libayatana-appindicator3-dev \
    librsvg2-dev libsoup-3.0-dev patchelf xdg-utils desktop-file-utils \
    gcc-mingw-w64-x86-64 file libssl-dev clang lld
  if ! id ubuntu >/dev/null 2>&1; then useradd -m -u 1000 -U -s /bin/bash ubuntu; fi
  test "$(id -u ubuntu)" = 1000
  test "$(getent passwd ubuntu | cut -d: -f6)" = /home/ubuntu
  chmod 644 /tmp/chan-src.bundle
  runuser -u ubuntu -- git clone /tmp/chan-src.bundle /home/ubuntu/chan
  arch=$(uname -m)
  case "$arch" in
    x86_64) node_arch=x64 ;;
    aarch64) node_arch=arm64 ;;
    *) echo "unsupported Linux architecture: $arch" >&2; exit 2 ;;
  esac
  cd /tmp
  curl -fsSLo SHASUMS256.txt https://nodejs.org/dist/latest-v22.x/SHASUMS256.txt
  node_archive=$(grep -Eo "node-v22\\.[0-9]+\\.[0-9]+-linux-${node_arch}\\.tar\\.xz" SHASUMS256.txt)
  test "$(printf "%s\n" "$node_archive" | wc -l)" -eq 1
  curl -fLO "https://nodejs.org/dist/latest-v22.x/$node_archive"
  grep -F "  $node_archive" SHASUMS256.txt > node.sha256
  sha256sum -c node.sha256
  tar -xJf "$node_archive" -C /opt
  ln -s "/opt/${node_archive%.tar.xz}" /opt/node22
  curl -fsSLo rustup-init "https://static.rust-lang.org/rustup/dist/${arch}-unknown-linux-gnu/rustup-init"
  curl -fsSLo rustup-init.sha256 "https://static.rust-lang.org/rustup/dist/${arch}-unknown-linux-gnu/rustup-init.sha256"
  sha256sum -c rustup-init.sha256
  chmod 755 rustup-init
  runuser -u ubuntu -- /tmp/rustup-init -y --no-modify-path --profile minimal \
    --default-toolchain 1.95.0 --component rustfmt --component clippy \
    --target x86_64-pc-windows-gnu'

# run the gate as ubuntu, with its own home, toolchain and target directory
limactl shell default sudo sdme exec chan-build /usr/sbin/runuser -u ubuntu -- /bin/bash -c '
  set -euo pipefail
  . /home/ubuntu/.cargo/env
  export PATH=/opt/node22/bin:$PATH
  cd /home/ubuntu/chan
  make ci-linux'
```

The bundle checks out the committed HEAD with its Git index, which the static linters need for `git ls-files`. For a later commit, create and copy a new bundle, then run `git fetch /tmp/chan-src.bundle HEAD && git checkout --detach FETCH_HEAD` as `ubuntu` in `/home/ubuntu/chan` before repeating the gate. The `ubuntu` user owns that checkout, so Cargo writes its target there and permission-sensitive tests run without root. A cold `make ci-linux` also installs the Tauri CLI under `.build-tools/tauri-cli` when none is on `PATH`, then builds the AppImage and boots it as a release devserver after the compile and test gates. The Node major is the one `.nvmrc` pins and the toolchain version in the rustup line is the one `rust-toolchain.toml` pins.

## Desktop: build the chan-desktop AppImage and .deb

`make chan-desktop` runs `cargo tauri build` natively, so on macOS it produces a macOS `.app`, not Linux bundles. To build the Linux bundles from a macOS workstation (the AppImage that `release.yml`'s `linux-desktop-artifacts` job ships, plus the `.deb` and `.rpm` Tauri emits, which stay local QA outputs because COPR, the PPA and the AUR own the packaged channel), run `cargo tauri build` inside an sdme container:

```sh
# one-time: import the ubuntu base (shared with the core gate above)
limactl shell default sudo sdme fs import docker.io/ubuntu --name ubuntu

# build the bundles for one distro (default ubuntu)
make linux-chan-desktop DISTRO=ubuntu
```

`make linux-chan-desktop` drives `packaging/sdme/build-chan-desktop.sh`, which:

1. builds the `chan-desktop-<distro>` rootfs from `packaging/sdme/chan-desktop-<distro>.sdme` on first use (it bakes the Tauri build dependencies and the Rust toolchain, so this cost is paid once),
2. creates or reuses a `chan-desktop-build-<distro>` container,
3. seeds the committed tree (`git archive HEAD`),
4. runs `make chan-desktop` inside it, and
5. copies the bundles out to `target/linux-desktop/<distro>/`.

The container is reused between runs so the cargo target cache survives. Force a clean container with `REBUILD_CONTAINER=1 make linux-chan-desktop`.

How sdme is reached is the `SDME` variable (a lima VM on macOS by default, `sudo sdme` directly on a Linux host):

```sh
# native Linux host
make linux-chan-desktop SDME='sudo sdme'
```

Two container facts the driver accommodates, worth knowing if you script `cargo tauri build` in sdme yourself:

- sdme mounts a small tmpfs over `/tmp`; the cold Rust plus tauri-cli compile overflows it. The in-container build sets `TMPDIR=/var/tmp` (the disk-backed overlay).
- the chan-desktop rootfs needs `xdg-utils` on top of the core gate's Tauri dependencies: the AppImage plugin shells out to `xdg-mime`, and without it the bundle fails at the very end with `xdg-mime binary not found`.

On Apple Silicon the bundles are aarch64 Linux; CI's `ubuntu-latest` owns the canonical x86_64 desktop build. The AppImage is built with `linuxdeploy` in extract-and-run mode, so no FUSE or display is needed in the container.

### Verifying the cs alias on the AppImage

chan-desktop runs as `chan`, `cs`, `chan-files`, `chan-edit` and `chan-term`: the same binary dispatches on its invocation name (`chan_shell::invoked_as_chan` and `invoked_as_cs`, `chan::invoked_as_opener`, `chan::term::invoked_as_term`), so the CLI, the control client, an opener or a terminal window runs instead of the GUI. On boot it owns the `~/.local/bin` shims of those names, the openers and `chan-term` on Unix only (`desktop/src-tauri/src/cs_install.rs`): real symlinks to the installed binary for a `.app` or deb/rpm install, `exec -a` wrapper scripts for an AppImage, whose `current_exe()` is an ephemeral mount. The shims self-heal on a move or a self-upgrade, are idempotent, and never clobber a shim name you installed yourself. To check the client path on a built artifact, point the inner binary at a running server's control socket and confirm it runs the client, not the GUI:

```sh
# in the container, with a `chan serve` running and $CHAN_CONTROL_SOCKET
# pointed at its socket:
exec -a cs ./squashfs-root/usr/bin/chan-desktop terminal list   # rc=0, no GUI
```

Invoking the AppImage through its `cs` or `chan` wrapper (`exec -a cs "$APPIMAGE"`) reaches the inner binary as the right name: linuxdeploy's `AppRun` re-execs without preserving `argv[0]`, but the type-2 AppImage runtime exports the `exec -a` name as `$ARGV0`, and the stem probe reads `$ARGV0` before `argv[0]` (`chan_shell::invoked_arg0`). It reads it only when the binary runs from the mount `$APPDIR` names (`chan_shell::shim_argv0`): the runtime exports `$ARGV0` for every process it starts, so a shell inside another application's AppImage hands its own to a chan installed from a package, whose `argv[0]` decides. Running an extracted `AppRun` by hand, set `APPDIR` to the extracted directory as well as `ARGV0`, as the runtime sets both.

The AppImage's `AppRun` also chdirs into the mounted `<AppDir>/usr` before exec'ing the binary. The wrapper shims therefore export `$CHAN_CALLER_PWD`, and `cs_install::restore_caller_cwd` chdirs back at boot so relative CLI paths resolve against the invoking shell's directory. When testing the AppImage by hand without a shim, a relative `chan serve .` resolves inside the mount; pass an absolute path, or set `CHAN_CALLER_PWD` yourself (and `APPIMAGE`, when you run an extracted `AppRun` by hand: the restore is gated on it).

## CLI: build the static musl `chan` tarball

The standalone `chan` CLI tarball (what `install.sh` installs and what the standalone CLI's `chan upgrade` downloads; the desktop self-upgrade fetches the AppImage or installer instead) is built fully static against musl, so a too-new build glibc does not gate older Linux machines. The locally built `.deb` and `.rpm` bundles and the chan-desktop AppImage stay gnu: the distro provides glibc, and webkit cannot be static.

This is a host cross-compile, no container. cargo-zigbuild uses zig as the cross C/C++ compiler so the C/C++ dependencies (ring, bundled SQLite, tokenizers' esaxx-rs/onig) link static. Prerequisites on the host: zig, cargo-zigbuild, and the musl rust targets.

```bash
# one-time: tooling (zig must already be on PATH) + the musl rust targets
cargo install cargo-zigbuild
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl

# build the static tarball for an arch (from the repo root)
make linux-chan-tarball LINUX_TARGET=x86_64-unknown-linux-musl
make linux-chan-tarball LINUX_TARGET=aarch64-unknown-linux-musl

# the tarball lands at target/release/chan-<target>.tar.gz; confirm static
tar -xzf target/release/chan-x86_64-unknown-linux-musl.tar.gz -C /tmp
file /tmp/chan          # -> ... statically linked
# on Linux: ldd /tmp/chan -> "not a dynamic executable"
```

CI builds these in `release.yml`'s `linux-cli-artifacts` job (zig via `mlugg/setup-zig` plus cargo-zigbuild). `packaging/linux/Makefile`'s `chan-tarball` target, which `make linux-chan-tarball` drives, uses `cargo zigbuild` for musl targets and plain `cargo build` for gnu.

## CLI: the FreeBSD standalone target

Releases publish `chan-x86_64-unknown-freebsd.tar.gz` and `chan-aarch64-unknown-freebsd.tar.gz`, static amd64 and arm64 tarballs containing `chan`, `LICENSE`, and `README.md`. The installer works with FreeBSD's base-system `fetch`:

```sh
fetch -o - https://chan.app/install.sh | sh
```

The installed binary uses the same `/dl/cli/latest.json` metadata as the Linux and macOS standalone builds, `chan upgrade` included. Release CI cross-builds both architectures against a pinned FreeBSD sysroot: amd64 uses the rustup-distributed standard library for the tier-2 `x86_64-unknown-freebsd` target, while the tier-3 `aarch64-unknown-freebsd` target builds the standard library from source with `-Z build-std` on a pinned nightly. Locally, `make freebsd-chan-tarball` and `make freebsd-arm64-chan-tarball` run the same recipes given a `FREEBSD_SYSROOT`.

## Devserver: the `--service=systemd` user-service path

`chan devserver` supervision is per OS, and `--service` defaults to `auto`, which resolves to systemd on a systemd Linux host, so a bare `chan devserver join` and the explicit `join --service=systemd` below are equivalent there; the examples name the backend to make clear which path they exercise. `chan devserver join --service=systemd` runs the server under a `chan-devserver.service` systemd user service: it ensures linger, starts the unit or re-attaches to a running one, and stays attached on the health watchdog until you detach. `start --service=systemd` does the same setup but returns instead of attaching, `stop --service=systemd` stops and disables the unit, and `restart --service=systemd` bounces it. On macOS `--service=systemd` errors (use `--service=launchd` or `--service=chan` there), so to exercise the systemd path on a Mac you run it inside lima/sdme. The supervision shape and the token-delivery contract are in [`design.md`](../../design.md).

The one thing this needs beyond the core gate's container is a systemd user manager: `--service=systemd` drives `loginctl enable-linger` and `systemctl --user`, which need a regular (non-root), lingering user with a live user session, not the root shell `sdme join` drops you into. Stand one up once:

```sh
limactl shell default sudo sdme create --name chan-devserver-dev -r ubuntu --storage btrfs
limactl shell default sudo sdme start  chan-devserver-dev

# a lingering dev user whose `systemctl --user` manager is running
limactl shell default sudo sdme exec chan-devserver-dev /bin/bash -c '
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq && apt-get install -y dbus-user-session sudo
  id dev >/dev/null 2>&1 || useradd -m -s /bin/bash dev
  loginctl enable-linger dev'
```

The same container runs `scripts/e2e/devserver-fdstore.sh`, which additionally needs `python3` and a Node that accepts `--experimental-websocket` (install Node 22 from the official tarball as the core gate does; apt's Node on a noble base is too old). The suite skips with exit 0 when either is missing, so read its log for a `SKIP:` line before believing a green run. Its traps are tabulated in [`windows-and-linux.md`](windows-and-linux.md#the-systemd-fd-store-suite), which is platform-independent despite living in the Windows page.

Seed the `chan` binary into the container the way the core gate seeds the tree (`git archive HEAD` plus `sdme cp`, then build inside), and put it at a stable path such as `/usr/local/bin/chan`: the unit's `ExecStart` records the binary's resolved path, so a moving target directory would break a restart. Then run the devserver as the dev user, exporting that user's runtime directory and bus so `systemctl --user` resolves:

```sh
limactl shell default sudo sdme exec chan-devserver-dev /bin/bash -c '
  U=$(id -u dev)
  sudo -u dev -H env \
    XDG_RUNTIME_DIR=/run/user/$U \
    DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$U/bus \
    chan devserver join --service=systemd --bind 127.0.0.1 --port 7777'
```

Expect the launch URL line before the `CHAN_DEVSERVER_TOKEN=<token>` marker on stdout when the running address is known (the marker is the contract the desktop control terminal scrapes), the unit at `~dev/.config/systemd/user/chan-devserver.service`, and `systemctl --user status chan-devserver.service` reporting active; a second `join` re-attaches to the running unit and re-emits the URL and the marker, or the marker alone when the bound address cannot be read. The supervisor prints the marker from the persisted token rather than by following the unit's journal, so a user who cannot read the journal still gets it. `--service=systemd` is not reachable from CI (the runner has no systemd user manager), so this local flow is how you exercise it.

The macOS counterpart, `--service=launchd`, runs natively on your Mac. `chan devserver join --service=launchd` writes `~/Library/LaunchAgents/app.chan.devserver.plist`, bootstraps it into your `gui/$(id -u)` session, and emits the launch URL before the same `CHAN_DEVSERVER_TOKEN=` marker on stdout when the address is known; inspect it with `launchctl print gui/$(id -u)/app.chan.devserver` and tear it down with `chan devserver stop --service=launchd`, which boots it out and disables it. Like `--service=systemd`, it is not reachable from CI (the runner has no GUI launchd domain), so exercise it locally.

### Running a local devserver beside chan-desktop

A foreground devserver started on the same machine with the default environment shares `~/.chan` with chan-desktop, so both processes read the same workspace registry and contend on the same per-workspace writer locks. If chan-desktop is already serving a workspace, the devserver's launcher shows that workspace as locked, not off; turning it on from the devserver would be a second writer and is refused until the desktop turns the workspace off.

Use a separate `CHAN_HOME` when you want the devserver to have an independent library for PWA or launcher testing:

```sh
rm -rf /tmp/chan-devserver-home && mkdir -p /tmp/chan-devserver-home
CHAN_HOME=/tmp/chan-devserver-home \
  ./target/debug/chan devserver run --service=none --bind 127.0.0.1 --port 8787
```

`CHAN_HOME` replaces `~/.chan` for that process: registry, devserver config, per-workspace metadata, locks, tokens, and the `CHAN_HOME/.local/bin/{chan,cs}` shims. The override also propagates into the systemd and launchd service definitions when those backends are started from an environment carrying `CHAN_HOME`.

## Smoke-testing chan-desktop in isolation

The built macOS `.app` (`make chan-desktop` produces `target/release/bundle/macos/Chan.app`) reads and writes your real `~/.chan` library and, on a plain launch, hands off to your real running chan-desktop. To exercise a dev build without disturbing either, run it from a terminal with a throwaway `HOME` and `XDG_RUNTIME_DIR`:

```sh
rm -rf /tmp/chan-smoke /tmp/chan-smoke-xdg && mkdir -p /tmp/chan-smoke /tmp/chan-smoke-xdg && chmod 700 /tmp/chan-smoke-xdg
HOME=/tmp/chan-smoke XDG_RUNTIME_DIR=/tmp/chan-smoke-xdg \
  target/release/bundle/macos/Chan.app/Contents/MacOS/chan-desktop
```

Why each piece matters:

- **`HOME=throwaway` redirects the whole library when `CHAN_HOME` is unset.** chan resolves `~/.chan` from `$HOME` (config, state, cache, the workspace registry and window state all live under `$HOME/.chan`), so a smoke instance under a throwaway `HOME` never touches your real workspaces, window registry or settings. `CHAN_HOME=throwaway` is the narrower override when you want only chan's home redirected.
- **`XDG_RUNTIME_DIR=throwaway` redirects the discovery socket.** A plain launch hands off to an already-running chan-desktop through a per-user discovery socket: `$XDG_RUNTIME_DIR/chan-desktop.sock` when that variable is set, otherwise `<tmp>/chan-desktop-<uid>/chan-desktop.sock` on macOS, which has no `XDG_RUNTIME_DIR` by default. Pointing `XDG_RUNTIME_DIR` at a throwaway directory moves the socket there, so the smoke instance neither hands off to nor collides with your real desktop.
- **Start it from a terminal, not a Finder or Dock double-click.** A GUI launch ignores your shell environment, so the overrides only take effect when the binary is started from a shell.

### Driving the smoke instance from the CLI

On boot chan-desktop installs its `chan` and `cs` shims into `$HOME/.local/bin`, under the throwaway `HOME` that is `/tmp/chan-smoke/.local/bin`. Drive the smoke instance with that `HOME`'s `cs`, so the command resolves the smoke library's sockets rather than your real one's:

```sh
HOME=/tmp/chan-smoke /tmp/chan-smoke/.local/bin/cs terminal list
```

It is the same `cs -> chan-desktop` symlink the cs-alias check above covers, installed into the isolated `HOME`.

### Reproducing the restricted GUI PATH

A Finder or Dock launch runs under launchd's restricted `$PATH` (no `~/.local/bin`, no `/opt/homebrew/bin`), which is the environment in which cs-detection has to find `cs`. Reproduce it from a terminal by stripping `$PATH` to the launchd default:

```sh
PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME=/tmp/chan-smoke XDG_RUNTIME_DIR=/tmp/chan-smoke-xdg \
  target/release/bundle/macos/Chan.app/Contents/MacOS/chan-desktop
```

chan-desktop resolves your real login-shell `$PATH` at startup (it runs your login shell and reads back its `$PATH`), so cs-detection still locates the shim under the stripped environment, which is what this variant exercises.

### End-to-end: connect the isolated desktop to a lima devserver

Run a devserver in lima/sdme as in the Devserver section above; a smoke does not need `--service=systemd`, a foreground `chan devserver run --bind 127.0.0.1 --port 7777` in the container is enough, and it prints the `CHAN_DEVSERVER_TOKEN=<token>` marker on stdout. sdme containers use host networking and lima forwards the VM's loopback ports, so the devserver is reachable at `localhost:7777` from macOS. In the isolated chan-desktop, add a devserver pointed at `http://localhost:7777` with that token; the desktop connects directly over the bearer, no scraping. If you instead expose the container with a published port (`sdme ... -p`, which is DNAT rather than host networking), lima does not observe the mapping: bridge it with `ssh -F ~/.lima/default/ssh.config -N -L 7777:127.0.0.1:7777 lima-default` and point the desktop at the forwarded `localhost:7777`.

## Gateway: Postgres-backed tests

The gateway is a separate workspace with Postgres-backed integration tests. Its container setup (a `chan-psql` Postgres rootfs) and the test commands are in [`gateway/docs/dev-setup.md`](../../gateway/docs/dev-setup.md).

The gateway's per-change test loop runs `cargo` and `npm` on your host against the `chan-psql` container at `localhost:5432` (host networking makes it reachable). That inner loop needs Rust and Node on the host; only Postgres lives in a container. Binding the source into a container instead does not help: lima mounts `/Users` read-only, so `cargo` and `npm` could not write `target/`, `node_modules`, or `web/dist`. The in-container flows on this page (the core gate above, the packaging validation below) are for CI parity and deploy validation, not the inner loop.

## Packaging: validate a deploy locally

The gateway ships five `.deb` packages run under systemd. To verify the production path (packages, postinst user, systemd units, `configure.sh`, running services) end to end, build and install them in a systemd container with a reachable Postgres (the `chan-psql` container from the gateway page; host networking makes it reachable at `localhost:5432`).

```sh
# create a separate build container
limactl shell default sudo sdme create --name chan-gw-build -r ubuntu --storage btrfs
limactl shell default sudo sdme start  chan-gw-build
```

Run the core gate's bundle transfer and setup commands above with `chan-gw-build` in place of `chan-build`, stopping before `make ci-linux`. This clones the committed HEAD as `ubuntu` (uid 1000) and installs Node 22 and Rust in that user's environment. Then enter the container:

```sh
limactl shell default sudo sdme join chan-gw-build
```

Inside `chan-gw-build`, install `cargo-deb` and build as `ubuntu`. Only package installation and service configuration need root:

```sh
apt-get install -y openssl
runuser -u ubuntu -- /bin/bash -c '
  set -euo pipefail
  . /home/ubuntu/.cargo/env
  export PATH=/opt/node22/bin:$PATH
  cargo install cargo-deb
  cd /home/ubuntu/chan
  npm ci --prefix web
  npm run build -w @chan/profile --prefix web
  cd gateway
  cargo build --release -p profile -p identity -p devserver-proxy -p devserver-control -p admin
  for c in profile identity devserver-proxy devserver-control admin; do cargo deb --no-build -p "$c"; done'

# install (postinst creates the chan-gateway user + units + default env), generate config, start, and check health
dpkg -i /home/ubuntu/chan/gateway/target/debian/*.deb || apt-get -f install -y
bash /home/ubuntu/chan/packaging/gateway/scripts/configure.sh   # answers: PG user/pass/db, base domain, scheme, >=1 provider
systemctl enable --now chan-gateway-profile chan-gateway-identity chan-gateway-devserver-proxy chan-gateway-devserver-control
systemctl is-active chan-gateway-profile chan-gateway-identity chan-gateway-devserver-proxy chan-gateway-devserver-control
for p in 7001 7000 7002 7003; do curl -fsS "http://127.0.0.1:$p/healthz"; echo; done
```

`configure.sh` points `DATABASE_URL` at `127.0.0.1` for the answers above, so the `chan-psql` container must be running on the same host network. All four `/healthz` returning `ok` means the deb assets, the systemd units (which load the shared `domain.env` first), the generated secrets, and the devserver-gate wiring are consistent.

## How this maps to CI

CI does not run `sdme`. GitHub Actions runs directly on its ubuntu runners with the dependencies installed natively; the `sdme` flow above is the local way to reproduce that environment on your machine.

- `.github/workflows/ci.yml` runs native Linux, macOS, and Windows lanes in parallel. Linux emits an AppImage and boots it as a release devserver; macOS emits and verifies an ad-hoc-signed `.app`; Windows emits an unsigned NSIS installer and boots the desktop binary as a devserver.
- The same workflow builds the direct-download `.deb` and `.rpm`, the three AUR packages in clean Arch containers (`chan-desktop-bin` from a `chan-desktop` build on an Arch Linux Archive snapshot), the COPR and PPA source packages, the Nix packages, and the chan OCI image.
- [`.github/workflows/gateway-ci.yml`](../../.github/workflows/gateway-ci.yml) has three jobs: the gateway gate runs directly on the runner against a `postgres:16` service container (not `chan-psql`); the packaging job runs the Kubernetes manifest and package-isolation checks plus the database-role suite against its own PostgreSQL 16 service; and the containers job builds the four gateway OCI images without publishing them. It runs on matching pushes to `main` and pull requests, or by manual dispatch. Its path filter covers the gateway workspace, its root Rust crate dependencies and shared build inputs, the profile SPA and web package files, the gateway Docker and package files, the Kubernetes manifests, the devserver sdme provisioner, and the workflow itself; [CONTRIBUTING.md](../../CONTRIBUTING.md#gateway-server-side-postgres) describes the input set.

Local `sdme` is the fast loop; CI is the canonical lane, and owns x86_64.

## aarch64 Linux build note

aarch64 Linux builds need no extra flags. gemm's fp16 kernels (a candle dependency) reach `fmla .8h` instructions through inlined helpers that only assemble when they are inlined into their feature-carrying callers, which an unoptimized build does not do on an aarch64 baseline without fp16. The workspace `Cargo.toml` therefore raises `gemm-f16` to `opt-level = 1` in the dev profile, so `cargo test` in an Apple-Silicon-hosted container builds like any other; shipped artifacts keep their instruction-set baseline.
