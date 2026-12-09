# The desktop keeps a devserver's token when its address moves to another origin

Status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane ("Add the seven rows"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0.

## What is asked

Editing a desktop devserver row so its address points at another origin (scheme, host or port), with no token pasted, clears the stored token and asks for the new devserver's token, as the phone app does since this round.

## What exists today, by reading

- The desktop's devserver registry (`update` in `desktop/src-tauri/src/config.rs`, behind `PUT /api/library/devservers/{id}`) keeps a stored token whenever the edit leaves the token blank; only `clear_token` removes it.
- So an address edit to another machine sends the old devserver's bearer token to whatever answers the new address: the first probe (`/api/devserver/info`) carries no token, and the workspace fetch that follows it, once the new address answers with a matching protocol, carries the old one (`desktop/src-tauri/src/main.rs`).
- The phone's registry (`mobile/common/src/config.rs`) now compares the dialed origin before and after the edit and clears the token on a move; its form asks for the token. The owner decided both apps should behave this way (decision 3 of the phone lane).

## Acceptance

- A label or path edit keeps the token; an edit that moves the origin with no token clears it; a pasted token wins. Registry tests pin all three, and the launcher form asks for the token on a move.

Next: build.
