# identity-service design

identity is the public sign-in surface of the gateway and its only user-facing UI. It runs OAuth2 sign-in with PKCE against GitHub, Google and GitLab, and OpenID Connect sign-in against one issuer the operator chooses, holds the one browser session cookie in the suite, mints and validates personal access tokens, serves the account SPA, and mints the short-lived entry credential that hands a signed-in user off to a devserver's exact proxy origin. This document covers its boundaries, flows, invariants and the reasons behind them. How to run it and its exact route and configuration catalogs live in [README.md](README.md).

## Where it sits

Callers: browsers (the SPA, OAuth callbacks, share landings), chan-desktop and the Chan mobile app (discovery, authorize, roster, entry, token self-revoke), devserver-proxy (PAT validation and admission leases on the internal listener), and the admin CLI (the operator admin tree). Callees: the OAuth providers and the configured OpenID Connect issuer, profile-service for every user, grant, flag and policy question, and devserver-control for live-tunnel reads and for tunnel kills and session revocations.

identity owns only its own auth artifacts: the `tower_sessions` rows, the `identity_session_index` and the `api_tokens` tables. It does not own user data. The canonical user record, identities and audit live in profile-service and are reached over HTTP; because identity and profile share one Postgres, the PAT queries join the shared `users` table directly. identity never applies schema changes at serve time; migrations are the dedicated `CHAN_GATEWAY_MIGRATIONS=only` step, run by the same binary under the database-owner credential.

The packaged identity database role reads `users` and `devserver_fleet_policy` and has column-level UPDATE only on their `updated_at` fields. PostgreSQL requires UPDATE on at least one column for the PAT mint's user `FOR UPDATE` and fleet `FOR SHARE` locks, which serialize minting with profile's account and admission-policy writes. This also permits identity to assign those timestamps; account state and admission-policy columns remain read-only to identity.

## Surfaces

Two routers on two listeners. The public listener carries the session layer at its outermost edge; the internal listener never mounts it and never loads caller cookies.

1. `/auth/*`: the pre-session OAuth flow. It stashes the CSRF state and PKCE verifier in the anonymous session; the callback consumes them and either upgrades the session to authenticated or fails.
2. `/api/*`: the session-gated JSON API for the embedded SPA: `me`, profile management, PAT lifecycle, owned and incoming devservers, and sharing grants.
3. Public discovery and the native-client surfaces: `/.well-known/chan-gateway`, the `/desktop/authorize` loopback consent flow with the `/signed-in` page its browser ends on, the `/desktop/v1/*` PAT routes, and the `/mobile/authorize` custom-scheme consent flow and `/mobile/v1/*` PAT routes. The account SPA reads discovery's `tunnel_url` for its devserver setup hints.
4. `/s/{owner}` and `/s/{owner}/{workspace}`: the share landings that mint the browser entry credential.
5. `/internal/v1/*` and `/admin/v1/*` on the internal listener: PAT validation for the proxies, OAuth-session `whoami` for the account caller, active WireGuard peers for each node's agent, and the operator and account-composite admin trees, each behind its own bearer.

The SPA is baked in at build time with `rust_embed` and served by the shared static-file handler; unmatched paths without an extension fall through to `index.html`. HTML responses carry an application-layer CSP and `X-Frame-Options: DENY`; the production edge adds `nosniff` and a referrer policy.

## Flows

### OAuth sign-in

```mermaid
sequenceDiagram
    participant B as Browser
    participant I as identity
    participant P as OAuth provider
    participant PR as profile-service

    B->>I: GET /auth/{provider}
    Note over I: authorize_url + PKCE<br/>stash pending_oauth (state, verifier)
    I-->>B: 302 to provider authorize_url
    B->>P: authorize + consent
    P-->>B: redirect /callback?code&state
    B->>I: GET /auth/{provider}/callback
    Note over I: consume pending_oauth<br/>constant-time state check before provider compare
    I->>P: exchange code + PKCE verifier
    P-->>I: tokens + userinfo
    I->>PR: upsert_by_identity
    PR-->>I: user record
    alt user is blocked
        I->>PR: audit login_denied
        I-->>B: 403 Forbidden
    end
    I->>PR: get_user_flags
    alt oauth_login not granted
        I->>PR: audit login_denied
        I-->>B: 303 /?denied=oauth_login
    end
    Note over I: session.cycle_id() at the privilege boundary<br/>stamp authenticated_at and user_id, index the store id
    I->>PR: audit login + claim pending grants
    I-->>B: 303 post-login destination
```

*Sign-in: the stash is consumed on first read, the state check and the `oauth_login` gate run before the session id rotates, then the user is upserted and pending grants are claimed.*

