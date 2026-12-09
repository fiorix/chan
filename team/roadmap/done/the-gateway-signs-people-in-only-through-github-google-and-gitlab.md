# The gateway signs people in only through GitHub, Google and GitLab

Status: shipped in v0.138.0: a gateway signs people in through one generic OpenID Connect issuer, alone or beside GitHub, Google and GitLab, with the admin tool's `oidc:<sub>` and `user revoke-access` (`a93529bb0` to `aecd62fbc`, on the candidate's branch `v0138/docs-i0`); read by identity's, profile's and admin's suites, the gateway-zone harness's `oidc` scenario (239 of 239 across its 16 scenarios at `216c4460f`) and five Fable reviews; no real issuer, real desktop landing or real Compose and Kubernetes run; closed at [v0.138.0](../../release/release-v0.138.0.md). Record before the close: accepted for v0.139.0 by the owner on 2026-12-08 and moved to v0.138.0 the same day, as its branch came into the v0.138.0 candidate ("i want these in v0.138 as we absorb them here right now; unless there's a major blocker which i dont think is the case"); built and reviewed, it lands with the candidate. The gateway ships in the same v0.138.0 tag as the rest of chan, since the release workflow refuses a tag whose version differs from the gateway's. What is not verified and what remains are at the end of this item.

## What was there

The gateway's identity service wired three sign-in providers, GitHub, Google and GitLab, each at fixed endpoints (`gateway/crates/identity/src/providers/mod.rs`), configured from the environment in `Config::from_env` (`gateway/crates/identity/src/config.rs`). A gateway could not trust any other issuer, so an operator who runs Keycloak, Authentik, Dex, Zitadel or a sign-in service of their own could not use it. The module comment excludes Microsoft because tenant admins can mint unverified emails, which would defeat the verified email that links identities.

## What was asked

A generic OpenID Connect provider, configured by the operator, beside the three fixed ones: one issuer per gateway, discovery and keys fetched lazily, the code flow with PKCE and a nonce, ID tokens verified locally, linking unchanged, and admission and blocking as before.

## What is built

The contract as built is stated in `gateway/crates/identity/design.md` (section "OpenID Connect sign-in") and its settings in `gateway/crates/identity/README.md`.

### Settings

- `OIDC_ISSUER`, `OIDC_CLIENT_ID`, `OIDC_CLIENT_SECRET` and `OIDC_LABEL` (the button text), all four set or none; a partial set refuses to start and names the missing variables without printing a value (`gateway/crates/identity/src/config.rs:oidc_from_vars`).
- The issuer is taken as a raw string: ASCII, `https`, a host, no whitespace, query, fragment or user info, at most 512 bytes, compared and stored as written. The label is trimmed, at most 64 characters, with no control characters (`gateway/crates/identity/src/providers/oidc/mod.rs:Issuer`, `Label`).
- One issuer per gateway, alone or beside GitHub, Google and GitLab. The callback URL is `BASE_URL` plus `/auth/oidc/callback`. `gateway/crates/identity/packaging/identity.env` documents the four, and why an issuer the operator chooses differs from the excluded Microsoft: the operator vouches for the emails it marks verified.

### Flow

- Provider name `oidc`, on the existing routes `/auth/oidc` and `/auth/oidc/callback`. The code flow with PKCE S256, the existing `state` and a nonce kept in the session; scopes `openid email profile`.
- Discovery is fetched on the first sign-in, never at startup, so an unreachable issuer never stops identity. Its `issuer` must equal `OIDC_ISSUER` byte for byte and every endpoint must be `https`. A copy serves for an hour, then keeps serving while one background task fetches the next, and is never served once it is 24 hours old; after a failed fetch with no copy to serve, `/auth/oidc` answers 503 for 10 s.
- The key set is fetched when a token first needs it, again once it is an hour old, and once more for an unknown `kid` at most once a minute.
- The token request is a hand-written form POST, client credentials by Basic unless discovery lists only `client_secret_post`.

### ID token verification on ring

