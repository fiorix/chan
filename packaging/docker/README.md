# docker

OCI images for chan, the terminal emulator and its headless devserver, and for the gateway services you run yourself. Multi-stage builds: a builder stage carries the Rust toolchain plus Node (the web bundles are baked into the binaries by rust-embed at compile time); a thin runtime stage ships only the binary and a CA bundle.

## Images

| Image                            | Ports                      |
|----------------------------------|----------------------------|
| `chan`                           | 8787                       |
| `chan-gateway-identity`          | 7000 public, 7004 internal |
| `chan-gateway-profile`           | 7001                       |
| `chan-gateway-devserver-proxy`   | 7002, 7100, opt 7005       |
| `chan-gateway-devserver-control` | 7003, 7101                 |
| `chan-gateway-admin`             | (CLI only)                 |
| `chan-upload-test`               | (test only)                |

`chan` builds from `chan.Dockerfile`, each gateway target is the same-named `--target` of `gateway.Dockerfile`, and `chan-upload-test` builds from `test/upload/Dockerfile`. The five gateway targets share one builder stage in `gateway.Dockerfile` (a single cargo build of the gateway release crates); `--target` selects the runtime. The gateway's WireGuard agent has no image: it changes the peers of a kernel WireGuard interface on the host it runs on, so it is installed there from its deb, beside the interface.

## Build

