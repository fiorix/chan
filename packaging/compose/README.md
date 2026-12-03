# All-in-one chan-gateway (Docker Compose + Caddy)

Single-host self-hosted `chan-gateway` deployment backed by PostgreSQL 16 and Caddy. One `docker compose up -d` brings up the TLS edge, database role preparation, migrations, privilege reconciliation, `profile`, `identity`, `devserver-control`, and `devserver-proxy`, with `chan-gateway-admin` available as an on-demand operator CLI.

## How it works

- **Loopback-only internal mesh (single trust zone).** Every gateway container and PostgreSQL shares Caddy's network namespace (`network_mode: "service:caddy"`) and binds `127.0.0.1` (`listen_addresses=127.0.0.1` on Postgres). Caddy runs non-root (UID 10001) with zero Linux capabilities and a read-only root filesystem on internal ports `8080`/`8443` (published as `80`/`443`), Caddy's admin API is disabled (`admin off`), and `CHAN_GATEWAY_INTERNAL_TRANSPORT=protected-overlay` is never needed. Because all containers share loopback in one network namespace, this layout is a **single trust zone** (a compromise of Caddy or `devserver-proxy` can reach internal loopback ports such as `identity:7004`, `profile:7001`, `devserver-control`, and `postgres:5432`); for strict two-plane network isolation in multi-tenant deployments, use [`packaging/kube/`](../kube/README.md) over an authenticated encrypted pod network.
- **Least-privilege credentials and database roles.** `./init.sh` tightens `.env` to mode `0600` and generates per-service env files under `.secrets/` (mode `0700` directory, `0600` files) so each container receives only its own tokens and keys. Startup runs the exact three-role Postgres pipeline (`prepare -> migrate -> reconcile`): `identity` and `profile` run non-DDL application roles with `CHAN_GATEWAY_MIGRATIONS=external`.
- **Automatic post-quantum TLS with zero DNS API tokens.** Caddy terminates TLS 1.3 with post-quantum hybrid key exchange (`x25519mlkem768`) preferred over `x25519` / `secp384r1` / `secp256r1` fallback (required while `chan-tls` Rust clients use `ring`) and issues ECDSA P-384 leaf certificates (`key_type p384`, no RSA-2048). Global `read_body_idle 1m` stays active against slow-body attacks while `POST /v1/tunnel` disables per-request body/write idle timeouts, and deferred HSTS (`>Strict-Transport-Security`) prevents upstream devservers from downgrading HSTS. Static certificates cover `gw.<domain>` and `p1.<domain>`; tenant subdomains (`*.p1.<domain>`) use On-Demand TLS gated by `devserver-proxy`'s rate- and concurrency-limited internal `127.0.0.1:7005/tls-ask` listener, which answers `200 OK` only while `FleetReady` and only for exact `{owner}--{disc}` hostnames backed by a live tunnel.

## Prerequisites

- One Linux host with Docker Engine (Compose v2), `openssl`, `python3`, and ports `80/tcp` and `443/tcp` reachable from the internet.
- One dedicated domain (avoid hosting unrelated web apps that set `Domain=<domain>` cookies on `CHAN_DOMAIN`, or set `CHAN_PROXY_ORIGIN=proxy.<domain>` in `.env`) pointed directly at your host (DNS-only, not behind a CDN HTTP proxy such as Cloudflare orange-cloud, which breaks long-lived HTTP/2 `/v1/tunnel` streams and client-to-edge TLS):

| Type | Name | Target |
|------|------|--------|
| `A` / `AAAA` | `gw.<domain>` | `<server-ip>` |
| `A` / `AAAA` | `p1.<domain>` | `<server-ip>` |
| `A` / `AAAA` | `*.p1.<domain>` | `<server-ip>` |

- One OAuth2 application (GitHub, Google, or GitLab) registered with callback URL `https://gw.<domain>/auth/<provider>/callback`.

## Quick start

From `packaging/compose/` inside a checkout of `chan`:

```sh
cp .env.example .env
# Edit .env: set CHAN_DOMAIN, ACME_EMAIL, an immutable CHAN_GATEWAY_VERSION
# release tag, and at least one OAuth2 provider pair.
./init.sh
docker compose up -d
```

Watch startup progress and verify Caddy acquired certificates:

```sh
docker compose ps
docker compose logs -f caddy devserver-proxy
```

## First sign-in and enrollment

New accounts start with login flags disabled by default. Sign in once at `https://gw.<domain>` (so your user row is created, or enroll yourself directly), then grant the login and workspace-sharing flags via the bundled `admin` service:

```sh
docker compose run --rm admin flag grant oauth_login      <your-email>
docker compose run --rm admin flag grant share_workspaces <your-email>
```

Mint a personal access token under the dashboard Tokens tab, add a workspace, and connect a `chan devserver`:

```sh
chan workspace add /path/to/workspace
export CHAN_TUNNEL_TOKEN=chan_pat_...
chan devserver run --tunnel-url=https://p1.<domain>/v1/tunnel
```

Clicking Open on the dashboard navigates to `https://<owner>--<disc>.p1.<domain>/<workspace>/`. On the first TLS handshake for that devserver host, Caddy checks `http://127.0.0.1:7005/tls-ask`, obtains a P-384 certificate over HTTP-01, and caches it in the `caddy_data` volume.

## TLS privacy, ACME rate limits, and DNS-01 wildcard alternative

On-Demand HTTP-01 requires zero DNS provider credentials and prevents unauthorized issuance via `/tls-ask`, with two trade-offs: each live `{owner}--{disc}.p1.<domain>` hostname receives its own public certificate (appearing in public Certificate Transparency logs), and Let's Encrypt limits issuance to 50 certificates per registered domain per week. For personal or small-team servers this is well within bounds; for multi-user deployments, CT-log privacy, or hosts without public port `80`, replace `Caddyfile` with `Caddyfile.dns01.example` and use a Caddy image built with your DNS provider module (for example `xcaddy build --with github.com/caddy-dns/cloudflare`).

## Local development images

To run this stack against locally built images from `packaging/docker/build.sh --gateway-only`, set these two lines in `.env`:

```dotenv
CHAN_GATEWAY_VERSION=dev
CHAN_IMAGE_PREFIX=
```

## Upgrading and backups

To upgrade safely without racing live services against role revocations or skipping `db-prepare` / `db-reconcile`, pull the matching `chan` revision (so `../gateway/scripts/` and `EXPECTED_SQLX_MIGRATION` stay aligned with the release), bump `CHAN_GATEWAY_VERSION` in `.env`, re-run `./init.sh` (which preserves `.secrets/master.env`), stop `identity` and `profile`, run the three database phases explicitly in order, and bring the stack back up:

```sh
./init.sh
docker compose stop identity profile
docker compose up --no-deps --force-recreate --exit-code-from db-prepare db-prepare
docker compose up --no-deps --force-recreate --exit-code-from db-migrate db-migrate
docker compose up --no-deps --force-recreate --exit-code-from db-reconcile db-reconcile
docker compose up -d
```

Back up `.secrets/master.env`, `.env`, and the `pgdata` volume (for example with `docker compose exec postgres pg_dump -U chan_gateway_migrate chan_gateway`). The `caddy_data` volume holds ACME account keys and issued certificates and is recreated automatically if lost (subject to ACME rate limits).
