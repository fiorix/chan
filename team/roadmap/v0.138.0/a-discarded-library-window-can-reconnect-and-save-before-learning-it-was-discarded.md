# A discarded library window can reconnect and save before learning it was discarded

Status: accepted for v0.138.0 by the owner on 2026-12-02; not started.

## What is there now

At `5ed478da13c794f2b062025e2e953a272cce823a`, discarding a library window removes its registry row and broadcasts `window_discarded` to the sockets serving that window (`crates/chan-library/src/host.rs:WorkspaceHost::discard_window:4414-4428`, `WorkspaceHost::emit_window_command:4436-4455`). A page asleep or disconnected then has no socket to receive that event. The WebSocket attach path joins presence and sends current roster and parked commands without checking whether a library-managed row still exists; the session PUT route writes the blob named by `w` without that membership check (`crates/chan-server/src/routes/ws.rs:ws_upgrade:187-314`, `crates/chan-server/src/routes/sessions.rs:api_put_session:156-200`).

Every page supplies `w`, including ordinary browser tabs whose IDs come from sessionStorage and have no registry row (`web/packages/workspace-app/src/api/client.ts:sessionWindowId:159-185`, `web/packages/workspace-app/src/api/transport.ts:connect:782-808`). A missing row cannot therefore be treated as discard from `w` alone. The page has a discard latch when it receives the frame, but a failed PUT follows the ordinary retry path rather than becoming a terminal discard (`web/packages/workspace-app/src/state/store.svelte.ts:handleWindowCommand:2219-2244`, `sendSessionSnapshot:4375-4393`, `sessionWriteFailed:4423-4443`). Recent session-save recovery changes retain retries after failed native close, but add no server-side membership check to reconnect or PUT (`web/packages/workspace-app/src/state/store.svelte.ts:recoverFailedWindowClose:4860-4869`, `crates/chan-server/src/routes/sessions.rs:api_put_session:156-200`).

## Desired contract

An explicitly library-managed page whose window row is absent learns that it was discarded when it reconnects, even if it has no pending write. A session PUT from that page is refused before it marks or writes a blob, with a stable terminal response that stops retries and later saves. Ordinary browser tabs without a managed row continue to attach and save normally.

## Implementation boundaries

- Carry an explicit managed-window marker derived from the page URL's library and window IDs on both attach and PUT; do not infer it from `w` or the client's default library value.
- Give each tenant access only to its own host's registry membership. Preserve the subscribe-before-snapshot order so a discard concurrent with attach is seen by the direct check or the broadcast.
- Share the page's discard latch and teardown for a direct attach notice and a refused PUT. A strict guarantee against a discard racing a PUT between check and write needs serialization or post-write reconciliation; price and test that stronger boundary separately.
- Estimate 12 to 18 engineering hours for the bounded attach and PUT behavior, with another 4 to 8 hours if the atomic discard/PUT race guarantee is required.

## Acceptance

1. A managed page with a live row attaches normally; one with a missing row receives a direct discard notice on attach, including after a sleep with no pending save.
2. A managed page whose row is missing receives a stable refusal on session PUT, writes no blob, stops retry and redial, and cannot schedule a later save; an unmanaged browser tab works on both library and registry-less hosts.
3. A row minted before its page URL and a parked routed-open command still work. Tests interleave discard with subscribe and membership read, and a failed native close can save back while its row remains.
4. Tests distinguish the bounded attach/PUT fix from the stronger atomic PUT/discard race guarantee and verify whichever guarantee is implemented.
