# Revoking a desktop's or phone's sign-in token drops every tunnel and session of its owner

Status: accepted for v0.140.0 by the owner on 2026-12-09, as a row of its own beside [revoking one access token drops every tunnel and browser session of its owner](../v0.139.0/revoking-one-access-token-drops-every-tunnel-and-browser-session-of-its-owner.md), to keep v0.139.0 lean ("let's do b but let's then move this as an item to v0.140 and we keep v0.139 lean"); not started. It ships in a gateway release.

## What is there now

Read on `main` at `818fcb0b8`; nothing was run.

- The desktop and the phone apps sign in to a gateway with an account token (`desktop.account`, `mobile.account`). New desktops ask for `desktop.account` alone; a shipped desktop may still hold a token that also carries `tunnel` (`gateway/crates/identity/src/desktop_authorize.rs:ALLOWED_SCOPES`).
- To open a devserver the app presents that token to `POST /desktop/v1/devserver/entry` or `POST /mobile/v1/devserver/entry` (`gateway/crates/identity/src/http.rs:client_devserver_entry`). Identity signs an assertion that names the caller, the owner, the devserver and the client type (`crates/chan-tunnel-proto/src/gateway_assertion.rs:Claims`), not the token, and the session devserver-control tracks for it names the viewer, the owner and the devserver (`gateway/crates/devserver-control-proto/src/lib.rs:BrowserSessionRow`), not the token either. A session lives at most an hour (`gateway/crates/devserver-proxy/src/config.rs:MAX_SESSION_LIFETIME_SECS`).
- Revoking such a token, by the owner in the profile page, by an operator, or by the app giving it back (`cut_given_back_token`, audited `revoked_via_desktop` or `revoked_via_mobile`), kills every tunnel the owner has and revokes every session the owner holds on any devserver (`first_cut`, and profile's durable `RevocationJob::Subject`). The comment on `cut_given_back_token` gives the reason: tunnels and sessions the token opened may still be live, and nothing records which ones.

So revoking a lost phone's token also ends the owner's sessions on the desktop and in the browser, and drops every devserver's tunnel until it redials.

## Desired contract

The rule the v0.139.0 row sets for devserver tokens, applied to sign-in tokens: revoking one credential ends what it opened and nothing else.

- Every session opened through a desktop or phone entry records the id of the token that opened it, from identity's signing through the proxy to devserver-control.
- Revoking or giving back a token that has no tunnel scope ends only the sessions recorded with its id: no tunnel is cut, and the owner's sessions on other clients stay.
- A token that carries both an account scope and `tunnel` gets both cuts: its own tunnel, by the v0.139.0 row's path, and the sessions recorded with its id.
- A session opened before the change records no token; a token revoke leaves it to end at its expiry, at most an hour later.
- `user revoke-access` and `user block` keep their present reach.

## Implementation boundaries

- Gateway workspace and the assertion crate: identity's entry signing, the assertion's claims (an optional field, so components one release apart still verify each other), devserver-proxy's session creation, devserver-control's session row and a session revoke by token, and profile's revocation outbox.
- No change to the desktop or phone apps: they present the same token to the same routes.

## Acceptance

1. One owner signed in on a desktop and on a phone, each with a session on the same devserver, whose tunnel is live: revoking the phone's token, by the profile page, by an operator and by a give-back, ends the phone's session only; the desktop's session and the tunnel stay, with no redial.
2. A token with both an account scope and `tunnel`: its revoke ends its own tunnel and its sessions, and nothing else.
3. The durable cut alone, with the first cut failed or skipped, gives the same result once it settles.
4. A session opened before the change survives a token revoke and ends at its expiry.

Next: design.