The callback consumes `pending_oauth` on first read, so a reloaded callback is a bad request, not a fresh flow. The constant-time state comparison runs before the plain provider comparison so timing on the provider field cannot oracle the session's expected provider. A blocked user is refused with an audit row. A user whose `oauth_login` flag resolves false is refused before the session id rotates, so a denied callback never carries an authenticated session; the SPA reads the `denied` marker and explains that sign-in is closed. The optional `return_to` is accepted only as one same-origin, origin-relative path and is consumed exactly once. A successful callback resumes a pending desktop or mobile authorize at its consent page, else the validated stashed destination (a `return_to`, or a share link opened while signed out), else lands on the account SPA at `/`.

After the upsert, identity asks profile to claim pending grants for the user's primary email and the provider's email. The claim is best-effort: a failure logs and continues so an unhealthy profile call does not block sign-in.

The request span the public router opens records an OAuth callback's path alone: its query carries the authorization code and the state.

### OpenID Connect sign-in

The `oidc` provider signs people in through one issuer the operator names with `OIDC_ISSUER`, such as Keycloak, Authentik, Dex or an organization's own sign-in service. It runs the same route pair and the same callback as the fixed providers; what differs is how it learns the issuer's endpoints and how it trusts the answer.

```mermaid
sequenceDiagram
    participant B as Browser
    participant I as identity
    participant O as OpenID Connect issuer

    B->>I: GET /auth/oidc
    Note over I: discovery from cache, or fetched once<br/>(503 while none is usable)
    Note over I: PKCE S256 + state + fresh nonce<br/>stash pending_oauth
    I-->>B: 303 to authorization_endpoint
    B->>O: sign in
    O-->>B: redirect /auth/oidc/callback?code&state
    B->>I: GET /auth/oidc/callback
    I->>O: POST token_endpoint (code, verifier, client credentials)
    O-->>I: id_token (+ access_token)
    Note over I: verify the JWS against the issuer's key set<br/>then iss, aud, azp, exp, iat, nbf, nonce, sub
    opt the ID token carries no email
        I->>O: GET userinfo_endpoint (Bearer access_token)
    end
    Note over I: then the common callback:<br/>upsert, gates, session
```

*OpenID Connect sign-in: discovery decides the endpoints, the ID token is verified locally, and userinfo is asked only for a missing email.*

- **Discovery.** The issuer, with one trailing `/` removed, plus `/.well-known/openid-configuration`, fetched on the first sign-in and never at startup, so an unreachable issuer never stops identity. The document's `issuer` must equal `OIDC_ISSUER` byte for byte, and every endpoint must be https. Client authentication is Basic unless the document lists only `client_secret_post`; a document listing neither is unusable. A copy serves for an hour, then keeps serving while one background task fetches the next, at most once per 10 s while those fetches fail; fetches are single-flight behind their own lock, off the read path. A copy is never served once it is 24 hours old: the next sign-in fetches in line, so an issuer down for a day stops OIDC sign-in rather than leaving its endpoints a day out of date in use; its keys are never more than an hour old (below). After a failed fetch with no copy to serve, `/auth/oidc` answers 503 at once for 10 s.
- **Keys.** The key set is fetched when a token first needs it and dropped with the discovery copy that named it. It is parsed leniently, skipping entries it cannot use, and a key is chosen by `kid`, type and curve for the token's algorithm, `use`, `key_ops` and `alg`; exactly one must match. A set is fetched again once it is an hour old. A token whose key is missing triggers one more fetch, unless the set was fetched for this same token or a fetch was attempted in the last 60 s, so an unknown `kid` refetches at most once a minute.
- **The ID token.** RS256, ES256 or EdDSA only, verified on ring; a `crit` header refuses, and keys named in the header (`jku`, `jwk`, `x5u`, `x5c`) are never read. `iss` equals the configured issuer, `aud` holds the client id, `azp` equals it when there are several audiences or when present, `exp` is in the future with no leeway, `iat` and `nbf` are at most 60 s ahead, the nonce matches the session's at constant time, and `sub` is 1 to 255 bytes. Header and claims are typed, so a repeated key refuses.
- **Userinfo.** Asked only when the ID token has no email and discovery advertises the endpoint; its `sub` must match, and its email and `email_verified` are read together. A signed userinfo answer is refused.
- **Mapping.** The provider subject is the raw issuer, one space, then `sub`, so a gateway that changes issuer never matches another issuer's people by subject. The email goes to profile only when `email_verified` is JSON `true`. The display name is `name`, else `preferred_username`; the picture is kept only when https.
- **The client.** One HTTP client for the four calls, built on chan-tls's client configuration: it trusts the system store (or `SSL_CERT_FILE`) beside the bundled Mozilla roots, so an issuer under a private CA works, and it offers the X25519MLKEM768 hybrid first. It never follows a redirect, bounds each call (2 s to connect, 3 s for discovery, keys and userinfo, 8 s for the token), caps each answer while reading it (64 KiB, 256 KiB for the key set), and bounds the callback's whole exchange at 12 s inside the callback's 15 s. A TLS failure logs apart from a timeout.
- **Answers and logs.** A token that fails any check answers one fixed 400 and logs a reason code; an issuer error or an overrun answers 502; no usable discovery answers 503. Codes, tokens, the nonce, the client secret and the four variables' values are never logged, and neither is a parse error of the token answer or the claims.

