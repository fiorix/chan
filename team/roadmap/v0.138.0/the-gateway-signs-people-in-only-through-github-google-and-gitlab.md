# The gateway signs people in only through GitHub, Google and GitLab

Status: accepted for v0.139.0 by the owner on 2026-12-08; not started. It ships in a gateway release.

## What is there now

The gateway's identity service wires three sign-in providers, GitHub, Google and GitLab, each at fixed endpoints (`gateway/crates/identity/src/providers/mod.rs`), configured from the environment in `Config::from_env` (`gateway/crates/identity/src/config.rs`). A gateway cannot trust any other issuer, so an operator who runs Keycloak, Authentik, Dex, Zitadel or a sign-in service of their own cannot use it. The module comment excludes Microsoft because tenant admins can mint unverified emails, which would defeat the verified email that links identities.

## Desired contract

A generic OpenID Connect provider, configured by the operator, beside the three fixed ones.

### Configuration

- `OIDC_ISSUER` (the issuer URL, `https` only), `OIDC_CLIENT_ID`, `OIDC_CLIENT_SECRET` and `OIDC_LABEL` (the button text).
- All four set (non-empty after trimming) or none. A partial set refuses to start and names the missing variable without printing any value.
- One OIDC issuer per gateway. It may stand alone or beside GitHub, Google and GitLab.
- `gateway/crates/identity/packaging/identity.env` documents the four names, commented out. The configuration comments say why a generic issuer differs from the excluded Microsoft: the operator chooses it, so the operator vouches for the emails it asserts.

### Flow

- Provider name `oidc`, so the existing routes apply: `/auth/oidc` and `/auth/oidc/callback` (`Config::redirect_uri`).
- Discovery from `{issuer}/.well-known/openid-configuration`. The document's `issuer` must equal `OIDC_ISSUER` exactly, and `authorization_endpoint`, `token_endpoint` and `jwks_uri` must be present and `https`.
- Discovery and keys are fetched lazily and cached. An unreachable issuer never stops the identity service from starting or serving anything else: only OIDC sign-in fails, with a clear error, until discovery succeeds, and then it works without a restart.
- Authorization code flow with PKCE S256, the existing `state`, and a `nonce` kept in the session. Scopes are fixed: `openid email profile`.
- Token endpoint client authentication `client_secret_basic`, falling back to `client_secret_post` when discovery lists only that, bounded by `OAUTH_EXCHANGE_TIMEOUT`.

### ID token validation

- The signature is verified against the issuer's JWKS, cached, with at most one rate-limited refetch on an unknown `kid`.
- Accepted algorithms: RS256, ES256 and EdDSA. `none` and every HMAC algorithm are refused.
- `iss` equals the issuer; `aud` contains the client id, and with several audiences `azp` equals the client id; `exp` is in the future; `iat` is no more than 60 seconds ahead; `nonce` equals the session's.

### Mapping to the user

- The provider subject is the ID token's `sub`.
- The email is used only when `email_verified` is true. When the ID token carries no email, the advertised userinfo endpoint is called with the access token, and its `sub` must equal the ID token's.
- The display name comes from `name`, else `preferred_username`; the picture from `picture`, `https` only.
- Linking is unchanged: `upsert_by_identity` (`gateway/crates/gateway-common/src/profile_client.rs`) finds `(oidc, sub)`, else attaches by verified email, else creates.

### Sign-in page

- `/api/providers` gains an additive `labels` map, for example `{"providers":["oidc"],"labels":{"oidc":"Example"}}`; clients that read only `providers` keep working.
- `web/packages/profile/src/views/Login.svelte` shows the label from the answer when present, and its own name otherwise.
- The desktop and mobile authorize flows, which already send an unauthenticated browser to the sign-in page and resume after the callback, complete through the OIDC button with no desktop or mobile release.

### Unchanged

Admission (the `oauth_login` flag) and blocking work exactly as today.

### Security

- Every outbound call (discovery, JWKS, token, userinfo) is `https`, has a timeout and a response size cap, and follows no redirect to a non-`https` URL.
- Outbound TLS offers the hybrid post-quantum key exchange chan uses elsewhere (X25519MLKEM768).
- Codes, tokens, the nonce and the client secret never appear in logs or error bodies.
- Tests may use a loopback `http` issuer through a test-only switch, in the spirit of `IDENTITY_OAUTH_ENDPOINTS_BASE`; production configuration refuses a non-`https` issuer.

## Implementation boundaries

- Identity service and the profile sign-in page only; no change to the GitHub, Google and GitLab providers.
- Out of scope: several OIDC issuers per gateway, logout propagation (RP-initiated, front- or back-channel), refresh tokens, dynamic client registration, and claim-based authorization (groups, roles).

## Acceptance

1. With only the OIDC set configured, `/api/providers` answers `{"providers":["oidc"],"labels":{"oidc":"<label>"}}` and the sign-in page shows one button with that label.
2. Against a fake issuer in tests: a first sign-in creates the user and a session; a second reuses the user; a user created earlier through GitHub with the same verified email is attached, not duplicated.
3. Each of these refuses sign-in with a generic error and grants no session: wrong `iss`, wrong `aud`, an `azp` mismatch, an expired token, a bad signature, an unknown `kid` after one refetch, a nonce mismatch, `alg: none`, HS256, a discovery `issuer` mismatch, a non-`https` endpoint.
4. `email_verified: false` yields no email, so no attach by email.
5. With the issuer unreachable, the identity service starts and serves every other route; OIDC sign-in errors until discovery succeeds, then works without a restart.
6. A partial configuration refuses to start, naming the missing variable and printing no value.
7. The desktop and mobile authorize flows complete through the OIDC button in the existing end-to-end harness.
8. `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and the identity tests pass, and the change ships in a tagged gateway release.
