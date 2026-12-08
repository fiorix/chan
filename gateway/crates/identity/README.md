# identity-service

Public-facing OAuth2 sign-in service for `gw.{domain}`. Runs the GitHub, Google and GitLab auth-code flow with PKCE, and OpenID Connect sign-in through one issuer the operator configures, holds the host-only `__Host-id_session` cookie, serves the account SPA (profile, personal access tokens, devserver sharing), answers the desktop and mobile APIs, and mints the short-lived entry credential that hands a user off to a devserver's proxy origin.

This file is the operator and consumer reference: how to build and run it, its configuration and its HTTP surface. Boundaries, flows, invariants and rationale live in [design.md](design.md).

## Role in the system

First public touch-point of the gateway. After OAuth the browser holds `__Host-id_session`, host-only on `gw.{domain}` and never shared with devserver-proxy. To open a devserver, identity mints a short-lived entry credential and returns a no-store handoff that posts it in a body to the exact proxy origin; the proxy verifies and consumes it, mints its own host-only cookies and redirects to the signed clean path. That split is the load-bearing piece of cross-tenant isolation: no parent-domain cookie exists and no entry secret enters browser history or referrers.

identity owns the session rows (via `tower_sessions_sqlx_store`), the session index and `api_tokens`. User, identity and audit data live in profile-service and are reached over HTTP.

## Build

```bash
cargo build -p identity
```

The SPA is baked in at build time via `rust_embed`. Its source is `@chan/profile` in the `./web` npm workspace at the repo root:

```bash
cd web
npm install
npm run build -w @chan/profile
```

A fresh checkout without `web/dist/` still builds; the SPA endpoints render a "frontend not built" banner that points at the build command.

## Dev run

```bash
createdb chan_gateway
export DATABASE_URL=postgres://localhost/chan_gateway
# Apply migrations once; the process exits when DDL succeeds.
CHAN_GATEWAY_MIGRATIONS=only cargo run -p identity

export CHAN_GATEWAY_MIGRATIONS=external
export BIND_ADDR=127.0.0.1:7000
# Must not collide with PROFILE_SERVICE_URL below (the crate default
# INTERNAL_BIND_ADDR is 127.0.0.1:7001).
export INTERNAL_BIND_ADDR=127.0.0.1:7004
export BASE_URL=http://127.0.0.1:7000
export DEVSERVER_PROXY_ORIGIN=http://proxy.localtest.me:7002
export DEVSERVER_TUNNEL_ORIGIN=http://proxy.localtest.me:7002
export PROFILE_SERVICE_URL=http://127.0.0.1:7001
export PROFILE_AUTH_TOKEN=dev-service-token
export PROFILE_ADMIN_TOKEN=dev-profile-admin-token
export IDENTITY_INTERNAL_TOKEN=dev-internal-token
export IDENTITY_SESSION_INTERNAL_TOKEN=dev-session-internal-token
export IDENTITY_ADMIN_TOKEN=dev-identity-admin-token
export IDENTITY_ACCOUNT_ADMIN_TOKEN=dev-account-admin-token
export DEVSERVER_ADMIN_URL=http://127.0.0.1:7003
export DEVSERVER_IDENTITY_ADMIN_TOKEN=dev-control-identity-token
export DEVSERVER_POLICY_REQUIRED=false
export DEVSERVER_ADMISSION_SIGNING_KEY=<base64-ed25519-private-key>
export DEVSERVER_ADMISSION_VERIFYING_KEYS=<base64-ed25519-public-key>
export DEVSERVER_ENTRY_SIGNING_KEY=<base64-ed25519-private-key>
export GITHUB_CLIENT_ID=...
export GITHUB_CLIENT_SECRET=...
cargo run -p identity
```

Public origins are set explicitly (`BASE_URL`, `DEVSERVER_PROXY_ORIGIN`, `DEVSERVER_TUNNEL_ORIGIN`); nothing is derived from a base domain. For the full local stack, prefer `packaging/gateway/scripts/dev/setup.sh` plus `packaging/gateway/scripts/dev/run.sh`.

Register a GitHub OAuth app at `https://github.com/settings/developers` with callback `http://127.0.0.1:7000/auth/github/callback`. The other providers follow the same pattern; an OpenID Connect client's redirect URI is `http://127.0.0.1:7000/auth/oidc/callback`.

## Listeners