### Personal access tokens

A PAT is `chan_pat_` followed by random bytes from the OS. Identity stores only its SHA-256 digest and emits the plaintext exactly once: in the SPA or admin creation response, or the desktop or mobile redemption response. Each token carries a scope list; `tunnel` (dial the tunnel) is the default and the only scope the SPA can mint (`desktop.*` and `mobile.*` are refused on `POST /api/tokens`). The desktop-authorize flow issues `desktop.*` (`created_via_desktop`), the mobile-authorize flow issues `mobile.account` (`created_via_mobile`), and the operator mint can issue any valid scope (`created_via_admin`). The audit row records which path minted and redeemed (`desktop.redeem`, `mobile.redeem`) the token.

Validation (`/internal/v1/tokens/validate`) is what the proxy calls at dial, for the Hello-name announcement and at every lease refresh. One statement joins the token, the user, the fleet policy singleton and the optional per-user policy while bumping `last_used_at`. Every failure (unknown, revoked, expired, blocked user, paused fleet, disabled or missing-but-required policy) is the same unauthorized answer, so the outside cannot tell them apart. A successful admission validation signs the user's connected-devserver limit into a short-lived Ed25519 admission lease bound to owner, devserver id, registration id and proxy id. It also ensures the owner's `devservers` row in profile on a task the response does not wait for, so a row the sweeper removed while the devserver was offline is back on the next dial, and no profile failure can fail a validate.

Validation runs behind a per-token-fingerprint throttle of its own, mirroring the proxy's. Throttled requests are indistinguishable from an unknown token. The proxy's throttle catches the typical case; this one catches a leaked internal bearer being used to brute-force PATs directly.

