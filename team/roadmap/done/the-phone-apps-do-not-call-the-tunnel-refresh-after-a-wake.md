# The phone apps do not call the tunnel refresh after a wake

Status: shipped in v0.138.0, unmeasured: after a wake the phone apps refresh each WireGuard ingress and report the gateway ready once every ingress has answered, or after 12 s when one answered and none failed (`93d054abd`, merged at `c995b3f55` on `v0138/phone-integration`, on `main` since `48380cf07`); read by tests against a live loopback WireGuard peer and a silent one; not measured on the Android bench or an iPhone; readiness per page is [a row of its own](../v0.140.0/the-phones-tunnel-refresh-reports-ready-for-the-whole-gateway-not-for-the-pages-own-ingress.md); closed at [v0.138.0](../../release/release-v0.138.0.md). Record before the close: built, not yet measured. Moved out of v0.137.0 by the lead on 2026-12-02 with the owner's agreement ("this is good, let's keep going and complete the roadmap"): the tunnel refresh landed in `chan-wireguard` in v0.137.0, and the phone apps were measured and shipped without calling it (D33).

## What exists

- `Tunnel::refresh()` replaces the tunnel's UDP sockets and returns `Ok` only after an authenticated answer, through the replacement socket, to an initiation the call sent or adopted. Measured costs: on an unchanged network, `Ok` at most about 5 s after the tunnel's own wake initiation (dark up to 5.4 s if that first round trip is slow or lost); on a changed network, about 1 s. Calls are served one at a time; a cancelled and repeated call does not inherit the handshake.
- In v0.137.0 the phone's gateway recovery reports ready at once after a wake, without refreshing or reading the ingress status, and the page's own redial is the way back (D27). Every Android resume row recovered all five channels in about 6 to 9 s on the emulator bench without the refresh.

## To do

Switch the phone's foreground recovery onto the refresh (one call, no queueing or cancel-and-repeat), bring back the status read after `Ok` only if the delivered contract still needs it, turn on the `chan_wireguard::wake` lines in the diagnostic build, and measure on the Android bench against v0.137.0's fixed-5 (the network-change rows matter most), then on the owner's iPhone.

## Built

- The phone's foreground recovery calls `Tunnel::refresh()` for each ingress of each enabled gateway after a wake, and reports the gateway ready when every ingress answered, or when an attempt's 12 s wait ends with at least one answered and none failed; a silent ingress then keeps refreshing. No status read follows the `Ok`: it is an authenticated answer through the tunnel's new sockets, which the status cannot add to.
- An ingress has one refresh at a time. Concurrent recoveries join it; an attempt that stops waiting leaves it running for the next attempt to join; an answer is kept until its gateway's refresh succeeds; after a wait that timed out, a retry's backoff ends once a refresh answers and none failed. A refresh still running at a ready serves only a recovery that joins it before it answers. A background aborts every refresh and refuses new ones until the wake, so a short background costs the wake's refresh one restart.
- A direct connection has no tunnel: while its listener proof holds, its page's recovery starts no gateway recovery. Tests pin each rule, and a test runs the tunnel's own refresh against a live loopback peer (answers) and a silent one (keeps waiting).
- The `chan_wireguard::wake` lines were already on in the diagnostic build's log filter.

Next: measure on the Android bench against v0.137.0's fixed-5 rows (network change first), then on the owner's iPhone.