identity serves two routers on two listeners: the public browser listener on `BIND_ADDR` and the internal listener on `INTERNAL_BIND_ADDR` (crate default `127.0.0.1:7001`; the packaged `identity.env` sets `7004` and the dev stack `17004`). The internal listener carries `/internal/v1/*` and `/admin/v1/*` and never mounts the session layer; on the public listener any `/internal/*` probe gets a plain 404.

## Database migrations

Migrations never run implicitly on boot. `CHAN_GATEWAY_MIGRATIONS` is required and must be exactly `only` or `external`. `only` applies `gateway/migrations/` plus the tower-sessions store migration and exits, needing only `DATABASE_URL`; `external` never touches DDL.

The Debian package splits the two modes across units: `chan-gateway-migrate.service` is a oneshot that runs this binary with `CHAN_GATEWAY_MIGRATIONS=only` as the database owner, and `chan-gateway-identity.service` and `chan-gateway-profile.service` pull it in with `Requires=`. No gateway crate uses sd_notify or a watchdog.

## Env vars

Required:

| Name                                 | Notes                                  |
|--------------------------------------|----------------------------------------|
| `DATABASE_URL`                       | Postgres connection string             |
| `CHAN_GATEWAY_MIGRATIONS`            | `only` or `external`                   |
| `BASE_URL`                           | identity's canonical public origin     |
| `DEVSERVER_PROXY_ORIGIN`             | proxy namespace apex origin            |
| `DEVSERVER_TUNNEL_ORIGIN`            | tunnel ingress origin                  |
| `PROFILE_SERVICE_URL`                | profile-service HTTP base URL          |
| `PROFILE_AUTH_TOKEN`                 | bearer for profile-service calls       |
| `PROFILE_ADMIN_TOKEN`                | profile admin bearer for composites    |
| `IDENTITY_INTERNAL_TOKEN`            | bearer devserver-proxy presents        |
| `DEVSERVER_ADMIN_URL`                | devserver-control admin base           |
| `DEVSERVER_IDENTITY_ADMIN_TOKEN`     | identity-scoped controller bearer      |
| `DEVSERVER_ADMISSION_SIGNING_KEY`    | Ed25519 admission-lease signing key    |
| `DEVSERVER_ADMISSION_VERIFYING_KEYS` | admission public-key ring              |
| `DEVSERVER_ENTRY_SIGNING_KEY`        | Ed25519 entry-credential signing key   |

At least one provider is required: a `*_CLIENT_ID` and `*_CLIENT_SECRET` pair (`GITHUB_*`, `GOOGLE_*`, `GITLAB_*`), or the OpenID Connect set below. A pair counts only when both values are non-empty after trimming; leaving both unset or empty disables that provider, and setting only one of the two refuses to start with a message that names the empty variable and prints neither value.

The OpenID Connect provider (`oidc`) signs in through one issuer you choose, alone or beside the others. Its four variables are all set or all unset (empty counts as unset); a partial set refuses to start, naming every missing variable and printing no value.

| Name                 | Purpose                                    |
|----------------------|--------------------------------------------|
| `OIDC_ISSUER`        | the issuer, exactly as discovery states it |
| `OIDC_CLIENT_ID`     | the client registered at the issuer        |
| `OIDC_CLIENT_SECRET` | that client's secret                       |
| `OIDC_LABEL`         | the sign-in button's text                  |

`OIDC_ISSUER` is an https URL of at most 512 ASCII bytes with a host, and no whitespace, `@`, backslash, query or fragment. It must match discovery's `issuer` byte for byte, trailing slash included, and it is part of every stored OIDC subject (`<OIDC_ISSUER> <sub>`), so changing its spelling, even to an equivalent URL, cuts every existing link. Register `{BASE_URL}/auth/oidc/callback` as the client's redirect URI. identity sends the secret with Basic, or in the form when discovery lists only `client_secret_post`. `OIDC_LABEL` is 1 to 64 characters with no control or invisible characters.

identity asks for the scopes `openid email profile` and fetches nothing from the issuer until the first sign-in, so an unreachable issuer never stops it. It trusts the issuer's certificate through the system store, or the PEM bundle `SSL_CERT_FILE` names, beside the Mozilla roots it carries: an issuer under a private CA needs that CA in one of them. The operator chooses the issuer and so vouches for every email it marks verified, which attaches to an existing account with that email; [design.md](design.md#openid-connect-sign-in) has the flow and the checks.