Revocation is a composition. Profile atomically verifies ownership, marks the row revoked, writes the audit row and reserves a durable revocation generation; identity then makes a best-effort immediate cut of the owner's live tunnels and browser sessions through devserver-control and answers accepted. Identity cuts every tunnel the owner has rather than the revoked PAT's alone: the revoke path does not map the token to its devserver id, although the id is derivable from the same digest and devserver-control exposes an exact kill. Other PATs simply redial. Profile's worker confirms the cut again after the entry-credential quiet window. The operator revoke is the same composition without a session and writes a distinct audit action so the owner's history does not attribute it to them. A native client giving back a PAT it does not keep soft-revokes the presented token itself, under a client-specific audit action, and reaches this composition only when the token was used, as [Desktop and mobile token self-revoke](#desktop-and-mobile-token-self-revoke) describes.

Minting runs the same policy projection as validation and locks the user and fleet rows, so a concurrent block, suspend or pause has one serialization point. The credential digest and its creation audit commit together; a failed audit rolls back the mint, so a failed mint cannot leave an undelivered active credential.

### Desktop authorize

chan-desktop obtains its PAT through an OAuth-style consent flow rather than copying a token by hand. The desktop is an RFC 8252 loopback client: it binds an ephemeral `127.0.0.1` listener and opens the system browser at `/desktop/authorize` with that loopback `redirect_uri` and a PKCE S256 challenge. An unauthenticated entry bounces through the SPA sign-in and resumes at the consent page. The page asks "Authorize an app on the local machine?" and uses the same term for the requesting application, its optional WireGuard key and the loopback callback address. On allow, identity mints the PAT and navigates the browser to the loopback callback with a single-use redemption code, not the PAT secret; the desktop exchanges code plus verifier at `/desktop/authorize/redeem`, and the PAT is released only when the verifier hashes to the stored challenge. The PAT secret never rides the browser.

The browser's last stop is a dead end. The desktop's listener answers a callback that can complete the flow with a redirect to `/profile?desktop_authorized=1`, a URL released desktops send and cannot change, so identity answers a GET or HEAD of that path, when its first `desktop_authorized` value is exactly `1`, with a 303 to `/signed-in`; every other `/profile` request, a marked POST included, is the SPA exactly as the router's fallback answers it. `/signed-in` says "You have successfully authenticated" and "You can now close this window." and offers no script, link or form: a script cannot close a window it did not open, so the page only says what happened. It renders in the shared page shell under the strict CSP with `no-store`, and only for a signed-in session, checked against the session index so a signed-out or revoked cookie does not count; anyone else gets a 303 to `/` to sign in, since the page claims a sign-in. `signed-in` is a reserved username.

The handoff to the loopback listener is a page the browser navigates from, not a redirect answering the form post, because a redirect chain off a form post falls under the page's `form-action` policy in Chrome. Deny and blocked outcomes reach the loopback target with a stable `error` reason. The redirect URI is validated structurally as a loopback URI (loopback host, `http`, the fixed callback path, a port, nothing else) rather than as a literal, the lifetime is required and clamped, and the scopes must come from a strict allowlist with `desktop.account` only ever alone. PKCE binds the redemption to the requesting process but does not close the login-CSRF residual on a shared multi-user host, which is why the consent copy presents the requester as an unverifiable local app; the `desktop_authorize` module doc carries the full hardening posture.

Enrollment is one optional configuration: a list of ingresses, one per proxy node that terminates WireGuard, the tunnel addresses every ingress interface answers on, and the CIDRs a desktop routes through each tunnel. The three are required together. Every ingress answers on the same addresses and lists every enrolled peer, so one enrolled key is valid on all of them and a desktop reaches each node through that node's own tunnel; no ingress forwards another node's traffic. The list keeps the operator's order, and its first entry is the ingress the single-ingress wire fields describe. Host maps are derived, never configured: each ingress carries its node name `{id}.{proxy host}` and every name below it, which are the node base and the tenant names identity mints for that proxy id, mapped to the ingress addresses. A tenant name is therefore carried only by its own node's tunnel, and a node that is no ingress stays on the public path. The ingress addresses must lie inside the allowed CIDRs, at most one per family. The identity host cannot be a name an ingress carries, because a desktop reads discovery and enrolls before and without any tunnel. A value in one of the single-ingress variables refuses startup instead of being ignored, so a deployment that sets them does not come up with enrollment silently off; the one refusal names every such variable that is set, so it costs one failed start and not one per variable. A refusal names the variable at fault, and for an entry of the list its position, never a value: what is wrong may be a key, an endpoint or a secret pasted in the wrong place.

When enrollment is configured, discovery lists every ingress with its endpoint, public key and host map, beside the allowed CIDRs and keepalive they share, so a desktop holds everything it needs to start a tunnel to any ingress except its own key and address, and an ingress added to the list is visible at the next discovery read. The same object repeats the first ingress's endpoint and public key at its top, which is all a desktop that reads no list takes from it. An optional padded-base64 `wireguard_public_key` rides the authorize session stash and appears on the escaped consent page with the id and endpoint of every ingress, since approving enrolls the key with all of them. Allow mints the PAT, then asks profile to enroll the key for that token, once for every ingress. The enroll body still names a host, the first ingress id, because a profile one release behind keys peers by host and requires it; a current profile places no peer by it, checks only that it is a label and echoes it in its answer, where identity does not read it. An enrollment failure soft-revokes the undelivered token locally and returns `wireguard_enroll_failed` without creating a redemption code; no fleet cut is needed for a credential that never left identity. Success stores the peer's one allocated address set beside the PAT in the redemption payload, with the shared routing policy and the ingress list discovery serves, each key under the redeem's `server_public_key` name. The payload's own `server_public_key`, `endpoint` and `hosts` are the first ingress's: a desktop that reads no list enrolls against the first ingress and reaches the other nodes over their public path, and one that compares the redeem's peer with discovery's finds the same endpoint and key in both. Requests without a key retain the same consent and response shapes.

Each node's peer agent reads `/internal/v1/wireguard/peers?host=<id>` through the internal listener, naming its own node, under the one `WIREGUARD_AGENT_TOKEN` every agent presents: the lists are the same on every host, so a bearer per host would hide nothing. Identity relays profile's response bytes, quoted ETag and 304 without reserialization, and holds no list of its own: a peer profile drops, on a revoke, an expiry or a block, is gone from each host's list at that host's next poll. A profile failure answers 502 so the agent keeps its last set. The one host identity refuses, after the bearer check and with no call to profile, is a host that is not an ingress id while enrollment is configured: the agent's host id and identity's list disagree, by a mistyped id or a node the list does not name, and the 404 says so on the agent's node, while a caller without the bearer sees only the 401. Identity logs the refusal at warn, naming the host and never the bearer, when it starts and once every ten minutes while it lasts, each line carrying the number of polls it stands for: an agent polls every few seconds for as long as it runs, so a line per poll would bury the log, and a single line would leave nothing in a recent window for a state that can last for days. The label comes from the caller, so identity tracks at most 64 refused hosts at once, and a further one is not logged while all of them are inside their interval. While enrollment is not configured there is no list to disagree with, and every well-formed host is relayed. That relay is safe because profile's list does not depend on the host, so it can neither wipe nor misplace a peer, and it is needed because a 404 there would hold every agent on its last list and stop revocations from reaching the nodes. An agent keeps the list it has on anything but a served one, and reconciles nothing before its first. An agent answered 404 therefore leaves its interface as it is, stale peers included: a PAT revoked, expired or blocked meanwhile stays a kernel peer on that node until the agent's host id is in the list or the node's interface is taken down. A node removed from the list has its agent stopped and its interface taken down.

Redemption delivers the PAT once even when its audit write fails: the code stays consumed and the failure is logged without the secret, so audit availability cannot strand an already-minted credential.

### Mobile authorize

The Chan mobile app obtains its `mobile.account` PAT through a dedicated `/mobile/authorize` flow isolated from `/desktop/authorize`. Entry requires the exact registered callback `chan://auth/callback` (validated by parsed-component equality plus raw whitespace, control-character and scheme-slash guards; loopback `http://127.0.0.1` callbacks are rejected here and `chan://auth/callback` is rejected on `/desktop/authorize`), PKCE S256, an ASCII-graphic `state` of 1..=256 bytes, a trimmed `label` of 1..=64 bytes, a positive `expires_in` clamped to `[60, 7_776_000]`, and the sole scope `mobile.account`. An optional canonical padded-base64 32-byte `wireguard_public_key` follows the desktop enrollment transaction above, while callback, scope, session and redemption authority remain mobile-only. Discovery advertises `wireguard.mobile_enrollment: true` only when enrollment is configured; absence means mobile enrollment is unavailable. Pending authorize params and CSRF nonces live under separate session keys (`mobile_authorize`, `mobile_csrf`), and starting either authorize flow clears any stale pending stash of the other so `auth_callback` always resumes at the right consent path or error callback. Approval mints with `TokenOrigin::Mobile` (`created_via_mobile`) into a separate `mobile_redemptions` store; `POST /mobile/authorize/redeem` consumes strictly from `mobile_redemptions`, writes `mobile.redeem`, and returns `{id, secret, label, expires_at}` with the same optional `wireguard` parameters as desktop redemption. Without a key, consent and redemption retain their no-enrollment shapes.

### Devserver WireGuard enrollment

A headless devserver enrolls its WireGuard key without a browser session by presenting its `tunnel`-scoped PAT to `POST /devserver/v1/wireguard/enroll`. Discovery advertises `wireguard.devserver_enrollment: true`, `wireguard.devserver_enroll_url` (`{BASE_URL}/devserver/v1/wireguard/enroll`) and `wireguard.ingress_addresses` when WireGuard enrollment is configured, and `"devserver"` is reserved against usernames so the top-level path never collides with a user handle. The route validates the Bearer PAT via `validate_no_audit` (enforcing user/fleet policy and requiring `tunnel` scope while rejecting `desktop.*` and `mobile.account` tokens with uniform 401), checks `wireguard_public_key` as canonical padded base64 for 32 bytes with unknown request fields rejected, and calls profile to enroll the key against that `token_id`. By default `replace` is `false`, so a second distinct key on the same token returns 409 conflict to catch accidental PAT reuse across machines; passing `replace: true` replaces the key in place on the existing token row without changing its assigned addresses so key rotation or host rebuild preserves devserver sharing grants (which are keyed to the PAT digest). The response returns `{tunnel_url, ingress_addresses, wireguard}` (reusing the `wireguard::Parameters` wire shape) with `Cache-Control: no-store` and `Referrer-Policy: no-referrer`. Because the peer is bound to the `tunnel` PAT, revoking or expiring that PAT or blocking the account drops the peer from every ingress agent's active list automatically.

### Desktop and mobile rosters

`GET /desktop/v1/devservers` (PAT with `desktop.account`) and `GET /mobile/v1/devservers` (PAT with `mobile.account`) list every devserver the account may enter, owned and shared, each with its immutable identity, label, liveness and exact proxy origin while online. Neither route accepts the other client's scope. The body carries an `ETag` and an unchanged roster answers not-modified. Only a dead or wrongly scoped PAT is a terminal failure for the client; an upstream failure tells it to keep the last roster, and a degraded all-offline roster is never served. Roster polls validate the PAT without writing `used` audit rows, since a poll every few seconds is not a use worth recording.

### Desktop and mobile token self-revoke

`DELETE /desktop/v1/token` (accepting `desktop.connect` or `desktop.account`, audited as `revoked_via_desktop`) and `DELETE /mobile/v1/token` (accepting `mobile.account` only, audited as `revoked_via_mobile`) let a native client give back a PAT it will not keep: one whose redeem answer it refused or could not decode past the token, whose store failed, or whose sign-in was cancelled while the redeem or the credential commit ran. The bearer is the whole request. The route reads no token id, no body and no session, so it can revoke only the token presented, a signed-in browser without the header gets 401, and a cross-site page cannot forge the header, which leaves it nothing to protect with CSRF. The token must be live (not revoked, not expired, its owner not blocked) and carry the route's client scope; the lookup skips the fleet and per-user admission policy that gates use, because a paused fleet or a disabled policy must not keep a holder from giving a token back. Anything else answers the same 401 as the roster and the entry mint, which the client reads as nothing left to revoke.

The revoke is the soft one every other path does: `revoked_at` set and the row kept, with its audit row written in the same transaction. The row's action is `revoked_via_desktop` or `revoked_via_mobile` according to the client, not the `revoked` the owner's revoke writes, so the owner's token history never shows a give-back as their own revoke. The token's WireGuard peer leaves the agents' list in the same update, and the same update reads whether the token was ever used (`last_used_at`), so a use racing the revoke is either seen or meets the revoked row and fails. A token nothing used opened nothing, and its revoke cuts nothing. A used one gets the owner's revoke cut as well: the desktop never presents a token it gives back, but another reader of its credential store (a roster poll, an entry mint) can pick the token up in the moment between a cancelled sign-in storing it and taking it back, and a stolen token is presented by whoever holds it, so tunnels and proxy sessions it opened may still be live. Identity then calls profile's revoke, which finds the token revoked, writes no second audit row and reserves its durable cut of the owner's live surface, and runs the same best-effort first cut through devserver-control as the owner's revoke. A task owns the give-back transaction and the cut's spawn together; the request awaits only that task's join handle, whose drop does not cancel the task. Once the give-back commits, its task spawns profile's reservation and the first cut before returning 204, without waiting for either cut to finish. A desktop that hangs up or times out between the commit and that spawn therefore cannot cancel the cut. The owner's revoke can await its cut in the request because profile commits that revoke and the reservation in one transaction; here they are two, and a cut tied to the request would end with it. A failed reservation is logged and does not stop the first cut, but then nothing durable repeats the cut: the token authenticates nothing, a tunnel on it ends at its next lease refresh, and a proxy session the first cut missed runs to its lifetime. An identity that stops before the reservation lands loses the cut the same way. The route has no rate limit of its own, as neither neighbouring PAT route has, and its logs carry the user and never the token.

The self-revoke integration tests wait for the last drop of a request-local tracing subscriber, which both the give-back task and its detached cut retain through `with_current_subscriber`, before reading cut counters; this observes completion even when an unwanted cut has not yet been polled. A per-service post-commit hold, enabled by the `test-util` development feature, lets a test drop the request before the cut is spawned. Normal builds carry no hold.

### Entry credential mint

The entry credential is how a signed-in principal crosses from `gw.{domain}` to a devserver's exact tenant origin without any cookie sharing. Three route families mint it: the share landings for the browser (`ClientType::Browser`), `POST /desktop/v1/devserver/entry` for chan-desktop (`ClientType::Desktop`), and `POST /mobile/v1/devserver/entry` for the mobile app (`ClientType::Mobile`). All follow the same order.

```mermaid
sequenceDiagram
    actor Browser
    participant ID as identity
    participant Profile as profile
    participant Control as devserver-control
    participant Proxy as devserver-proxy

    Browser->>ID: GET /s/owner or /s/owner/workspace
    alt anonymous session
        ID-->>Browser: stash post_login_redirect, 303 to / for sign-in
    else signed-in caller
        ID->>Profile: find_user_by_username owner
        Profile-->>ID: owner user record or 404
        ID->>Profile: get_user caller
        Profile-->>ID: caller user or missing
        alt caller missing or blocked
            ID-->>Browser: 404
        end
        ID->>Control: list the owner's live tunnels by immutable owner id
        Control-->>ID: live devserver_id + proxy_base_url or empty
        ID->>Profile: devserver_access owner devserver caller
        Profile-->>ID: access true or 404
        Note over ID: sign a short-lived Ed25519 entry credential bound to caller, owner, devserver, proxy, audience and path
        ID-->>Browser: no-store form handoff with the credential
        Browser->>Proxy: POST /_chan/entry (credential body)
        Note over Proxy: verify bindings, consume the replay id
        Proxy-->>Browser: 303 clean URL, Set-Cookie __Host-devserver_gate + __Host-devserver_csrf
        Browser->>Proxy: GET /workspace/ with the gate cookie
        Proxy-->>Browser: proxied to the live devserver
    end
```

*Share-landing handoff: resolve the owner and a live devserver, run the profile access check, mint the credential, and let devserver-proxy exchange it for its own host-only cookies.*

1. Validate the path and sanitize the optional `?d=` devserver selector. Without a session, stash the share URL and send the caller to sign-in; the callback consumes the stash and lands the user back here.
2. Resolve the owner handle through profile; an unknown handle gets the same not-found response as a caller without access, so the response alone does not tell a handle that does not exist from a devserver the caller may not enter. Both landings admit the same callers, the owner and every accepted grantee, through the access check in step 4: a grant is the whole devserver, so the root `/s/{owner}` differs from `/s/{owner}/{workspace}` only in the path it signs. A missing or blocked caller gets the same not-found.
3. Resolve the owner's live devservers from devserver-control by immutable owner id, never by username. Pick the `?d=` match, the single live one, or the first the caller can access; an ambiguous selector is refused. Every controller row must carry a lease that verifies under the admission ring and the owning node's base URL.
4. Ask profile `devserver_access(owner, devserver, caller)`. The owner or an accepted grantee passes; anything else is the uniform not-found. A grant is whole-devserver, so the `{workspace}` segment never enters the check.
5. Sign the credential. Its subject is the caller, not the owner, so the opaque session minted on the next leg carries the right identity for upstream attribution. Its audience is the exact tenant origin `{owner}--{disc}.<node base>`, built from the controller row's node base after checking that the base sits exactly one DNS label below the configured proxy apex with the same scheme and port; a row that fails that check is an upstream error, never a fallback to the shared apex. Its `client` claim names the route that minted it, `browser`, `desktop` or `mobile`; the proxy keeps it on the session and signs it into every gateway assertion, and chan-server opens the reverse-tunnel legs only to the owner on a `desktop` session. Every mint states its client in code, so a new mint cannot omit it.
6. Return a no-store handoff. The browser gets an auto-submitting form whose nonce-bound script posts the credential to `{tenant origin}/_chan/entry`; the desktop and mobile clients get JSON with the proxy origin, the exchange URL and the credential, and perform the post themselves. The credential never appears in a navigation URL.

The desktop entry may name an explicit target (owner id, owner, devserver id), its own or one shared with it; absent, the caller's own live list resolves as above. An explicit foreign target is authorized before any live-tunnel lookup, so an absent grant reads the same whether the devserver is online or not. Because the desktop surface is self-scoped (a PAT-authenticated caller asking about its own account), its not-found answers carry a stable reason the desktop can narrate (`no_devserver`, `devserver_offline`, `access_denied`); the cross-user share landings stay uniform on purpose.

### Dashboard and sharing

`/api/me` returns the user, the per-user resolved feature-flag map, and the live-devserver list read from devserver-control by immutable owner id. A controller outage empties the list with a log line rather than failing the dashboard. The dashboard renders one card per devserver; its Open action navigates to the whole-devserver share landing, so the credential is minted at click time, not at page render.

Grants are managed from the dashboard and forwarded to profile over the service bearer; identity does only a cheap shape check before the round trip. A devserver is not created or deleted from the dashboard: its row appears when a tunnel-scope PAT is minted and it goes online when a `chan devserver` registers over the tunnel.

### Feature flags

identity reads the per-user resolved flag map from profile at two points: the OAuth callback (`oauth_login`, the sign-in allowlist) and `/api/me` (the full map, so the SPA can gate affordances such as the Devservers tab behind `share_workspaces`). The map is re-read on every `/api/me`, so a rollout takes effect on the next dashboard load. A profile failure degrades to an empty map, which is the safe default: every flag off means no sign-in and no UI features, and the denial audit distinguishes an unavailable lookup from an explicit policy denial.

### Composite account mutations

identity is the composition boundary for product mutations that span durable state and the live fleet. Each one persists the denial in profile first and then cuts live authority through devserver-control: a stricter user policy or a fleet pause revokes the affected tenant sessions and kills the affected tunnels; access revoke durably revokes PATs and then cuts OAuth sessions, tenant sessions and tunnels; account delete establishes a pending-delete denial, performs the same live cut, and lets profile's quiet-window worker remove the row after a second confirmed cut. Durable state is never rolled back after a partial drain. An unconfirmed downstream cut is reported as an upstream failure carrying only the durable projection and the confirmed counts, which makes a retry convergent without exposing a downstream body.

Every authenticated OAuth session also has a public admin session id mapped to its secret store id. Operators list and revoke sessions by that id, exactly or user-wide; both are idempotent and prune expired rows lazily.

## Key decisions

### Pluggable providers, two deliberately absent

A small `Provider` trait (an authorize request with its PKCE verifier and an optional nonce, a code exchange that returns the user info, an optional button label) backs each provider; adding one is a new file or module under `providers/` plus wiring in `providers_from_vars`, which `Config::from_env` calls. Microsoft is not wired because tenant admins can mint accounts whose verified email is unverifiable from the outside, and email-based linking would let those accounts attach to existing users. Apple is not wired because its setup friction (signing key, team id, key id, JWT rotation) outweighs the projected share.

The generic OpenID Connect provider is a different case from Microsoft: the operator chooses the one issuer, so the operator vouches for every email it marks verified, and those emails attach to existing users the way GitHub's do. An operator who cannot vouch for an issuer's emails should not configure it. One issuer per gateway keeps that trust decision single and visible.

### Email-based identity linking lives in profile

identity passes the provider email along; profile's `upsert_by_identity` decides, in one transaction, whether to link to an existing user. A server-side decision is what stops two concurrent first-time logins from racing on the link.

### Username rules

Usernames are shared validators in `gateway_common::validators`: lowercase alphanumerics and single hyphens, with `--` forbidden because it is the `{owner}--{disc}` separator in tenant host labels. A reserved list blocks anything that could collide with a top-level path under `gw.{domain}/`, and a profanity filter blocks the rest heuristically, with an operator allowlist for false positives. Renames are capped for life so the public namespace (`/s/{username}`, the host labels) does not churn, and a rename kills the caller's live tunnels before profile persists the new handle, because registrations under the old name would fail the owner check and mint origins that no longer resolve to the caller.

### Session contract

The cookie is `__Host-id_session` (`id_session_insecure_dev` when `COOKIE_SECURE=false`, because browsers reject `__Host-` names without `Secure`), host-only on `gw.{domain}` with no `Domain` attribute, `HttpOnly`, `SameSite=Lax`, with an inactivity expiry. devserver-proxy never reads it; cross-service authority is the entry credential. The session id rotates at the privilege boundary, immediately before `user_id` is stored, which closes session fixation. Authenticated sessions are indexed only after that rotation, and every authenticated request checks the store id, user and authentication time against the index and flushes a mismatch; the index's store id is database-only and never serialized or logged. Logout always flushes, even when index resolution fails.

### Constant-time everywhere

OAuth state, every internal bearer and every PAT digest comparison use a timing-safe comparison. Wrong-scope and unknown bearers share one failure shape.

### Entry credential mint, not session sharing

identity alone holds `DEVSERVER_ENTRY_SIGNING_KEY`; proxy nodes receive only the verifying ring. The credential is signed after the profile authorization and the controller lease check, lives seconds, succeeds once, and is accepted only in the body of `POST /_chan/entry`. The proxy replaces it with its own opaque, proxy-local session.

### Disjoint internal bearers

The proxy's validate bearer, the account caller's session-lookup bearer, the peer agent's list bearer, the operator bearer and the account-composite bearer are separate variables. Validation is required; each narrow bearer is optional and an empty value disables its scope. Every configured value must be pairwise distinct or identity refuses to start, so a leaked service-scope token never grants the operator tree.

### Public origins are explicit configuration

`BASE_URL`, `DEVSERVER_PROXY_ORIGIN` and `DEVSERVER_TUNNEL_ORIGIN` are each required and validated as canonical origins at startup; nothing is derived from a base domain. identity never builds a tenant host from the apex alone: entry origins come from the controller-reported node base, checked against the apex. The credential's audience is the exact inbound authority, so if identity and the proxies disagreed on the namespace the handoff would fail closed. The origins are coupled to DNS, the per-node wildcard certificates and the controller's node base template, so they are deploy-time configuration, not runtime knobs.

## Invariants

- A signed-in session always carries a user id and an authentication time matching its indexed store id, and the session id rotates on every successful sign-in.
- The OAuth stash is consumed on first read; a reloaded callback is refused.
- Blocked accounts and accounts without `oauth_login` cannot start a session; both write `login_denied`.
- PATs are stored as digests only; plaintext leaves identity once.
- PAT mint and validation both require readable, enabled fleet and user policy; required-mode absence fails closed.
- The session cookie has no `Domain` attribute and never spans subdomains.
- Every entry credential states its client, its exact audience and its devserver.
- Bearer comparisons run at constant time.
- An OpenID Connect sign-in starts a session only with an ID token verified against the configured issuer's own key set and the nonce its session stored.

## Error model

`identity::Error` is a `thiserror` enum mapped to precise HTTP statuses with short public messages; detail goes to the log. Sibling-service client errors (`ProfileError`, `DevserverControlError`) convert into it so handlers can `?` straight through. The desktop entry's not-found carries a reason body; the share landings' not-found is uniform.

## What is not wired

- WebAuthn or passkeys, and magic-link sign-in.
- Device flow (RFC 8628) for browserless clients: the desktop still rides the user's browser.
- Transparent browser-only renewal of share-link sessions; chan-desktop refreshes its opaque session from its PAT before expiry.
