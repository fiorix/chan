# The phone apps do not call the tunnel refresh after a wake

Status: not started. Moved out of v0.137.0 by the lead on 2026-12-02 with the owner's agreement ("this is good, let's keep going and complete the roadmap"): the tunnel refresh landed in `chan-wireguard` in v0.137.0, and the phone apps were measured and shipped without calling it (D33).

## What exists

- `Tunnel::refresh()` replaces the tunnel's UDP sockets and returns `Ok` only after an authenticated answer, through the replacement socket, to an initiation the call sent or adopted. Measured costs: on an unchanged network, `Ok` at most about 5 s after the tunnel's own wake initiation (dark up to 5.4 s if that first round trip is slow or lost); on a changed network, about 1 s. Calls are served one at a time; a cancelled and repeated call does not inherit the handshake.
- In v0.137.0 the phone's gateway recovery reports ready at once after a wake, without refreshing or reading the ingress status, and the page's own redial is the way back (D27). Every Android resume row recovered all five channels in about 6 to 9 s on the emulator bench without the refresh.

## To do

Switch the phone's foreground recovery onto the refresh (one call, no queueing or cancel-and-repeat), bring back the status read after `Ok` only if the delivered contract still needs it, turn on the `chan_wireguard::wake` lines in the diagnostic build, and measure on the Android bench against v0.137.0's fixed-5 (the network-change rows matter most), then on the owner's iPhone.

Next: build.