`/healthz` does not show that OIDC works, since identity fetches nothing from the issuer before a sign-in. `GET /auth/oidc` answering a redirect to the issuer's authorization endpoint shows that discovery works; a 503 there means it does not, and the log names why. A wrong client secret shows only at the first sign-in, as `oidc token request refused` in the log with the status and error code the issuer answered, such as `status=401` and `error=invalid_client`. To rotate the secret, have the issuer accept the old and the new one until identity restarts with the new value, since identity reads it once at startup.

Optional:

| Name                              | Default            | Purpose                 |
|-----------------------------------|--------------------|-------------------------|
| `BIND_ADDR`                       | `127.0.0.1:7000`   | public listener         |
| `INTERNAL_BIND_ADDR`              | `127.0.0.1:7001`   | internal listener       |
| `COOKIE_SECURE`                   | `false`            | HTTPS-only cookie       |
| `IDENTITY_SESSION_INTERNAL_TOKEN` | unset              | enables `whoami`        |
| `WIREGUARD_AGENT_TOKEN`           | unset              | enables peer-list reads |
| `IDENTITY_ADMIN_TOKEN`            | unset              | enables the admin tree  |
| `IDENTITY_ACCOUNT_ADMIN_TOKEN`    | unset              | enables the composites  |
| `DEVSERVER_POLICY_REQUIRED`       | `false`            | deny when policy absent |
| `CHAN_GATEWAY_INTERNAL_TRANSPORT` | unset              | `protected-overlay`     |
| `RUST_LOG`                        | `info`             | tracing filter          |
| `RUSTRICT_ALLOWLIST`              | unset              | profanity-filter allowlist |
| `IDENTITY_OAUTH_ENDPOINTS_BASE`   | unset              | GitHub endpoint override |

Every configured identity bearer must be distinct or startup fails. An unset narrow token disables its caller scope. `RUSTRICT_ALLOWLIST` is a comma-separated list of usernames exempt from the profanity filter. `IDENTITY_OAUTH_ENDPOINTS_BASE` points the GitHub provider at a local stub for end-to-end tests and is never set in production.

### WireGuard enrollment

Identity offers one WireGuard ingress per proxy node that terminates WireGuard: that node's kernel interface. Set `WIREGUARD_INGRESSES`, `WIREGUARD_INGRESS_ADDRESSES` and `WIREGUARD_ALLOWED_IPS` together; a partial set refuses startup, and a value that is empty or only whitespace counts as unset. `WIREGUARD_PERSISTENT_KEEPALIVE` set without the three is a partial set as well: it stops startup with a message naming `WIREGUARD_INGRESSES`, so a deployment that turns enrollment off removes the keepalive line too. Absence omits `wireguard` from discovery and refuses an authorize request carrying a key. Identity stays publicly reachable without the tunnel.

| Name | Value |
| --- | --- |
| `WIREGUARD_INGRESSES` | `id=public_key@endpoint` per node, `;` between |
| `WIREGUARD_INGRESS_ADDRESSES` | Comma-separated tunnel IPs of every ingress |
| `WIREGUARD_ALLOWED_IPS` | Comma-separated CIDRs routed through each tunnel |
| `WIREGUARD_PERSISTENT_KEEPALIVE` | Optional seconds, default 25; 0 omits it |

```sh
WIREGUARD_INGRESSES=p1=<p1 public key>@p1.proxy.example.com:51820;p2=<p2 public key>@p2.proxy.example.com:51820
WIREGUARD_INGRESS_ADDRESSES=10.7.0.1
WIREGUARD_ALLOWED_IPS=10.7.0.1/32
```

In a `WIREGUARD_INGRESSES` entry, `id` is the node's `DEVSERVER_PROXY_ID`, one lowercase DNS label, which is also the `WIREGUARD_AGENT_HOST_ID` of the agent on that node. `public_key` is the node interface's key, padded base64 for 32 bytes. `endpoint` is the interface's `host:port`, with an IPv6 literal in brackets and the port in digits; it may be the node's own name, since a desktop resolves an endpoint on its host and not through a tunnel's host map. An entry is split once on its first `=` and once on `@`, so the `=` that pads the key needs no escaping. In `identity.env`, which systemd reads as an `EnvironmentFile`, the value is written bare and taken to the end of the line. A shell ends an assignment at the first `;`, so in a shell `export`, or in a file a shell sources, as the dev runner (`packaging/gateway/scripts/dev/run.sh`) sources its env files, the value goes in single quotes. In a Kubernetes manifest, quote it as a YAML string: unquoted, a bracketed IPv6 endpoint does not parse inside a flow mapping. Ids are unique; keys and endpoints may repeat. An empty entry, which a trailing or doubled `;` makes, is refused. The order of the list is kept: its first entry is the ingress the single-ingress fields of discovery and of the redeem describe. At startup identity logs the configured ids in that order and which is first, at info, without keys or endpoints.

