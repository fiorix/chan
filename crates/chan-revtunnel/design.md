# chan-revtunnel design

chan-revtunnel is reverse port forwarding from a chan devserver to the chan-desktop or phone app connected to it: `cs tunnel [bind:]desktop:devserver ...`, run in a devserver terminal, asks the app that holds the terminal's window to listen on ports of its own machine and forward every connection back to ports on the devserver host. The phone apps follow the desktop with the limits a phone needs (see On a phone). It is `ssh -R` with the roles the chan topology already has. It exists because a devserver can never dial a desktop: only the desktop opens connections, so the devserver asks over a channel the desktop already holds open and the desktop dials back. The name is deliberate: the `chan-tunnel-*` crates are the dial-out gateway tunnel, and this crate is the desktop-facing reverse forward, which works over a direct connection and through a gateway alike.

## Where it sits

The crate holds what both ends must agree on and nothing that belongs to one end's framework. The spec parser is shared by the `cs` CLI (chan-shell) and the control-socket handler (chan-server), so both reject the same input with the same words. The wire contract is shared by chan-server's WebSocket routes and chan-desktop's native client. The devserver registry is held by the `WorkspaceHost` in chan-library and driven by chan-server's control socket. The byte pump is written against channels so the devserver's axum side and the desktop's tungstenite side share it. The desktop client is a cargo feature (`client`, on by default) because it pulls a WebSocket client stack the devserver must not link; chan-server takes the crate without it. Transport is TCP; UDP parses and travels on the wire but is refused at the edge rather than silently behaving like TCP.

## The three legs

```mermaid
flowchart TB
  CS["cs tunnel in a devserver terminal"] -->|"one long-lived control-socket request"| SOCK["chan-server control socket: parse every spec, admit the group under the cap, mint a tunnel id each"]
  SOCK -->|"window_command tunnel_open per tunnel, over the tenant /ws"| SPA["workspace app in the addressed window"]
  SPA -->|"native IPC"| DT["chan-desktop: bind bind_addr:desktop_port"]
  DT -->|"control WebSocket per tunnel"| REG["TunnelRegistry: Ready or Failed"]
  DT -->|"data WebSocket per accepted connection"| CONN["chan-server data route"]
  CONN -->|"dial 127.0.0.1:devserver_port and splice"| SVC["service on the devserver host"]
```

*Every hop after the trigger is desktop-initiated; the devserver only ever asks.*

1. **Trigger.** The control-socket handler pushes a `tunnel_open` window command to the terminal's own window. Addressing the window is also how the desktop is chosen: a window's webview belongs to exactly one desktop process, so no separate selection rule is needed. The payload carries everything the desktop needs to act and no capability of its own: the desktop resolves which devserver to dial from the window's own connection record, never from the payload, so a page that forges the command can only ask its own devserver for what that devserver could already ask.
2. **Control.** The desktop dials one WebSocket per tunnel. Its first frame is the acknowledgement the blocked `cs` waits on: `Ready` with the bound authority (which matters when the request asked for port 0) or `Failed` with the reason. The desktop dials this socket before binding the listener, so a bind failure is reported as a reason instead of a timeout. Afterwards the socket carries nothing but its own liveness, which is the point: it is the lifetime anchor in both directions. `cs` exits, the registration drops, the socket closes, the desktop tears the listener down; the desktop dies, the socket drops, the devserver fails the blocked `cs`.
3. **Data.** The desktop dials one WebSocket per accepted connection; the devserver dials the loopback port and splices. Binary frames are raw bytes both ways. Half-close is negotiated: the devserver advertises it in the trigger, a supporting desktop advertises it on the data-leg URL, and only a leg both sides advertised uses a text marker as the sender's end-of-stream, so each direction can finish independently and a request's EOF does not cut the response. Either side missing the advertisement keeps the contract where either direction ending closes both.

Both WebSocket paths sit under `/api/library/`, because `/api/devserver/` is not forwarded on the gateway's public wildcard and a gateway-attached desktop must be able to reach them.

## The route of a socket

The desktop client dials the control socket and every data socket the same way, and where their bytes travel is the embedder's decision, not the crate's. `ClientConfig::transport` is asked before each dial with the socket's full URL. It answers with a TCP stream already connected toward that URL's authority, or selects the direct dial, or fails the dial; a failed route is never answered by dialing directly, so a host the embedder routes is not reached around its route. Because the question is asked at each dial, a tunnel never dials by a route it remembered, and a data socket opened long after the tunnel did takes the route that holds then.

The route decides nothing else. Over a carried stream the client runs the TLS and WebSocket handshakes it runs over a direct one, addressed to the URL's own host: the same `Host`, the same cookie and Origin or bearer, and the same TLS server name. Verification stays with `ClientConfig::connector`, a separate setting, so a transport cannot widen what a tunnel trusts and a connector cannot move where it dials. Without a transport every socket is dialed directly.

