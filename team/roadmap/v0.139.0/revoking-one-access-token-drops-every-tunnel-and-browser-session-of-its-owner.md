# Revoking one access token drops every tunnel and browser session of its owner

Status: accepted for v0.139.0 by the owner on 2026-12-09, after the v0.138.0 GA ("then the token revoke"); not started. The owner settled its two choices the same day; they are under "Decided". It ships in a gateway release.

## What is there now

Read at `v0.138.0` (`e56144933`); nothing was run.

Every revoke of one access token cuts its owner's whole live surface:

- The owner's revoke (`DELETE /api/tokens/{id}`, `gateway/crates/identity/src/http.rs:tokens_revoke`) has profile revoke the token and reserve a durable cut in the same transaction (`gateway/crates/profile/src/http.rs:revoke_user_token`), then makes a first cut (`first_cut`) that kills every tunnel the owner has (`kill_owner_tunnels`) and revokes every browser session the owner holds on any devserver (`revoke_subject_sessions`). The comment on `first_cut` gives the reason: profile's revoke returns nothing that maps the token to its devserver id, so identity cuts by owner.
- The operator's revoke on identity's admin API (`POST /admin/v1/tokens/{token_id}/revoke`, `admin_tokens_revoke`) makes the same two calls.
- `chan-gateway-admin token revoke` goes to profile (`POST /v1/admin/tokens/{id}/revoke`, `admin_revoke_token`), which reserves the same durable cut and makes no first cut.
- The durable cut is a `RevocationJob::Subject` of the owner, and its worker makes the same two calls (`gateway/crates/profile/src/revocation.rs:attempt`).
- A desktop or phone that gives back the token it presents (`cut_given_back_token`) takes the same first cut.

So revoking one devserver's token drops the tunnel of every other devserver of the same owner, each of which redials on its own valid token, and ends every browser session the owner holds. An account that holds the tokens of many devservers, one per machine, and revokes a machine's token when that machine ends or is reinstalled, cuts all its other machines and its own sessions each time.

The pieces a narrower cut needs exist:

- devserver-control kills one tunnel by owner and devserver (`POST /admin/v1/tunnels/{owner_user_id}/{devserver_id}/kill`, `gateway/crates/devserver-control/src/http.rs`). `DevserverControlClient` (`gateway/crates/gateway-common/src/devserver_control_client.rs`) has no method for it.
- A token's devserver id is the hex SHA-256 of its secret (`crates/chan-tunnel-proto/src/gateway_assertion.rs:devserver_id_from_token`), and the stored `api_tokens.token_hash` is the unpadded base64url SHA-256 of the same secret (`gateway/crates/identity/src/api_tokens.rs:hash_token`). The devserver id follows from the stored row, for tokens minted before this change too, with no new column.
- Profile's revocation outbox already carries a job narrower than a subject: `RevocationJob::Exact`, one subject's sessions on one devserver, reserved when a grant is removed.
- devserver-control revokes sessions by exact subject, owner and devserver, by subject, by session id, by owner, or all (`SessionRevocation`, `gateway/crates/devserver-control-proto/src/lib.rs`); it has no revoke of every session on one devserver.

## Desired contract

- Revoking one token that has the tunnel scope ends the tunnel that token holds and every browser session into that devserver, in the first cut and in the durable cut, and nothing else of its owner's: the owner's other tunnels stay up and the owner's browser sessions on other devservers stay.
- It holds on every revoke of one token: the owner's revoke, identity's admin route and `chan-gateway-admin token revoke`.
- `user revoke-access` and `user block` keep their present reach; they are the commands that cut a person off.
- Each route's answers (202, 404) and audit rows are unchanged.

## Decided

On 2026-12-09 the owner settled both:

1. **Sessions on the revoked devserver** end with its tunnel, which cannot come back once its token is revoked, so no session on that devserver outlives the cut ("yes revoking a token should revoke the browser sessions on that devserver; you recommended right").
2. **Tokens without the tunnel scope** (the desktop's and the phones' sign-in tokens, revoked or given back) are to be narrowed by the same rule, so that revoking one ends only the sessions it opened, in a row of its own in v0.140.0, [revoking a desktop's or phone's sign-in token drops every tunnel and session of its owner](../v0.140.0/revoking-a-desktops-or-phones-sign-in-token-drops-every-tunnel-and-session-of-its-owner.md) ("let's do b but let's then move this as an item to v0.140 and we keep v0.139 lean"). This row leaves their cut as it is.

## Implementation boundaries

- Gateway workspace only: identity, profile, the devserver-control client in gateway-common, and devserver-control and its protocol for a session revoke by owner and devserver.
- The durable cut for one token is its own outbox job, keyed by owner and devserver so a retry is idempotent.
- A test pins that the devserver id derived from a stored `token_hash` equals `devserver_id_from_token` of the secret, so the two encodings cannot drift apart unseen.
- No change to the chan CLI, the desktop or the phones.

## Acceptance

1. One owner with two tunnel tokens, each with a live tunnel and a live browser session into its devserver, and a live browser session on a third devserver: revoking one token by each of the three routes ends its tunnel and the session into it, leaves the other tunnel up with no redial, and leaves the other two sessions valid.
2. The durable cut alone, with the first cut failed or skipped, gives the same result once it settles.
3. A token minted before this change is cut the same way.
4. Revoking or giving back a sign-in token behaves as before this row.
5. `user revoke-access` still ends every session, token and tunnel of the user.

Next: build.