Every ingress interface answers on the same `WIREGUARD_INGRESS_ADDRESSES`, at most one address per family, each inside `WIREGUARD_ALLOWED_IPS`. No host map is configured: identity derives one per ingress, `{id}.{proxy host}` and `*.{id}.{proxy host}` mapped to the ingress addresses, where `{proxy host}` is the host of `DEVSERVER_PROXY_ORIGIN` without its port. Those are the node's base name and its tenant names, so a tenant name is carried only by its own node's tunnel. With enrollment configured, `DEVSERVER_PROXY_ORIGIN` must have a DNS name as its host, every derived name must be a lowercase DNS name of at most 253 bytes, and `BASE_URL`'s host must be neither a derived node name nor a name below one.

`WIREGUARD_ALLOWED_IPS` and `WIREGUARD_PERSISTENT_KEEPALIVE` apply to every ingress. The ingress addresses must stay out of profile's allocation: profile never allocates a pool's network address or its first host address, and any other ingress address belongs in profile's `WIREGUARD_POOL_RESERVED`. Identity cannot read profile's pool, so it does not check this.

`WIREGUARD_HOST_ID`, `WIREGUARD_ENDPOINT`, `WIREGUARD_PUBLIC_KEY` and `WIREGUARD_HOSTS` describe a single ingress and are refused: a non-empty value in any of them stops startup with one message that names every one that is set and what replaces them. A single ingress becomes one `WIREGUARD_INGRESSES` entry, `<node id>=<WIREGUARD_PUBLIC_KEY>@<WIREGUARD_ENDPOINT>`, where the id is the node's `DEVSERVER_PROXY_ID` whatever `WIREGUARD_HOST_ID` held, and `WIREGUARD_INGRESS_ADDRESSES` takes the tunnel address `WIREGUARD_HOSTS` mapped; the host map itself is derived. A deployment that sets them therefore never starts with enrollment silently off.

A startup refusal names the variable at fault and never a value, since what is wrong may be a key, an endpoint or a secret pasted in the wrong place. A refusal about one entry of `WIREGUARD_INGRESSES` names the entry by its position in the list, counted from 1 (`WIREGUARD_INGRESSES entry 3 public key must be padded base64 for 32 bytes`), and a duplicate id names both positions. A `DEVSERVER_PROXY_ORIGIN` host that no node name can be built under is refused once, as that variable's fault.

With enrollment configured, discovery's `wireguard` object carries `mobile_enrollment: true`, `devserver_enrollment: true`, `devserver_enroll_url` (`{BASE_URL}/devserver/v1/wireguard/enroll`), `endpoint` and `public_key` (the first ingress's), `ingress_addresses`, `allowed_ips`, `persistent_keepalive` (left out when it is 0) and `ingresses`: one `{id, endpoint, public_key, hosts}` per ingress in the configured order, where `hosts` is that ingress's derived map as `[{name, addresses}]`. That is everything a desktop, mobile app or devserver needs to start a tunnel to any ingress except its own key and address. A missing `mobile_enrollment` or `devserver_enrollment` means that client's enrollment flow is unavailable. A desktop that reads only `endpoint` and `public_key` sees one ingress, the first.

Profile separately needs `WIREGUARD_POOL_V4` and may set `WIREGUARD_POOL_V6`, reservations and release grace. `configure.sh` generates the agent bearer and asks for the ingress list and one IPv4 address pool. With a list it writes `WIREGUARD_INGRESSES`, `WIREGUARD_INGRESS_ADDRESSES` and `WIREGUARD_ALLOWED_IPS` in `identity.env` and `WIREGUARD_POOL_V4` in `profile.env`, the tunnel address being the pool's first host address; with an empty answer it leaves all four as commented examples. It never writes `WIREGUARD_PERSISTENT_KEEPALIVE`, which stays a commented example at its default. A rerun over an `identity.env` that sets the keepalive, or a tunnel address or allowed networks other than the default pool's first host address and its /32, names them before the WireGuard questions as settings it does not carry over, and the replaced file's backup keeps them.

