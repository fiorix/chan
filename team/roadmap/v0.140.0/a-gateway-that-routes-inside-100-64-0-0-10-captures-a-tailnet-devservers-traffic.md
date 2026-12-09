# A gateway that routes inside 100.64.0.0/10 captures a tailnet devserver's traffic

Status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane ("Add the seven rows"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0. Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is asked

A person who runs a self-hosted gateway and also reaches devservers over Tailscale is warned when the gateway's WireGuard pool or routed addresses overlap Tailscale's 100.64.0.0/10, and the docs say what happens.

## What exists today, by reading

- On the phones all non-loopback traffic goes through the loopback proxy, which routes by destination (`mobile/common/src/wireguard.rs`, `crates/chan-wireguard/src/proxy.rs`). A direct devserver whose address falls inside a connected gateway's routed addresses travels that gateway's tunnel instead of Tailscale, and retained protection denies it after the gateway stops.
- With this round's direct rule a phone reaches a devserver over https on another machine; the form's hint is Tailscale's `.ts.net` name, which resolves into 100.64.0.0/10. What a gateway routes through its tunnel is operator-configured: `WIREGUARD_ALLOWED_IPS` (the README's example is `10.7.0.1/32`), with addresses from `WIREGUARD_POOL_V4` (example 10.7.0.0/24). An operator who lists a range inside 100.64.0.0/10 captures the tailnet's traffic, and nothing warns about it.
- Read from module docs; the route was not traced on a device.

## Acceptance

- The gateway's configure step warns when a pool or routed CIDR overlaps 100.64.0.0/10; the gateway and phone docs state the consequence. Optionally, a device reading of the proxy's route log for a direct poll with an overlapping gateway connected.

Next: read, then build.