chan-desktop supplies its WireGuard routing decision, the one its window feeds dial by: a CONNECT through the fabric's proxy for a host that is not loopback, the direct dial otherwise. A gateway-attached devserver's tenant name can be one only that proxy carries, with no DNS on the desktop machine, and the tunnel reaches it as the window does. The trait lives in the client half, so the devserver half links neither it nor any transport.

## The spec

A spec reads the way `ssh -R` reads from the machine the command runs on: the listener end first (the desktop), the destination end second (the devserver host), and the two ends are named that way in every error, since "local" and "remote" invert depending on where the reader stands. One side alone names both ends; an optional bind address comes first, with an IPv6 literal bracketed or not, which works because the last two colon fields are always the ports. The bind address defaults to loopback and a non-loopback bind parses on purpose: policy lives at the edges, where the CLI and the desktop warn, so the parser stays a parser.

Each side is a port or an inclusive range, so one spec names one tunnel or many, expanded in port order. Two ranges pair in order and must be the same length; a desktop port of 0 pairs with every port of a devserver range (one OS-picked listener each); a desktop range may fan in to one devserver port; any other fixed desktop port with a devserver range is refused, since one authority listens once. A list that names the same desktop listener twice (the same bind address and fixed port) is refused by the CLI before any round trip and again by the server.

## Lifetime and bounds

A command's tunnels are one group that lives and dies together. The registry admits every tunnel of a command or none of them, checking the host's cap and inserting under one lock so two commands racing against the cap cannot interleave past it; a refusal names the counts. Each `Registration` is a guard whose drop is the single teardown path, so a clean Ctrl-C, a killed client and a panic unwinding the handler all end the tunnel the same way, and the handler drops a command's guards together. On the desktop, every bridge is owned by the tunnel's task set rather than detached, so ending the tunnel also ends the connections it is carrying. Nothing is persisted: a devserver restart takes every tunnel with it, the same lifetime its terminals have.

A data socket may attach only after the desktop reported `Ready`, and a stale or forged tunnel id never causes a dial. A refused devserver-side dial closes that one data socket and leaves the tunnel up. An accept error on the desktop listener never ends a tunnel, since only the command, the devserver or the control socket may; a resource-exhaustion failure pauses before the next accept.

What is not bounded: the connections one tunnel carries and the bytes it moves. On a gateway-attached devserver every data socket is one more substream on the same session that carries the terminal's own WebSocket, so bulk traffic through a tunnel contends directly with the terminal; the code records the cap and the accounting as a TODO.

## On a phone

The phone apps (chan-mobile) answer `tunnel_open` the way the desktop does, from the connection whose pages are served at the invoking page's exact origin, with a phone's limits. The listener binds the phone's loopback only, so a devserver port is never offered to the network the phone is on; at most eight tunnels are open at once; and they live in the foreground only: suspending the app closes every one, and a request while it is suspended is refused. A refusal made once the devserver is known (a bind beyond loopback, the cap, a suspended app) is sent as the control socket's `Failed` frame through `client::refuse`, so `cs tunnel` prints the reason. A dropped control socket reads `desktop or phone app disconnected` to `cs tunnel`, which is also what a phone leaving the foreground looks like from the devserver. A phone has no second WebView, so a tunnel opens in a native view with no IPC: Apple's in-app Safari view on iOS, which keeps the app in the foreground, and a WebView with no JavaScript bridge in a full-screen dialog on Android. The page lists its own devserver's tunnels in the pane menu and opens one by id; the native side builds the address from the listener it holds.

## Boundaries

- The unguessable tunnel id is the only thing naming a tunnel on the two WebSocket paths. Over a gateway the legs additionally present the gateway session cookie and the exact Origin, and chan-server's owner-app gate admits a leg only when the forwarded assertion names the owner on a session minted for the desktop app or a phone app: a grantee's session on any client, the owner's browser session and a stolen browser cookie are all refused, because a leg binds a listener on a device outside what a grant covers, and only the owner's apps dial the legs natively.
- The gate classifies legs, not the trigger. Anyone with a shell on the devserver, a grantee included, can address the owner's window and ask that desktop to open a tunnel; the app forwards the request without a prompt and the desktop binds after only warning about a non-loopback host. The desktop then dials with its own session, so the leg gate is not a boundary against a devserver shell.
- `cs tunnel` is served by a devserver. A standalone `chan serve` and the desktop's own embedded host refuse it at once, since there is no remote desktop to forward to.
- A dropped control socket fails the blocked command immediately. That matches a directly attached desktop, where the socket drops only if the desktop went away, and not a gateway-attached one, whose sessions expire absolutely and whose bridged sockets the proxy force-closes. Holding a registration through a grace window and letting the desktop redial by tunnel id is a recorded TODO; it lands with the authority question on the routes, since it makes the id a resumable credential.