## Routes

Public (no session required):

| Method | Path                        | Purpose                          |
|--------|-----------------------------|----------------------------------|
| GET    | `/`                         | SPA root                         |
| GET    | `/healthz`                  | health check                     |
| GET    | `/.well-known/chan-gateway` | gateway discovery JSON           |
| GET    | `/api/providers`            | enabled providers and labels     |
| GET    | `/auth/{provider}`          | OAuth start (PKCE, `return_to`)  |
| GET    | `/auth/{provider}/callback` | OAuth callback                   |
| GET    | `/profile`                  | SPA, or the desktop's landing    |
| GET    | `/signed-in`                | desktop dead end (session only)  |

`{provider}` is `github`, `google`, `gitlab` or `oidc`. `/api/providers` answers the sign-in page, so it needs no session: `providers` lists the enabled ones and `labels` maps a provider to its button text, which is `{}` without OIDC.

A successful sign-in with nothing to resume (no pending desktop or mobile authorize, no validated `return_to` or share-link stash) lands on the account SPA at `/`. The desktop authorize flow ends elsewhere: after consent, chan-desktop's loopback listener sends the browser to `/profile?desktop_authorized=1`, which answers a 303 to `/signed-in`, a server-rendered page saying the sign-in worked and the window can be closed, with no script, link or form, `no-store`, and the consent pages' CSP. `/signed-in` renders only for a signed-in session and answers a 303 to `/` otherwise; every other `/profile` request, a marked POST included, is the SPA. `"signed-in"` is reserved against usernames.

Session-gated SPA API:

| Method | Path                         | Purpose                             |
|--------|------------------------------|-------------------------------------|
| GET    | `/api/me`                    | current user, flags, live list      |
| PATCH  | `/api/me/username`           | rename handle (kills tunnels first) |
| POST   | `/api/logout`                | invalidate session                  |
| DELETE | `/api/profile`               | account deletion                    |
| GET    | `/api/tokens`                | list PATs                           |
| POST   | `/api/tokens`                | mint a PAT (plaintext once)         |
| DELETE | `/api/tokens/{id}`           | revoke a PAT                        |
| GET    | `/api/tokens/{id}/audit`     | per-token audit log                 |
| GET    | `/api/devservers/owned`      | devservers the user owns            |
| GET    | `/api/devservers/incoming`   | devservers shared with the user     |
| POST   | `/api/devservers/{d}/grants` | share a devserver by email          |
| GET    | `/api/devservers/{d}/grants` | list grants on a devserver          |
| DELETE | `/api/grants/{id}`           | revoke a grant                      |

Share landings (no auth at the door; sign-in then mint):

| Method | Path                     | Purpose                            |
|--------|--------------------------|------------------------------------|
| GET    | `/s/{owner}/{workspace}` | per-tenant share link              |
| GET    | `/s/{owner}`             | whole-devserver share link         |

Both admit the devserver's owner and every accepted grantee, and answer any other caller with the not-found an unknown handle gets.

Desktop authorize (PAT mint for chan-desktop):

| Method | Path                         | Purpose                           |
|--------|------------------------------|-----------------------------------|
| GET    | `/desktop/authorize`         | validate query, stash, bounce     |
| GET    | `/desktop/authorize/consent` | consent page                      |
| POST   | `/desktop/authorize/confirm` | allow or deny, then loopback      |
| POST   | `/desktop/authorize/redeem`  | one-time code to PAT              |

The optional `wireguard_public_key` authorize query carries a padded base64 32-byte key. The consent page shows it with the id and endpoint of every ingress it is enrolled with. Allow enrolls it in profile once, against the minted PAT, before issuing the redemption code; the one enrollment covers every ingress. Enrollment failure soft-revokes that undelivered PAT and hands back `error=wireguard_enroll_failed`. Successful redemption adds `wireguard`: the peer's one assigned `addresses` set, valid on every ingress, `allowed_ips`, optional `persistent_keepalive`, and `ingresses`, which is discovery's list with each key named `server_public_key`. The object's own `server_public_key`, `endpoint` and `hosts` are the first ingress's, so a desktop that reads no list enrolls against the first ingress and reaches the other nodes over their public path. Without a key the response shape is unchanged.

Desktop API (Bearer PAT):