- RS256, ES256 and EdDSA only, verified with ring, already in the gateway's lock, so no new crate (`gateway/crates/identity/src/providers/oidc/jws.rs`). A `crit` header refuses, and keys a header names (`jku`, `jwk`, `x5u`, `x5c`) are never read. A key is chosen by `kid`, type and curve, `use`, `key_ops` and `alg`, and exactly one must match.
- `iss` equals the issuer; `aud` holds the client id, and `azp` equals it where there are several audiences or where present; `exp` is in the future with no leeway; `iat` and `nbf` are at most 60 s ahead; the nonce matches the session's in constant time; `sub` is 1 to 255 bytes. Header and claims are typed, so a repeated key refuses.

### Mapping to the user

- The stored subject is issuer-qualified: the raw issuer, one space, then `sub` (`gateway/crates/identity/src/providers/mod.rs:Provider::stored_subject`). The owner chose it on 2026-12-08 over storing `sub` as written, so a gateway that changes issuer never matches another issuer's people by subject; they link again through the verified email. Profile's identities table already keys provider and subject, so no migration was needed.
- The email is passed only when `email_verified` is JSON `true`. With no email in the ID token, the advertised userinfo endpoint is asked, its `sub` must match, and its email and `email_verified` are read together. The name is `name`, else `preferred_username`; the picture is kept only when `https`. Linking is unchanged (`gateway/crates/gateway-common/src/profile_client.rs:upsert_by_identity`).
- `/api/providers` gains an additive `labels` map, and the sign-in page shows the label (`web/packages/profile/src/views/Login.svelte`).

### The outbound client and the logs

- One client for discovery, keys, token and userinfo, built on chan-tls's client configuration: it trusts the system store or `SSL_CERT_FILE` beside the bundled roots, so an issuer under a private CA works, and offers X25519MLKEM768 first. It follows no redirect, bounds each call, caps each answer (64 KiB, 256 KiB for the key set) and bounds the callback's whole exchange at 12 s inside the callback's 15 s.
- No runtime `http` switch: the shipped binary takes only an `https` issuer. The owner chose this on 2026-12-08 over the accepted test-only switch: the end-to-end harness's stub issuer serves `https` under the harness CA, and in-process tests build the provider through a constructor behind the `test-util` feature (`gateway/crates/identity/src/providers/oidc/testing.rs`).
- Codes, tokens, the nonce, the client secret and the four variables' values are never logged, and an OAuth callback's request span records its path alone.

### The provider trait

`Provider::authorize` is async and returns an `AuthRequest` that carries an optional nonce, `Provider::exchange` takes that nonce, and `label` and `stored_subject` are methods with defaults (`gateway/crates/identity/src/providers/mod.rs:Provider`, `AuthRequest`). GitHub, Google and GitLab change their signatures only, with no change of behaviour, which is how the build reads the accepted boundary "no change to the GitHub, Google and GitLab providers".

### Admin

Added on the owner's word of 2026-12-08 ("yes i agree with the recommendations"):

- The admin tool takes `oidc:<sub>` wherever it takes a user. Identity resolves it, since only identity knows the issuer the stored subject is composed from, at `GET /admin/v1/users/by-oidc-subject?sub=` on its operator admin API, with distinct answers for no linked user and for a gateway with no issuer (`gateway/crates/admin/src/main.rs`, `gateway/crates/identity/src/http.rs:admin_user_by_oidc_subject`).
- `user revoke-access <ident>` ends a user's access (sessions, tokens and tunnels, through identity's access-revoke composite) without blocking them, so they can sign in again.
- A user the admin created by email before their first sign-in is attached through the verified email.

### Packaging

- The deb's `packaging/gateway/scripts/configure.sh` asks the four questions, applies the all-four rule and keeps the earlier answers as defaults on a rerun. Compose's `.env.example` and `init.sh`, and Kubernetes' `identity.yaml` (optional secret keys), `secret.example.yaml` and the sdme pod example, each run a gateway with OIDC alone or beside the fixed providers. `packaging/kube/network-policy.yaml` carries a commented egress rule for an issuer on a private address or another port.
- Each route documents its private CA steps, and the site's gateway pages describe the settings.

## Acceptance, as proved

