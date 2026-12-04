# A discarded library window can reconnect and save before learning it was discarded

Status: built and independently reviewed for v0.138.0. The bounded attach and PUT behavior has scoped guest and browser proof; actual phone suspension remains a separate device acceptance requirement.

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

## Implementation and verification

The optional `managed` query carries the page URL's explicit library identity only when it also names a window. Browser-generated window ids, a default library value and control pages do not assert registry membership. The host reader checks its local registry and the serving tenant, including the desktop's `local` identity and a devserver's `lib-*` identity; a control row's foreign display grouping is not ownership. Unavailable host, registry or tenant state returns recoverable 503 rather than discarding a valid page. Confirmed absence or wrong ownership yields a direct discard notice on attach or HTTP 410 with code `window_discarded` on PUT. The event route subscribes before its read and rechecks membership after broadcast lag, including lag before the pump starts. Confirmed absence sends discard and closes; uncertainty closes with retryable code 1013. The PUT route reads before marking persisted or writing any blob backend. tmux control windows use their ordinary terminal or workspace tenant, while devserver connect controls use their separately recorded tenant.

Direct and broadcast notices, ordinary PUT refusal and the keepalive PUT reply for a retained page enter the same library-discard latch. Retry and queued saves stop, reload snapshots clear, window-owned event watches cannot redial after wake or failed native close, and document and scene content channels retain their separate lifecycle. A late server-instance health answer cannot reload a discarded native page while return to Computers is pending or failed. Routed browser popups forward only an explicit caller library identity, keeping legacy unmarked pages unmarked. Status and machine code must both match; unrelated 410 and service failures keep their existing behavior.

The bound is deliberate: `managed_window_put_read_does_not_serialize_a_later_discard` places discard after a successful membership read and proves that accepted write may land, while the next PUT is refused. Atomic serialization or post-write reconciliation remains a separate 4 to 8 hour proposal plus review and deterministic race proof; this implementation claims neither.

Scoped regressions cover registry read certainty, host library and tenant ownership, every session store and Files namespace, exact blob keys, attach ordering and parked first-open commands, classifier mismatch controls, queued and exit saves, and wake after failed close. Browser check `358-managed-window-discard` uses its own real devserver, minted workspace rows and saved session files for missed-attach and held-PUT arms. It is not a native sleep receipt. Existing routed-open and preference fixtures use their actual devserver library identities; the synthetic desktop connection-cover fixture retains an unmanaged generated browser identity. The Windows-lane journal records commands, source revisions, red controls and outstanding results; this item remains open until those receipts and review complete.