| Method | Path                          | Purpose                          |
|--------|-------------------------------|----------------------------------|
| POST   | `/desktop/v1/devserver/entry` | mint an entry credential         |
| GET    | `/desktop/v1/devservers`      | account roster (ETag, 304)       |
| DELETE | `/desktop/v1/token`           | the bearer PAT revokes itself    |

The entry body optionally carries `{path, owner, owner_user_id, devserver_id}` to target an explicit devserver; the response is `{owner_user_id, username, devserver_id, proxy_origin, entry_exchange_url, entry_credential, expires_at}` with `Cache-Control: no-store`. A not-found adds a stable `reason` (`no_devserver`, `devserver_offline`, `access_denied`) so chan-desktop can narrate the failure. The roster answers `{user_id, username, devservers: [{owner_user_id, owner, devserver_id, label, online, proxy_origin|null}]}`. The token route reads no id and no body: the bearer, which must carry `desktop.connect` or `desktop.account`, is the only token it soft-revokes (`revoked_at` set, row and audit kept, a `revoked_via_desktop` audit row), answered 204; a token that was used also gets the owner's revoke cut (profile's durable reservation and the first cut of the owner's tunnels and sessions), spawned by the task that commits the give-back, before that task returns the answer. The request awaits that task without owning its cancellation, so a client leaving between the commit and the spawn cannot lose the cut; the answer still does not wait for the cut to finish. A revoked, expired, unknown or non-desktop bearer, and a session cookie without one, get the same 401 `{"error":"unauthorized"}` as the other desktop routes.

Mobile authorize (PAT mint for the Chan mobile app, `chan://auth/callback` only):

| Method | Path                        | Purpose                           |
|--------|-----------------------------|-----------------------------------|
| GET    | `/mobile/authorize`         | validate query, stash, bounce     |
| GET    | `/mobile/authorize/consent` | mobile consent page               |
| POST   | `/mobile/authorize/confirm` | allow or deny, then app callback  |
| POST   | `/mobile/authorize/redeem`  | one-time mobile code to PAT       |

`/mobile/authorize` accepts only `redirect_uri=chan://auth/callback`, PKCE S256, sole scope `mobile.account`, ASCII-graphic `state` (1..=256 bytes), trimmed `label` (1..=64 bytes), and positive `expires_in` clamped to `[60, 7_776_000]`. When discovery advertises `wireguard.mobile_enrollment`, the optional `wireguard_public_key` uses the same key validation, consent, enrollment and response parameters as desktop authorize above. Redemption consumes strictly from the mobile store, writes `mobile.redeem`, and returns `{id, secret, label, expires_at}` plus `wireguard` only when a key was enrolled.

Mobile API (Bearer PAT with `mobile.account` only):

| Method | Path                         | Purpose                           |
|--------|------------------------------|-----------------------------------|
| POST   | `/mobile/v1/devserver/entry` | mint a `mobile` entry credential  |
| GET    | `/mobile/v1/devservers`      | account roster (ETag, 304)        |
| DELETE | `/mobile/v1/token`           | the bearer PAT revokes itself     |

Discovery (`/.well-known/chan-gateway`, `api_version: 1`) advertises `mobile_authorize_url`, `mobile_entry_url` and `mobile_roster_url` alongside the desktop URLs. Each `/mobile/v1/*` route requires `mobile.account` and rejects `desktop.*` and `tunnel` tokens with 401; `/mobile/v1/devserver/entry` signs `ClientType::Mobile`, and `/mobile/v1/token` writes `revoked_via_mobile`.

Devserver API (Bearer PAT with `tunnel` scope only):

| Method | Path                             | Purpose                                |
|--------|----------------------------------|----------------------------------------|
| POST   | `/devserver/v1/wireguard/enroll` | enroll or rotate devserver WG key      |

`POST /devserver/v1/wireguard/enroll` requires a live `tunnel`-scoped PAT (`desktop.*` and `mobile.account` tokens get 401) and a JSON body `{wireguard_public_key, replace?}` with unknown fields rejected. `wireguard_public_key` must be canonical padded base64 for 32 bytes; `replace` defaults to `false`. Identity validates the PAT without writing a `used` audit row, enrolls the key in profile against that token, and returns `{tunnel_url, ingress_addresses, wireguard}` (the same `wireguard` parameter shape as desktop/mobile redeem) with `Cache-Control: no-store` and `Referrer-Policy: no-referrer`. Enrolling a second distinct key on the same token returns 409 unless `replace: true` is set, in which case profile replaces the key in place while keeping the peer's assigned addresses. When WireGuard enrollment is not configured, the route answers 400 (`"wireguard enrollment not offered"`). `"devserver"` is reserved against usernames alongside `"desktop"` and `"mobile"`.