The chan and gateway builds use the repository root as their context (they run the project's own `make` targets, which need the full tree). Run from the repo root:

```sh
packaging/docker/build.sh                 # all six images, tag :dev
packaging/docker/build.sh -t X.Y.Z        # custom tag
packaging/docker/build.sh --model         # chan image with the embedded search model
packaging/docker/build.sh --save          # also export OCI archives to packaging/docker/_out/
packaging/docker/build.sh --chan-only     # only the CLI/devserver image
packaging/docker/build.sh --gateway-only  # only the five gateway images
```

`build.sh` autodetects docker (BuildKit), podman, or buildah. Docker users also need the buildx CLI plugin (`docker-buildx` on Ubuntu); the script checks for it before starting a build. The equivalent raw commands:

```sh
DOCKER_BUILDKIT=1 docker build -f packaging/docker/chan.Dockerfile -t chan:dev .
docker build -f packaging/docker/gateway.Dockerfile --target identity        -t chan-gateway-identity:dev .
docker build -f packaging/docker/gateway.Dockerfile --target profile         -t chan-gateway-profile:dev .
docker build -f packaging/docker/gateway.Dockerfile --target devserver-proxy   -t chan-gateway-devserver-proxy:dev .
docker build -f packaging/docker/gateway.Dockerfile --target devserver-control -t chan-gateway-devserver-control:dev .
docker build -f packaging/docker/gateway.Dockerfile --target admin             -t chan-gateway-admin:dev .
docker build -f packaging/docker/test/upload/Dockerfile -t chan-upload-test:dev packaging/docker/test/upload
```

Build-context excludes live in `<dockerfile>.dockerignore` (BuildKit reads them automatically; `build.sh` passes `--ignorefile` for podman and buildah). The builder rebuilds `node_modules` and the web bundles inside the image, so those are excluded from the context.

### chan image, with or without the embedded model

The embedded search model is optional and makes the image larger. Default builds omit it and chan downloads the model on demand at runtime:

```sh
docker build -f packaging/docker/chan.Dockerfile -t chan:dev .                       # no model
docker build -f packaging/docker/chan.Dockerfile --build-arg EMBED_MODEL=1 -t chan:model .   # embedded
```

## Run

### Pull from Docker Hub

Every release publishes the six images to `docker.io/fiorix/`, the namespace the `DOCKERHUB_NAMESPACE` repository variable names; `check-image-namespace.sh` fails the publication when `packaging/compose/compose.yaml` or the `packaging/kube` manifests name another. The immutable version tag (`X.Y.Z`) is published on every release and never moves; `latest` is published only on a GA release (skipped for pre-releases), so it always resolves to the newest stable build.

```sh
docker pull fiorix/chan:X.Y.Z       # immutable, pinned to one release
docker pull fiorix/chan:latest      # newest GA release
```

The gateway images publish the same way and share the tag policy: `fiorix/chan-gateway-identity`, `fiorix/chan-gateway-profile`, `fiorix/chan-gateway-devserver-proxy`, `fiorix/chan-gateway-devserver-control`, `fiorix/chan-gateway-admin`. Run a published image like the local `chan:dev` examples below, substituting the `fiorix/chan:<tag>` ref:

```sh
docker run --rm -p 8787:8787 -v "$PWD:/workspace" fiorix/chan:X.Y.Z
```

### Release automation

`.github/workflows/publish-downstream.yml` runs after a successful tagged Release workflow. Native amd64 and arm64 jobs push each image by digest, then an independent manifest job publishes the immutable version tag and, for GA only, `latest`. Docker is a secondary target: a failure is red in the downstream workflow but cannot fail the GitHub Release, the `/dl` metadata, Pages, COPR, the PPA, or the AUR.

For pre-tag validation, dispatch `publish-downstream` on the candidate branch with `targets=docker`, the planned `vX.Y.Z` tag, and `publish=false`. It builds every image with cache-only output and pushes nothing; Docker Hub configuration and login are skipped, so the run proves the builds but not the registry credentials.

### chan: serve one workspace

```sh
docker run --rm -p 8787:8787 -v "$PWD:/workspace" chan:dev
```

Serves the mounted directory on `0.0.0.0:8787`. The bearer-token gate stays on; the token is printed on stderr and persisted under the workspace data directory. The subcommands are `serve` (one workspace) and `devserver run` (many).

### chan: devserver dialing a gateway tunnel

```sh
docker run --rm -e CHAN_TUNNEL_TOKEN=chan_pat_... chan:dev \
    devserver run --bind 0.0.0.0 \
    --tunnel-url https://devserver.example.com/v1/tunnel
```

### gateway services

The service binaries read configuration from environment variables (they do not source the systemd `EnvironmentFile`; that is a packaging concern). Each image sets only `BIND_ADDR=0.0.0.0:<port>` (the in-repo default is `127.0.0.1`, which is unreachable across containers). Everything else is injected at runtime; no secrets are baked in. Non-loopback plaintext service URLs are refused unless `CHAN_GATEWAY_INTERNAL_TRANSPORT=protected-overlay` explicitly declares an authenticated encrypted container network; do not set it on an ordinary plaintext bridge. The full variable contract is in `gateway/crates/*/packaging/*.env` and `gateway/README.md`.

For single-host self-hosting with Docker Compose and Caddy, use `packaging/compose/`; see `packaging/compose/README.md`. For multi-pod Kubernetes orchestration and local sdme validation, use `packaging/kube/`; see `packaging/kube/README.md`.

## Design notes

- **Base images.** Builder `node:22-bookworm`, runtime `debian:bookworm-slim`. Both are Debian bookworm so the binary's glibc requirement never exceeds the runtime's glibc. The builder's Node major is the one the repository's `.nvmrc` declares; a `FROM` tag cannot read that file, so `make build-matrix-check` fails a `FROM node:` line under `packaging/docker/` that names another major. Pin by digest for reproducible production builds.
- **No runtime dependencies beyond glibc and ca-certificates.** The gateway is sqlx plus rustls (no libpq, no openssl). The outbound tunnel TLS dial verifies against the system CA bundle beside the Mozilla roots chan carries (chan-tls), so the chan image ships `ca-certificates`: a gateway behind a public CA verifies without it, and one behind a CA of its own verifies once that CA is in the image's bundle.
- **Non-root.** Runtime images create and run as a non-root user (`chan`, `chan-gateway`). Container boundaries isolate gateway workloads; the systemd packages use a distinct Unix identity for each service.
- **Secrets stay out of the image.** Config and secrets arrive as environment variables or mounted files at runtime.