1. An OIDC-only setup registers one labelled provider and `/api/providers` answers `{"providers":["oidc"],"labels":{"oidc":"<label>"}}` (`gateway/crates/identity/src/config.rs:an_oidc_only_deployment_registers_one_labelled_provider`, `gateway/crates/identity/tests/oidc.rs`); the sign-in page shows one button with that label (`web/packages/profile/src/views/Login.test.ts`).
2. A first sign-in creates the user and a second reuses it; a user made earlier through GitHub with the same verified email is attached (`gateway/crates/identity/tests/oidc.rs:a_first_sign_in_creates_the_user_and_the_second_reuses_it`, `a_github_user_with_the_same_verified_email_is_attached`), with the issuer-qualified key pinned in profile's own suite (`gateway/crates/profile/tests/api.rs:upsert_oidc_identity_keyed_by_issuer_and_subject_attaches_by_email`).
3. Each refusal grants no session (`gateway/crates/identity/tests/oidc.rs:each_invalid_id_token_refuses_without_a_session`, `an_unusable_discovery_answers_unavailable`, `an_unknown_kid_fetches_the_set_once_more_then_refuses_or_rotates`).
4. `email_verified: false` passes no email (`gateway/crates/identity/tests/oidc.rs:an_unverified_email_is_not_passed_so_nothing_attaches`).
5. With the issuer unreachable, identity starts and serves the rest, and OIDC sign-in works once discovery succeeds, with no restart (`gateway/crates/identity/tests/oidc.rs:an_unreachable_issuer_leaves_the_rest_serving_and_recovers_without_a_restart`).
6. A partial set refuses to start (`gateway/crates/identity/src/config.rs:the_partial_oidc_refusal_reads_as_a_sentence`).
7. Amended by the owner on 2026-12-08 to say where each half is proved: desktop authorize completes through the OIDC button in the end-to-end harness's `oidc` scenario, against an `https` stub issuer (`scripts/e2e/gateway-zone.sh:scenario_oidc`, `scripts/e2e/stub-oidc.mjs`), and mobile authorize in process, since no harness drives mobile authorize against the real identity service (`gateway/crates/identity/tests/mobile_authorize.rs:mobile_authorize_completes_through_the_oidc_button`). The harness passed the `oidc` scenario 15 of 15 alone and 239 of 239 across all 16 scenarios at `216c4460f`.
8. Identity's, profile's and admin's suites, the whole gateway's fmt, clippy with `-D warnings` and rustdoc, and the packaging suites were green on the branch at `216c4460f`. The full gate on the candidate and the tagged release are the GA's.

## Not verified

- A real issuer. Only in-process fakes and the harness's stub issuer have signed anyone in; Keycloak, Authentik, Dex and the others have not.
- A real desktop landing. The harness drives desktop authorize to its own loopback listener, so no real chan-desktop has signed in through the OIDC button against a running gateway.
- Real Compose and Kubernetes runs. No `docker compose`, `kubectl` or `sdme apply` was run; the packaging is checked by `packaging/compose/test-init.sh`, `packaging/kube/test-manifests.py` and `packaging/gateway/scripts/test-packaging-isolation.sh`, and by reading.
- The runs above were made at `216c4460f`, before the branch moved onto the candidate; `git range-diff` shows no commit's code changed in that move.

## Remaining work

- The admin tool exits 1 when its admin bearer is missing, where `.agents/gateway.md` gives input errors 2; this is older than the item and holds for every command.
- `configure.sh` refuses the short, octal, hex and trailing-dot IPv4 forms of an issuer host (`https://10.1/x`, `https://sso.example.0x1f/`), but its isolation suite pins only a part over 255 and a fifth part.
- The RSA floor test's arm with the modulus's top bit clear shows such a key passes identity's floor, not that ring verifies it, and its comment could say so (`gateway/crates/identity/src/providers/oidc/jws.rs:an_rsa_modulus_under_256_bytes_is_no_usable_key`).
- The harness's proxydown drain check counts a failed read of the tunnel rows as the row gone (`scripts/e2e/gateway-zone.sh:scenario_proxydown`); this is older than the item.