Internal listener (route-scoped bearers):

| Method | Path                           | Bearer                            |
|--------|--------------------------------|-----------------------------------|
| POST   | `/internal/v1/tokens/validate` | `IDENTITY_INTERNAL_TOKEN`         |
| POST   | `/internal/v1/sessions/whoami` | `IDENTITY_SESSION_INTERNAL_TOKEN` |
| GET    | `/internal/v1/wireguard/peers` | `WIREGUARD_AGENT_TOKEN`           |

The peer-list route requires `?host=<id>`, the polling agent's `WIREGUARD_AGENT_HOST_ID`, and relays profile's JSON bytes, quoted ETag and conditional 304 unchanged. Every agent presents the same `WIREGUARD_AGENT_TOKEN`. The bearer is checked first: a missing or wrong one answers 401, and an empty configured bearer 404. After it, a missing or malformed host answers 400, and a profile failure answers 502. While enrollment is configured, a host that is not an id in `WIREGUARD_INGRESSES` answers 404 with no call to profile: that agent's host id and identity's list disagree. While enrollment is not configured there is no list to disagree with, and every well-formed host is relayed: profile's list is the same for every host, so the relay cannot wipe or misplace a peer, and a 404 there would hold every agent on its last list.

An agent keeps the list it has on every answer but a served one. An agent answered 404 therefore leaves its interface as it is, and a PAT revoked, expired or blocked meanwhile stays a kernel peer on that node until the agent's host id is an id in `WIREGUARD_INGRESSES` or the node's interface is taken down. A node taken out of the list has its agent stopped and its interface taken down. Identity logs the refusal at warn with the host it names: once when it starts, then once every ten minutes while the agent keeps polling, each line carrying the number of polls it stands for.

The validate route serves PAT validation, Hello-name announcement and lease refresh for devserver-proxy; with `proxy_id` and `registration_id` present the response also carries the signed admission lease. See [Devserver publication](../../design.md#devserver-publication) for the contact inventory.

Admin (internal listener; `IDENTITY_ADMIN_TOKEN` may call every route, `IDENTITY_ACCOUNT_ADMIN_TOKEN` only access revoke, delete and devserver policy):

| Method  | Path                                       | Purpose                       |
|---------|--------------------------------------------|-------------------------------|
| POST    | `/admin/v1/tokens`                         | mint a PAT                    |
| POST    | `/admin/v1/tokens/{id}/revoke`             | revoke a PAT                  |
| GET     | `/admin/v1/sessions`                       | list OAuth sessions           |
| POST    | `/admin/v1/sessions/{id}/revoke`           | revoke one OAuth session      |
| POST    | `/admin/v1/users/{id}/sessions/revoke`     | revoke a user's sessions      |
| GET     | `/admin/v1/sessions/overview`              | active OAuth-session count    |
| GET     | `/admin/v1/users/by-oidc-subject?sub=`     | the user an OIDC `sub` names  |
| GET/PUT | `/admin/v1/users/{id}/devserver-policy`    | read or persist user policy   |
| GET     | `/admin/v1/fleet`                          | persistent admissions state   |
| POST    | `/admin/v1/fleet/pause`                    | pause and drain the fleet     |
| POST    | `/admin/v1/fleet/resume`                   | resume admissions             |
| POST    | `/admin/v1/users/{id}/access/revoke`       | PAT, OAuth, tenant, tunnel cut|
| DELETE  | `/admin/v1/users/{id}`                     | convergent account deletion   |

The OIDC subject lookup takes the issuer's raw `sub` and composes the stored subject from the configured `OIDC_ISSUER`, as the sign-in does. It answers the user, a 404 when no user is linked to that subject, a 409 when no OIDC issuer is configured, and a 400 without a `sub`. To end that user's access, call access revoke with the user's id, or run `chan-gateway-admin user revoke-access oidc:<sub>`, which does both; neither blocks the user.

Composite mutations persist denial before issuing controller commands; an unconfirmed downstream cut answers an upstream error carrying the durable state and confirmed counts.

## Design rationale

See [`design.md`](design.md).
