# `cs tunnel` through a gateway on the phones

Status: accepted for v0.138.0 by the owner on 2026-12-05 as a follow-up row from the phone lane (decision 26, "1. Direct now, gateway in a new row (Recommended)"), and set the same day to follow in this round once the direct path is pushed ("once we get it working and tested via devserver we'll commit and push then we can make the gateway version work; it's important that tunnels work from devservers connected via gateway"); not started.

## What is asked

A phone that reaches its devserver through a gateway opens, serves and closes `cs tunnel` tunnels as it does on a direct devserver, read end to end through a gateway. When the terminal's window is open on a desktop as well, the phone leaves the tunnel to the desktop silently, as it does on a direct devserver ([`cs tunnel` on the phones](cs-tunnel-does-not-reach-the-phone-apps.md), decisions 25 and 26): no "tunnel failed" on the phone's page for a tunnel the desktop took or refused, and no listener opened and closed again for one the desktop holds.

## What exists today, by reading

- The phone dials a gateway-attached devserver's tunnel sockets with its gateway session cookie and Origin over the fabric transport (`client_config` in `mobile/common/src/revtunnel.rs`), and the devserver admits the owner's phone session to the tunnel legs (`require_owner_app`, `crates/chan-server/src/routes/library.rs`). Unit tests cover each side, and no test opens a tunnel through a gateway, for the phone or the desktop, or reads one on a device. The nearest is the sdme rig's `tunnel_leg_case` (`packaging/gateway/scripts/dev/sdme/devserver-tunnel-e2e/run.sh`), which drives a real gateway and devserver: it upgrades the control leg, reads the gateway's 101, and finds the devserver's 404 for an unknown tunnel in the gateway's journal, for owner desktop, owner browser and grantee desktop sessions, with no phone session.
- A trigger reaches every app showing the window, and the first to dial the control socket back takes the tunnel; the devserver answers a later dial 409, and one after the tunnel has ended 404 (`attach_refusal`, `crates/chan-server/src/routes/tunnel.rs`). The phone waits 1.5 s before it answers, so a desktop normally answers first on either path; on a direct devserver it reads a 409 or 404 (`client::ControlError::Taken`, `Ended`) and stays silent.
- A gateway answers the phone's WebSocket upgrade with 101 before it dials the devserver, then closes with 1011 "upstream refused" on any devserver answer but 101, a 401 or 403 as much as a 409 or 404 (`BridgeSetupError::close_reason`, `gateway/crates/devserver-proxy/src/proxy.rs`); its own 404s (no live registration, a session that does not resolve) come before the upgrade and are failures. So through a gateway the phone reads every status as a failure: a refusal it makes (a bind other than 127.0.0.1, its cap, its port rules) for a tunnel the desktop took goes into a socket the gateway closes and shows on the phone's page as "tunnel failed", and a tunnel it opens is announced, kept for a moment and closed, and a named port from 49152 up is kept by the phone as if it had served it.
- A gateway-attached desktop renews a stale gateway session before it dials (`desktop/src-tauri/src/devserver.rs`), so a renewal slower than the phone's wait lets the phone dial first.
- On a plain request the gateway relays the devserver's status and its response headers, less hop-by-hop ones and unsafe cookies (`strip_response_headers`). A plain GET on the control leg is answered 400 today, by the WebSocket extractor before the tunnel registry is asked (`crates/chan-server/src/routes/tunnel.rs`), so a request that asks a tunnel's state is a new route or a reordered handler.

## To decide

- How the phone learns "taken" or "ended" through a gateway. Two shapes read so far: a plain request the phone makes after its wait, which the devserver answers with the tunnel's state in a header the gateway relays, checked before the phone reserves, binds or refuses (no gateway release; made on a direct devserver too, it would also end the port a phone keeps there for a tunnel a desktop took); or the gateway carrying the devserver's status in its Close reason, read by `client::refuse` and `client::adopt` from the first inbound frame (a gateway release, and read only after the phone binds, so it meets the ask only if the dial moves before the bind).
- Whether a desktop whose gateway session renewal outlasts the phone's wait is outside the acceptance: the phone then answers first, as it can on a direct devserver.
- What test runs a tunnel through a gateway: the sdme rig with a phone session, the gateway's own test harness, or an in-process gateway in `crates/chan/tests/revtunnel_e2e.rs`. The last two need a dev-dependency across the two Cargo workspaces, which share only the `chan-tunnel-*` crates today; the rig needs none.

## Acceptance

- Through a gateway, a phone-only window's `cs tunnel 127.0.0.1:0:<port>` opens, a page loads through it in the phone's tunnel view, and `cs` exiting closes it; a test pins the open, a byte round trip and the close through a gateway.
- With the window open on a desktop and on a gateway-attached phone, `cs tunnel 127.0.0.1:0:<port>`, `cs tunnel 127.0.0.1:50123:<port>` and `cs tunnel 0.0.0.0:8080:<port>` are served or refused by the desktop alone, the phone's page shows nothing, and the phone's kept ports do not change; a test pins it.
- A gateway's own failure (an expired session) still shows on the phone.

Next: design.
