//! Phone side of `cs tunnel`: the reverse-tunnel trigger command, the list of
//! a page's tunnels, and the native view a tunnel opens in.
//!
//! A devserver terminal's `cs tunnel` sends `tunnel_open` to the page of the
//! terminal's window, which forwards the payload here as it does to
//! chan-desktop. The devserver to answer is the connection whose pages are
//! served at the origin of the page the window shows, never one the payload
//! names, so a page can only ask its own devserver for what that devserver
//! could already ask itself. The window's address is the one Tauri reports,
//! which on iOS is a navigation's target while it is under way; tunnels are
//! kept per devserver, so a page that reads another devserver's list in that
//! moment cannot end or replace that devserver's tunnels.
//!
//! The phone's rules, beyond the desktop's:
//! - The listener binds 127.0.0.1 only. A request for any other address is
//!   refused: no devserver port is offered to the network the phone is on,
//!   and Android's WebView loads cleartext from 127.0.0.1 alone.
//! - A trigger reaches every app showing the window, and the first to dial
//!   back takes the tunnel. The phone waits [`YIELD_DELAY`] first, so a
//!   desktop showing the same window normally takes it, and then asks the
//!   devserver where the tunnel stands with a plain request ([`STATE_PATH`]),
//!   which a gateway relays as it is. A tunnel already held or ended is left
//!   alone before anything is bound, with no refusal and no error. An unclear
//!   answer (an older devserver, a failed request) leaves the control dial to
//!   decide, and on a direct devserver its 409 or 404 is read the same way
//!   (`ControlError::is_settled`); a gateway answers the upgrade itself and
//!   closes on any devserver refusal, so a dial through one cannot tell those
//!   from a failure.
//! - At most [`MAX_TUNNELS`] are open at once.
//! - Tunnels live in the foreground only. Suspending the app closes every one
//!   ([`Tunnels::close_all`]), which ends each blocked `cs tunnel`, and a
//!   request that arrives while the app is suspended is refused.
//! - Retiring a devserver's connection, which a Reconnect does too, closes
//!   its tunnels ([`Tunnels::close_for`]), since each holds that
//!   connection's credential; a tunnel still opening then is not kept,
//!   unless a direct devserver's Reconnect has put back the same address
//!   and token, the same credential, by the time it opens.
//! - The launcher never takes a port a tunnel held as its origin: a
//!   tunnelled page may have left cache entries or a service worker on that
//!   loopback origin. The launcher draws a fresh port itself from
//!   [`LAUNCHER_PORTS`](crate::config::LAUNCHER_PORTS) and skips the
//!   config's tunnel ports, so the phone binds a tunnel's listener and, if
//!   its port is in that range, keeps the port there before the devserver
//!   hears the tunnel is ready. A port is kept once it is bound, whether or
//!   not the tunnel then opens, and is never dropped; past
//!   [`MAX_TUNNEL_PORTS`](crate::config::MAX_TUNNEL_PORTS) a new one in
//!   that range is refused. A tunnel that asks for port 0 draws from
//!   [`TUNNEL_PICK_PORTS`], below the launcher's range, and keeps none. The
//!   launcher's own ports (live, saved, retired, or holding its grant, which
//!   lasts until the app restarts) are refused to a tunnel.
//! - A tunnel's dial, handshakes included, is bounded, so a devserver that
//!   never answers cannot hold a place under the cap.
//!
//! A refusal made once the devserver is known, up to the tunnel's
//! announcement, is sent over the tunnel's control socket, as a best effort,
//! so `cs tunnel` prints it instead of waiting out its ready timeout: a
//! socket that cannot be dialed, such as a WireGuard route while the app is
//! suspended, leaves the command to its timeout. A suspension or retirement
//! in the moment between the announcement and keeping the tunnel closes it
//! unreported, which `cs tunnel` reads as the app disconnecting. A refusal
//! made before the devserver is known (an unsupported protocol, a page of no
//! connected devserver) has no devserver to tell and reaches only the page;
//! `cs` refuses those protocols and addresses itself.
//!
//! Tunnel sockets are dialed as the window feed's are: a gateway's proxy
//! origin with the session cookie and the exact `Origin`, a direct
//! devserver's own address with its bearer, TLS by the app's connector, and a
//! CONNECT through the WireGuard fabric's proxy for a host that is not
//! loopback.
//!
//! A page lists its own devserver's tunnels and opens one in a native view
//! that carries no IPC ([`crate::MobilePlatform::open_tunnel_view`]).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chan_revtunnel::client::{ClientConfig, ConnectFuture, Transport, TunnelHandle};
use chan_revtunnel::wire::{StateAnswer, TunnelState, STATE_PATH, TUNNEL_PARAM};
use chan_revtunnel::{Proto, TunnelOpen, TunnelSpec};
use tokio_tungstenite::tungstenite::http::Uri;

use crate::config::TUNNEL_PICK_PORTS;
use crate::devserver::DevserverConn;
use crate::AppState;

/// The most tunnels the app holds open at once. Phones are not servers.
pub(crate) const MAX_TUNNELS: usize = 8;

/// What a request refused because the app is suspended says.
const SUSPENDED: &str = "the phone app is not in the foreground; open it and run cs tunnel again";

/// What a tunnel whose devserver's connection was retired while it opened
/// says.
const RETIRED: &str =
    "the devserver's connection closed while the tunnel opened; reconnect and run cs tunnel again";

/// How long a tunnel's control dial may take, TLS and WebSocket handshakes
/// included: five seconds past the wait of `cs tunnel` for an answer, after
/// which the app gives up too and frees the place the request held.
const DIAL_BOUND: Duration = Duration::from_secs(chan_revtunnel::wire::READY_TIMEOUT_SECS + 5);

/// How long the phone may take to ask a tunnel's state before it answers as
/// if the devserver had not said.
const STATE_BOUND: Duration = Duration::from_secs(3);

/// How long the phone waits before it answers a trigger, so a desktop that
/// shows the same window normally answers first.
pub(crate) const YIELD_DELAY: Duration = Duration::from_millis(1500);

// The wait and the state request leave `cs tunnel`'s wait for an answer at
// least 5 seconds for the dial, the bind and the first frame.
const _: () = assert!(
    YIELD_DELAY.as_millis() + STATE_BOUND.as_millis() + 5_000
        <= chan_revtunnel::wire::READY_TIMEOUT_SECS as u128 * 1_000
);

struct Tunnel {
    devserver_port: u16,
    handle: TunnelHandle,
}

/// A tunnel's devserver id and tunnel id. The devserver mints the tunnel id,
/// so two devservers may name theirs alike.
type Key = (String, String);

fn key(devserver_id: &str, tunnel_id: &str) -> Key {
    (devserver_id.to_string(), tunnel_id.to_string())
}

#[derive(Default)]
struct Inner {
    live: HashMap<Key, Tunnel>,
    /// Requests holding a place under the cap and not yet listening.
    opening: usize,
}

/// The app's open tunnels, keyed by devserver and tunnel id.
#[derive(Default)]
pub struct Tunnels {
    inner: Mutex<Inner>,
    #[cfg(test)]
    dial_bound: Mutex<Option<Duration>>,
    #[cfg(test)]
    yield_delay: Mutex<Option<Duration>>,
    #[cfg(test)]
    state_bound: Mutex<Option<Duration>>,
    /// Tests ask a tunnel's state only when they set this, since the other
    /// tests' devservers answer WebSockets alone.
    #[cfg(test)]
    asks_state: Mutex<bool>,
}

/// One tunnel as a page lists it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TunnelRow {
    pub(crate) id: String,
    /// The phone's address for the tunnel, e.g. `http://127.0.0.1:8080/`.
    pub(crate) url: String,
    pub(crate) devserver_port: u16,
}

/// A place under the cap, held while one tunnel opens.
struct Opening<'a>(&'a Tunnels);

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.0.inner.lock().unwrap().opening -= 1;
    }
}

fn tunnel_url(tunnel: &Tunnel) -> String {
    format!("http://{}/", tunnel.handle.bound)
}

impl Tunnels {
    fn asks_state(&self) -> bool {
        #[cfg(test)]
        return *self.asks_state.lock().unwrap();
        #[cfg(not(test))]
        true
    }

    fn yield_delay(&self) -> Duration {
        #[cfg(test)]
        return self.yield_delay.lock().unwrap().unwrap_or(Duration::ZERO);
        #[cfg(not(test))]
        YIELD_DELAY
    }

    fn dial_bound(&self) -> Duration {
        #[cfg(test)]
        if let Some(bound) = *self.dial_bound.lock().unwrap() {
            return bound;
        }
        DIAL_BOUND
    }

    fn state_bound(&self) -> Duration {
        #[cfg(test)]
        if let Some(bound) = *self.state_bound.lock().unwrap() {
            return bound;
        }
        STATE_BOUND
    }

    /// Hold a place under the cap for a devserver's `tunnel_id`, or refuse
    /// with the reason. A tunnel that has ended frees its place, and a
    /// replayed request for a live id takes the place of the tunnel it
    /// replaces.
    fn reserve(&self, devserver_id: &str, tunnel_id: &str) -> Result<Opening<'_>, String> {
        let mut inner = self.inner.lock().unwrap();
        inner.live.retain(|_, t| !t.handle.is_finished());
        let replayed = inner.live.contains_key(&key(devserver_id, tunnel_id));
        let others = inner.live.len() - usize::from(replayed);
        if others + inner.opening >= MAX_TUNNELS {
            return Err(format!(
                "the phone app holds at most {MAX_TUNNELS} tunnels; end one and run cs tunnel again"
            ));
        }
        inner.opening += 1;
        Ok(Opening(self))
    }

    /// Keep a tunnel that is listening, unless the app was suspended or its
    /// devserver's connection retired while it opened. Both are read under
    /// the lock [`Tunnels::close_all`] and [`Tunnels::close_for`] take, and
    /// the suspension sets `suspended` before its close as the retirement
    /// removes the connection before its own, so a tunnel is either kept
    /// before the close ends it or refused after. `current` says whether the
    /// connection the tunnel dialed is still the devserver's.
    fn keep(
        &self,
        key: Key,
        tunnel: Tunnel,
        suspended: &AtomicBool,
        current: impl FnOnce() -> bool,
    ) -> Result<(), String> {
        let previous = {
            let mut inner = self.inner.lock().unwrap();
            if suspended.load(Ordering::Acquire) {
                tunnel.handle.stop();
                return Err(SUSPENDED.to_string());
            }
            if !current() {
                tunnel.handle.stop();
                return Err(RETIRED.to_string());
            }
            inner.live.insert(key, tunnel)
        };
        // A replayed trigger for the same id: the newer listener wins.
        if let Some(previous) = previous {
            previous.handle.stop();
        }
        Ok(())
    }

    /// End every tunnel: the app is leaving the foreground. Each blocked
    /// `cs tunnel` sees its control socket close and exits.
    pub(crate) fn close_all(&self) {
        let ended: Vec<Tunnel> = {
            let mut inner = self.inner.lock().unwrap();
            inner.live.drain().map(|(_, tunnel)| tunnel).collect()
        };
        for tunnel in ended {
            tunnel.handle.stop();
        }
    }

    /// End one devserver's tunnels: its connection is being retired, and
    /// each tunnel holds that connection's credential.
    pub(crate) fn close_for(&self, devserver_id: &str) {
        let ended: Vec<Tunnel> = {
            let mut inner = self.inner.lock().unwrap();
            let keys: Vec<Key> = inner
                .live
                .keys()
                .filter(|(devserver, _)| devserver == devserver_id)
                .cloned()
                .collect();
            keys.iter()
                .filter_map(|key| inner.live.remove(key))
                .collect()
        };
        for tunnel in ended {
            tunnel.handle.stop();
        }
    }

    /// The live tunnels of one devserver, by the phone port they listen on.
    fn rows_for(&self, devserver_id: &str) -> Vec<TunnelRow> {
        let inner = self.inner.lock().unwrap();
        let mut rows: Vec<(u16, TunnelRow)> = inner
            .live
            .iter()
            .filter(|((devserver, _), t)| devserver == devserver_id && !t.handle.is_finished())
            .map(|((_, id), t)| {
                (
                    t.handle.bound.port(),
                    TunnelRow {
                        id: id.clone(),
                        url: tunnel_url(t),
                        devserver_port: t.devserver_port,
                    },
                )
            })
            .collect();
        rows.sort_by_key(|(port, _)| *port);
        rows.into_iter().map(|(_, row)| row).collect()
    }

    /// The address of one of a devserver's live tunnels.
    fn url_for(&self, devserver_id: &str, tunnel_id: &str) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        inner
            .live
            .get(&key(devserver_id, tunnel_id))
            .filter(|t| !t.handle.is_finished())
            .map(tunnel_url)
    }

    #[cfg(test)]
    pub(crate) fn live_count(&self) -> usize {
        let inner = self.inner.lock().unwrap();
        inner
            .live
            .values()
            .filter(|t| !t.handle.is_finished())
            .count()
    }
}

/// Validate the trigger payload into the spec the client binds. UDP parses on
/// the wire but no end relays datagrams, so it is refused with the reason.
fn spec_from_payload(payload: &TunnelOpen) -> Result<TunnelSpec, String> {
    if payload.proto == Proto::Udp {
        return Err("udp tunnels are not implemented yet; only tcp is supported".to_string());
    }
    let bind_addr = payload
        .bind_addr
        .parse()
        .map_err(|e| format!("invalid bind address {:?}: {e}", payload.bind_addr))?;
    Ok(TunnelSpec {
        proto: payload.proto,
        bind_addr,
        desktop_port: payload.desktop_port,
        devserver_port: payload.devserver_port,
    })
}

/// The connection whose pages are served at the origin of the page the window
/// shows.
fn devserver_of_page<R: tauri::Runtime>(
    state: &AppState,
    window: &tauri::WebviewWindow<R>,
) -> Result<(String, DevserverConn), String> {
    let current = window
        .url()
        .map_err(|e| format!("reading the page's URL: {e}"))?;
    state
        .devservers
        .entry_for_origin(&current.origin().ascii_serialization())
        .ok_or_else(|| "this page does not belong to a connected devserver".to_string())
}

/// The route of every tunnel socket, control and data: the dial the window
/// feed takes. A host that is not loopback is reached by a CONNECT through the
/// WireGuard fabric's proxy, which fails closed when the fabric is not up; a
/// loopback host is dialed directly.
struct FabricTransport;

impl Transport for FabricTransport {
    fn connect<'a>(&'a self, uri: &'a Uri) -> ConnectFuture<'a> {
        Box::pin(async move {
            let override_proxy = {
                #[cfg(test)]
                {
                    crate::devserver::current_test_http_proxy()
                }
                #[cfg(not(test))]
                {
                    None
                }
            };
            let route = crate::wireguard::ws_route(uri, override_proxy.as_ref())
                .map_err(std::io::Error::other)?;
            match route {
                None => Ok(None),
                Some(route) => {
                    crate::wireguard::connect_through(route.proxy, &route.host, route.port)
                        .await
                        .map(Some)
                }
            }
        })
    }
}

/// Dial target and credentials for whichever way the devserver is attached,
/// built from the pieces the window feed's socket uses.
async fn client_config(
    conn: &DevserverConn,
    payload: &TunnelOpen,
    spec: TunnelSpec,
) -> Result<ClientConfig, String> {
    let (base_ws_url, bearer, cookie, origin, tls) = match &conn.gateway {
        Some(gateway) => (
            // Each socket appends its own path and query.
            crate::devserver::gateway_ws_url(conn, "")?,
            // The gateway hop authenticates the session; the devserver-level
            // bearer is not part of it.
            None,
            Some(crate::devserver::gateway_cookie_header(conn).await?),
            Some(gateway.proxy_origin.clone()),
            true,
        ),
        None => {
            let origin = crate::devserver::conn_base_origin(conn);
            let ws = match origin.split_once("://") {
                Some(("https", rest)) => format!("wss://{rest}"),
                Some(("http", rest)) => format!("ws://{rest}"),
                _ => return Err(format!("devserver origin {origin:?} has no web scheme")),
            };
            (ws, Some(conn.token.clone()), None, None, conn.https)
        }
    };
    Ok(ClientConfig {
        base_ws_url,
        bearer,
        cookie,
        origin,
        tunnel_id: payload.tunnel_id.clone(),
        spec,
        half_close: payload.half_close,
        connector: if tls {
            Some(crate::devserver::ws_connector()?)
        } else {
            None
        },
        transport: Some(Arc::new(FabricTransport)),
    })
}

/// How many ports a tunnel that asks for port 0 draws before its bind fails.
const TUNNEL_PORT_DRAWS: usize = 64;

/// The launcher's own ports: its live one, its saved one, the ones it
/// retired, and every one it holds a grant on in this process.
fn launcher_own_ports(state: &AppState, cfg: &crate::config::Config) -> Vec<u16> {
    let mut ports = crate::runtime_capability::launcher_granted_ports();
    ports.extend(state.embedded().map(|server| server.addr().port()));
    ports.extend(cfg.embedded_port);
    ports.extend(&cfg.embedded_retired_ports);
    ports
}

/// Why the phone will not listen on `port`, if it will not: it is one of the
/// launcher's own ports. Port 0 is none of them. The cap on kept ports is
/// decided when the port is recorded, under the store's lock.
fn port_refusal(state: &AppState, port: u16) -> Option<String> {
    if port == 0 {
        return None;
    }
    let cfg = match state.store.lock().unwrap().get() {
        Ok(cfg) => cfg,
        Err(error) => return Some(format!("reading the phone app's settings failed: {error}")),
    };
    if launcher_own_ports(state, &cfg).contains(&port) {
        return Some(format!(
            "port {port} is the phone app's own; ask for another"
        ));
    }
    None
}

/// Bind the tunnel's listener on 127.0.0.1 and keep its port from the
/// launcher, before the devserver hears the tunnel is ready: nothing is
/// served on a port the launcher could take next, and a refusal here still
/// reaches `cs tunnel`. Port 0 draws a port from [`TUNNEL_PICK_PORTS`].
fn bind_tunnel_listener(state: &AppState, requested: u16) -> Result<std::net::TcpListener, String> {
    let listener = if requested == 0 {
        draw_tunnel_listener(state)?
    } else {
        // A port that cannot be bound may be the launcher's live one; say so.
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, requested)).map_err(|error| {
            port_refusal(state, requested)
                .unwrap_or_else(|| format!("cannot listen on 127.0.0.1:{requested}: {error}"))
        })?
    };
    let port = listener
        .local_addr()
        .map_err(|error| format!("resolving the bound address: {error}"))?
        .port();
    if let Some(message) = port_refusal(state, port) {
        return Err(message);
    }
    state
        .store
        .lock()
        .unwrap()
        .record_tunnel_port(port)
        .map_err(|error| error.to_string())?;
    Ok(listener)
}

/// A listener on a port drawn from [`TUNNEL_PICK_PORTS`] that is not one of
/// the launcher's, for a tunnel that asks for port 0.
fn draw_tunnel_listener(state: &AppState) -> Result<std::net::TcpListener, String> {
    let cfg = state
        .store
        .lock()
        .unwrap()
        .get()
        .map_err(|error| format!("reading the phone app's settings failed: {error}"))?;
    let own = launcher_own_ports(state, &cfg);
    for _ in 0..TUNNEL_PORT_DRAWS {
        let port = draw_tunnel_port()?;
        if own.contains(&port) {
            continue;
        }
        match std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => return Ok(listener),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(error) => return Err(format!("cannot listen on 127.0.0.1:{port}: {error}")),
        }
    }
    Err(format!(
        "cannot listen on 127.0.0.1: no port from {} to {} was free in {TUNNEL_PORT_DRAWS} draws",
        TUNNEL_PICK_PORTS.start(),
        TUNNEL_PICK_PORTS.end()
    ))
}

fn draw_tunnel_port() -> Result<u16, String> {
    #[cfg(test)]
    {
        if let Some(port) = TEST_TUNNEL_DRAWS.with(|draws| draws.borrow_mut().pop_front()) {
            return Ok(port);
        }
    }
    crate::config::draw_port(&TUNNEL_PICK_PORTS)
        .map_err(|error| format!("drawing a tunnel port: {error}"))
}

/// Where the devserver says the tunnel stands, or `None` when it does not
/// say within `bound`: a failed request, an older devserver without the
/// route, a gateway's own refusal, or an answer that does not parse. Only a
/// `200` carrying the state counts.
async fn tunnel_state(
    conn: &DevserverConn,
    tunnel_id: &str,
    bound: Duration,
) -> Option<TunnelState> {
    let path = format!("{STATE_PATH}?{TUNNEL_PARAM}={tunnel_id}");
    let asked = async {
        let response = crate::devserver::devserver_get_once(conn, &path, bound)
            .await
            .ok()?;
        if response.status() != reqwest::StatusCode::OK {
            return None;
        }
        let answer: StateAnswer = response.json().await.ok()?;
        Some(answer.state)
    };
    tokio::time::timeout(bound, asked).await.ok().flatten()
}

/// Send `message` as the tunnel's `Failed` frame, so `cs tunnel` prints why,
/// as a best effort within the dial bound. False when the devserver answers
/// that another app holds the tunnel or that it has ended: the refusal is
/// then moot, and the phone stays silent.
async fn report_refusal(
    bound: Duration,
    cfg: ClientConfig,
    tunnel_id: &str,
    message: &str,
) -> bool {
    match within(bound, chan_revtunnel::client::refuse(cfg, message)).await {
        Ok(()) => true,
        Err(error) if error.is_settled() => {
            tracing::info!(tunnel = %tunnel_id, %error, "the tunnel is taken or has ended; not refusing it");
            false
        }
        Err(error) => {
            tracing::warn!(tunnel = %tunnel_id, %error, "reporting a refused tunnel failed");
            true
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Ports a port-0 tunnel draws before any random one, in tests.
    static TEST_TUNNEL_DRAWS: std::cell::RefCell<std::collections::VecDeque<u16>> =
        Default::default();
}

/// A tunnel dial, failed when it outlasts `bound`.
async fn within<T, E: From<String>>(
    bound: Duration,
    dial: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    tokio::time::timeout(bound, dial).await.unwrap_or_else(|_| {
        Err(E::from(format!(
            "the devserver did not answer the tunnel's control socket within {}s",
            bound.as_secs()
        )))
    })
}

/// Open the reverse tunnel a devserver's `cs tunnel` asked for, on the phone's
/// loopback.
#[tauri::command]
pub(crate) async fn open_reverse_tunnel<R: tauri::Runtime>(
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<AppState>>,
    payload: TunnelOpen,
) -> Result<(), String> {
    open_reverse_tunnel_impl(&window, state.inner(), payload).await
}

pub(crate) async fn open_reverse_tunnel_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &Arc<AppState>,
    payload: TunnelOpen,
) -> Result<(), String> {
    let spec = spec_from_payload(&payload)?;
    let (devserver_id, conn) = devserver_of_page(state, window)?;
    let devserver_port = spec.devserver_port;
    let cfg = client_config(&conn, &payload, spec.clone()).await?;
    // A desktop showing the same window normally answers first; see the
    // module doc.
    tokio::time::sleep(state.tunnels.yield_delay()).await;
    // A tunnel another app holds, or one that has ended, is left alone, on
    // the devserver's word, before anything is bound; see the module doc.
    if state.tunnels.asks_state() {
        let bound = state.tunnels.state_bound();
        if let Some(found @ (TunnelState::Held | TunnelState::Ended)) =
            tunnel_state(&conn, &payload.tunnel_id, bound).await
        {
            tracing::info!(tunnel = %payload.tunnel_id, state = ?found, "leaving a held or ended tunnel");
            return Ok(());
        }
    }
    let refusal = if state.mobile_suspended.load(Ordering::Acquire) {
        Some(SUSPENDED.to_string())
    } else if !state.devservers.is_same_conn(&devserver_id, &conn) {
        // Retired during the wait.
        Some(RETIRED.to_string())
    } else if spec.bind_addr != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        Some(format!(
            "the phone app listens on 127.0.0.1 only, its own loopback; ask for 127.0.0.1, not {}",
            spec.bind_addr
        ))
    } else {
        // The port is checked once bound, in `bind_tunnel_listener`.
        None
    };
    let reserved = match refusal {
        Some(message) => Err(message),
        None => state.tunnels.reserve(&devserver_id, &payload.tunnel_id),
    };
    let bound = state.tunnels.dial_bound();
    let opening = match reserved {
        Ok(opening) => opening,
        Err(message) => {
            let reported = report_refusal(bound, cfg, &payload.tunnel_id, &message).await;
            return if reported { Err(message) } else { Ok(()) };
        }
    };
    let listener = match bind_tunnel_listener(state, spec.desktop_port) {
        Ok(listener) => listener,
        Err(message) => {
            tracing::warn!(tunnel = %payload.tunnel_id, %message, "refused a tunnel at its bind");
            let reported = report_refusal(bound, cfg, &payload.tunnel_id, &message).await;
            return if reported { Err(message) } else { Ok(()) };
        }
    };
    // A suspension or retirement while the control socket was dialed is
    // refused before Ready, where `cs tunnel` still hears why; `keep` checks
    // both again for one that lands after.
    let current = || state.devservers.is_same_conn(&devserver_id, &conn);
    let still_current = || {
        if state.mobile_suspended.load(Ordering::Acquire) {
            Err(SUSPENDED.to_string())
        } else if !current() {
            Err(RETIRED.to_string())
        } else {
            Ok(())
        }
    };
    let adopted = within(
        bound,
        chan_revtunnel::client::adopt(cfg, listener, still_current),
    )
    .await;
    let handle = match adopted {
        Ok(handle) => handle,
        Err(error) if error.is_settled() => {
            tracing::info!(tunnel = %payload.tunnel_id, %error, "leaving a taken or ended tunnel");
            return Ok(());
        }
        Err(error) => {
            tracing::warn!(tunnel = %payload.tunnel_id, %error, "reverse tunnel failed to open");
            return Err(error.to_string());
        }
    };
    tracing::info!(tunnel = %payload.tunnel_id, bound = %handle.bound, "reverse tunnel listening");
    let kept = state.tunnels.keep(
        key(&devserver_id, &payload.tunnel_id),
        Tunnel {
            devserver_port,
            handle,
        },
        &state.mobile_suspended,
        current,
    );
    drop(opening);
    kept
}

/// The page's own devserver's open tunnels.
#[tauri::command]
pub(crate) fn list_reverse_tunnels<R: tauri::Runtime>(
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<Vec<TunnelRow>, String> {
    list_reverse_tunnels_impl(&window, state.inner())
}

pub(crate) fn list_reverse_tunnels_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) -> Result<Vec<TunnelRow>, String> {
    let (devserver_id, _) = devserver_of_page(state, window)?;
    Ok(state.tunnels.rows_for(&devserver_id))
}

/// Open one of the page's own devserver's tunnels in the platform's native
/// view, which carries no IPC and keeps the app in the foreground.
#[tauri::command]
pub(crate) fn open_reverse_tunnel_view<R: tauri::Runtime>(
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<AppState>>,
    tunnel_id: String,
) -> Result<(), String> {
    open_reverse_tunnel_view_impl(&window, state.inner(), &tunnel_id)
}

pub(crate) fn open_reverse_tunnel_view_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
    tunnel_id: &str,
) -> Result<(), String> {
    let (devserver_id, _) = devserver_of_page(state, window)?;
    let url = state
        .tunnels
        .url_for(&devserver_id, tunnel_id)
        .ok_or_else(|| "that tunnel is not open".to_string())?;
    state.platform()?.open_tunnel_view(&url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LAUNCHER_PORTS, MAX_TUNNEL_PORTS};
    use crate::platform::FakePlatform;
    use chan_revtunnel::ControlFrame;
    use futures::StreamExt;
    use tauri::Manager;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    type WsServer = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    fn test_state() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        (dir, Arc::new(AppState::with_store(store)))
    }

    /// A devserver that accepts every control socket and hands each over.
    async fn mock_devserver() -> (std::net::SocketAddr, tokio::sync::mpsc::Receiver<WsServer>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let Ok(ws) = tokio_tungstenite::accept_async(sock).await else {
                    continue;
                };
                if tx.send(ws).await.is_err() {
                    break;
                }
            }
        });
        (addr, rx)
    }

    /// A devserver that holds its first control socket's handshake until
    /// told: `accepted` hears the connection, and `release` lets the
    /// handshake go on.
    async fn held_devserver() -> (
        std::net::SocketAddr,
        tokio::sync::mpsc::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::mpsc::Receiver<WsServer>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted) = tokio::sync::mpsc::channel(1);
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tokio::spawn(async move {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let _ = accepted_tx.send(()).await;
            if released.await.is_err() {
                return;
            }
            if let Ok(ws) = tokio_tungstenite::accept_async(sock).await {
                let _ = tx.send(ws).await;
            }
        });
        (addr, accepted, release, rx)
    }

    fn direct(addr: std::net::SocketAddr) -> DevserverConn {
        DevserverConn {
            host: addr.ip().to_string(),
            port: addr.port(),
            https: false,
            token: "tok".into(),
            name: "box".into(),
            gateway: None,
        }
    }

    fn payload(id: &str, bind_addr: &str) -> TunnelOpen {
        TunnelOpen {
            tunnel_id: id.into(),
            proto: Proto::Tcp,
            bind_addr: bind_addr.into(),
            desktop_port: 0,
            devserver_port: 3000,
            half_close: true,
        }
    }

    struct Page {
        _dir: tempfile::TempDir,
        state: Arc<AppState>,
        platform: Arc<FakePlatform>,
        _app: tauri::App<tauri::test::MockRuntime>,
        main: tauri::WebviewWindow<tauri::test::MockRuntime>,
        devserver: tokio::sync::mpsc::Receiver<WsServer>,
    }

    /// The app's page open on a directly connected devserver, `ds:1`.
    async fn page_on_a_devserver() -> Page {
        let (dir, state) = test_state();
        let platform = Arc::new(FakePlatform::default());
        state
            .platform
            .set(platform.clone())
            .map_err(|_| "already installed")
            .unwrap();
        let (addr, devserver) = mock_devserver().await;
        state.devservers.set("ds:1".into(), direct(addr));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            &format!("http://{addr}/notes/index.html"),
        );
        Page {
            _dir: dir,
            state,
            platform,
            _app: app,
            main,
            devserver,
        }
    }

    /// The next control socket the phone dials and its first frame. The
    /// socket is handed back: dropping it ends the tunnel.
    async fn control(
        devserver: &mut tokio::sync::mpsc::Receiver<WsServer>,
    ) -> (WsServer, ControlFrame) {
        let mut ws = tokio::time::timeout(std::time::Duration::from_secs(5), devserver.recv())
            .await
            .expect("the phone dials the control socket")
            .unwrap();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("the phone sends a first frame")
            .unwrap()
            .unwrap();
        let Message::Text(text) = frame else {
            panic!("the first frame is text: {frame:?}");
        };
        (ws, serde_json::from_str(&text).unwrap())
    }

    #[tokio::test]
    async fn a_page_opens_a_loopback_listener_for_its_own_devserver() {
        let mut page = page_on_a_devserver().await;
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .expect("the tunnel opens");
        let (_control, ControlFrame::Ready { bound }) = control(&mut page.devserver).await else {
            panic!("the devserver hears Ready");
        };
        let bound: std::net::SocketAddr = bound.parse().unwrap();
        assert!(bound.ip().is_loopback(), "{bound}");
        tokio::net::TcpStream::connect(bound)
            .await
            .expect("the phone listens where it said");
        assert_eq!(
            list_reverse_tunnels_impl(&page.main, &page.state).unwrap(),
            vec![TunnelRow {
                id: "tun-1".into(),
                url: format!("http://{bound}/"),
                devserver_port: 3000,
            }]
        );
    }

    #[tokio::test]
    async fn a_bind_beyond_loopback_is_refused_and_reported() {
        let mut page = page_on_a_devserver().await;
        let err = open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "0.0.0.0"))
            .await
            .unwrap_err();
        assert!(err.contains("127.0.0.1 only"), "{err}");
        assert_eq!(
            control(&mut page.devserver).await.1,
            ControlFrame::Failed { message: err }
        );
        assert_eq!(page.state.tunnels.live_count(), 0);
    }

    /// Android's WebView loads cleartext from 127.0.0.1 alone, so a tunnel
    /// any other loopback address holds could not be opened on the phone.
    #[tokio::test]
    async fn a_bind_to_another_loopback_address_is_refused_and_reported() {
        for bind in ["::1", "127.0.0.2"] {
            let mut page = page_on_a_devserver().await;
            let err = open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", bind))
                .await
                .expect_err(bind);
            assert!(err.contains("127.0.0.1 only"), "{bind}: {err}");
            assert_eq!(
                control(&mut page.devserver).await.1,
                ControlFrame::Failed { message: err }
            );
            assert_eq!(page.state.tunnels.live_count(), 0, "{bind}");
        }
    }

    #[tokio::test]
    async fn udp_is_refused_with_the_reason() {
        let page = page_on_a_devserver().await;
        let mut udp = payload("tun-1", "127.0.0.1");
        udp.proto = Proto::Udp;
        let err = open_reverse_tunnel_impl(&page.main, &page.state, udp)
            .await
            .unwrap_err();
        assert!(err.contains("not implemented"), "{err}");
    }

    #[tokio::test]
    async fn a_page_of_no_connected_devserver_opens_nothing() {
        let page = page_on_a_devserver().await;
        page.main
            .navigate("http://127.0.0.1:9/elsewhere".parse().unwrap())
            .unwrap();
        let err = open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .unwrap_err();
        assert!(err.contains("does not belong"), "{err}");
        assert_eq!(page.state.tunnels.live_count(), 0);
    }

    #[tokio::test]
    async fn the_tunnel_past_the_cap_is_refused_and_reported() {
        let mut page = page_on_a_devserver().await;
        let mut sockets = Vec::new();
        for n in 0..MAX_TUNNELS {
            open_reverse_tunnel_impl(
                &page.main,
                &page.state,
                payload(&format!("tun-{n}"), "127.0.0.1"),
            )
            .await
            .expect("a tunnel under the cap opens");
            sockets.push(page.devserver.recv().await.unwrap());
        }
        let err =
            open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-over", "127.0.0.1"))
                .await
                .unwrap_err();
        assert!(err.contains(&format!("at most {MAX_TUNNELS}")), "{err}");
        assert_eq!(
            control(&mut page.devserver).await.1,
            ControlFrame::Failed { message: err }
        );
        assert_eq!(page.state.tunnels.live_count(), MAX_TUNNELS);

        // A tunnel the devserver ended frees its place.
        drop(sockets.pop());
        let freed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while page.state.tunnels.live_count() == MAX_TUNNELS {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(freed.is_ok(), "an ended tunnel never freed its place");
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-again", "127.0.0.1"))
            .await
            .expect("a freed place takes a tunnel");
    }

    #[test]
    fn opens_in_flight_count_against_the_cap() {
        let tunnels = Tunnels::default();
        let held: Vec<_> = (0..MAX_TUNNELS)
            .map(|n| tunnels.reserve("ds:1", &format!("tun-{n}")).unwrap())
            .collect();
        let err = tunnels
            .reserve("ds:1", "tun-over")
            .err()
            .expect("the cap holds");
        assert!(err.contains("at most"), "{err}");
        drop(held);
        assert!(
            tunnels.reserve("ds:1", "tun-over").is_ok(),
            "an open that ended frees its place"
        );
    }

    #[tokio::test]
    async fn a_replayed_tunnel_at_the_cap_takes_its_own_place() {
        let mut page = page_on_a_devserver().await;
        let mut sockets = Vec::new();
        for n in 0..MAX_TUNNELS {
            open_reverse_tunnel_impl(
                &page.main,
                &page.state,
                payload(&format!("tun-{n}"), "127.0.0.1"),
            )
            .await
            .unwrap();
            sockets.push(page.devserver.recv().await.unwrap());
        }
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-0", "127.0.0.1"))
            .await
            .expect("a replayed id takes the place of the tunnel it replaces");
        assert_eq!(page.state.tunnels.live_count(), MAX_TUNNELS);
    }

    #[tokio::test]
    async fn removing_a_devserver_closes_its_tunnels() {
        let mut page = page_on_a_devserver().await;
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .unwrap();
        let (mut ws, _ready) = control(&mut page.devserver).await;
        // Another devserver's tunnel stays.
        let (other, mut other_devserver) = mock_devserver().await;
        page.state.devservers.set("ds:2".into(), direct(other));
        page.main
            .navigate(format!("http://{other}/notes/").parse().unwrap())
            .unwrap();
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-2", "127.0.0.1"))
            .await
            .unwrap();
        let (_other_control, _ready) = control(&mut other_devserver).await;

        page.state.remove_devserver("ds:1");

        assert_eq!(page.state.tunnels.live_count(), 1);
        assert_eq!(
            list_reverse_tunnels_impl(&page.main, &page.state)
                .unwrap()
                .len(),
            1
        );
        let closed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(frame) = ws.next().await {
                if matches!(frame, Ok(Message::Close(_)) | Err(_)) {
                    return;
                }
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "the removed devserver never saw its tunnel close"
        );
    }

    #[tokio::test]
    async fn a_tunnel_id_names_one_devservers_tunnel() {
        let mut page = page_on_a_devserver().await;
        let first = page.main.url().unwrap();
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .unwrap();
        let (_control, _ready) = control(&mut page.devserver).await;
        let (other, mut other_devserver) = mock_devserver().await;
        page.state.devservers.set("ds:2".into(), direct(other));
        page.main
            .navigate(format!("http://{other}/notes/").parse().unwrap())
            .unwrap();
        // Another devserver opening a tunnel under the same id leaves the
        // first devserver's tunnel alone.
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .unwrap();
        let (_other_control, _ready) = control(&mut other_devserver).await;
        assert_eq!(page.state.tunnels.live_count(), 2);
        page.main.navigate(first).unwrap();
        assert_eq!(
            list_reverse_tunnels_impl(&page.main, &page.state)
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_devserver_that_never_answers_frees_the_place() {
        let page = page_on_a_devserver().await;
        // Accepts the connection and never answers the WebSocket handshake.
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = silent.local_addr().unwrap();
        let _held = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = silent.accept().await {
                held.push(sock);
            }
        });
        page.state.devservers.set("ds:1".into(), direct(addr));
        page.main
            .navigate(format!("http://{addr}/notes/").parse().unwrap())
            .unwrap();
        *page.state.tunnels.dial_bound.lock().unwrap() = Some(Duration::from_millis(300));
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1")),
        )
        .await
        .expect("the dial gives up within its bound")
        .unwrap_err();
        assert!(err.contains("did not answer"), "{err}");
        assert_eq!(page.state.tunnels.inner.lock().unwrap().opening, 0);
    }

    /// A free port in `range`, drawn as the app draws one.
    /// Skips ports a launcher grant holds: other tests in this process mint
    /// them on drawn ports, and the phone refuses those as its own.
    fn free_port_in(range: &std::ops::RangeInclusive<u16>) -> u16 {
        let granted = crate::runtime_capability::launcher_granted_ports();
        loop {
            let port = crate::config::draw_port(range).unwrap();
            if !granted.contains(&port)
                && std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
            {
                return port;
            }
        }
    }

    #[tokio::test]
    async fn a_named_port_in_the_launchers_range_is_kept_from_the_launcher() {
        let mut page = page_on_a_devserver().await;
        let port = free_port_in(&LAUNCHER_PORTS);
        open_reverse_tunnel_impl(
            &page.main,
            &page.state,
            TunnelOpen {
                desktop_port: port,
                ..payload("tun-1", "127.0.0.1")
            },
        )
        .await
        .unwrap();
        let (_control, ControlFrame::Ready { bound }) = control(&mut page.devserver).await else {
            panic!("the devserver hears Ready");
        };
        assert_eq!(bound, format!("127.0.0.1:{port}"));
        let cfg = page.state.store.lock().unwrap().get().unwrap();
        assert!(cfg.launcher_excluded_ports().contains(&port), "{port}");
    }

    #[tokio::test]
    async fn a_port_0_tunnel_draws_below_the_launchers_range_and_keeps_no_port() {
        let mut page = page_on_a_devserver().await;
        let own = free_port_in(&TUNNEL_PICK_PORTS);
        let free = loop {
            let port = free_port_in(&TUNNEL_PICK_PORTS);
            if port != own {
                break port;
            }
        };
        page.state
            .store
            .lock()
            .unwrap()
            .retire_embedded_port(own)
            .unwrap();
        TEST_TUNNEL_DRAWS.with(|draws| draws.borrow_mut().extend([own, free]));
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .unwrap();
        let (_control, ControlFrame::Ready { bound }) = control(&mut page.devserver).await else {
            panic!("the devserver hears Ready");
        };
        assert_eq!(
            bound,
            format!("127.0.0.1:{free}"),
            "the launcher's port was skipped"
        );
        let cfg = page.state.store.lock().unwrap().get().unwrap();
        assert!(cfg.tunnel_ports.is_empty(), "{:?}", cfg.tunnel_ports);
    }

    #[test]
    fn the_cs_tunnel_help_states_the_phones_limits() {
        let help = include_str!("../../../crates/chan-shell/src/help.rs");
        for phrase in [
            format!("at most {MAX_TUNNELS} tunnels"),
            format!("every port from {} up", LAUNCHER_PORTS.start()),
            format!("past {MAX_TUNNEL_PORTS} of those"),
            format!("about {} seconds", YIELD_DELAY.as_secs_f32()),
            format!(
                "from {} to {}",
                TUNNEL_PICK_PORTS.start(),
                TUNNEL_PICK_PORTS.end()
            ),
        ] {
            assert!(help.contains(&phrase), "{phrase}");
        }
    }

    #[tokio::test]
    async fn a_tunnel_still_opening_when_its_devserver_is_removed_is_refused_and_reported() {
        let page = page_on_a_devserver().await;
        let (addr, mut accepted, release, mut devserver) = held_devserver().await;
        page.state.devservers.set("ds:2".into(), direct(addr));
        page.main
            .navigate(format!("http://{addr}/notes/").parse().unwrap())
            .unwrap();
        let opening = tokio::spawn({
            let main = page.main.clone();
            let state = Arc::clone(&page.state);
            async move { open_reverse_tunnel_impl(&main, &state, payload("tun-1", "127.0.0.1")).await }
        });
        tokio::time::timeout(Duration::from_secs(5), accepted.recv())
            .await
            .expect("the phone dials the control socket")
            .unwrap();
        page.state.remove_devserver("ds:2");
        release.send(()).unwrap();
        let err = tokio::time::timeout(Duration::from_secs(5), opening)
            .await
            .expect("the open ends")
            .unwrap()
            .unwrap_err();
        assert!(err.contains("closed while the tunnel opened"), "{err}");
        assert_eq!(page.state.tunnels.live_count(), 0);
        assert_eq!(
            control(&mut devserver).await.1,
            ControlFrame::Failed { message: err },
            "the devserver hears why, not Ready"
        );
    }

    #[tokio::test]
    async fn a_tunnel_whose_app_is_suspended_while_it_opens_is_refused_and_reported() {
        let page = page_on_a_devserver().await;
        let (addr, mut accepted, release, mut devserver) = held_devserver().await;
        page.state.devservers.set("ds:2".into(), direct(addr));
        page.main
            .navigate(format!("http://{addr}/notes/").parse().unwrap())
            .unwrap();
        let opening = tokio::spawn({
            let main = page.main.clone();
            let state = Arc::clone(&page.state);
            async move { open_reverse_tunnel_impl(&main, &state, payload("tun-1", "127.0.0.1")).await }
        });
        tokio::time::timeout(Duration::from_secs(5), accepted.recv())
            .await
            .expect("the phone dials the control socket")
            .unwrap();
        page.state.mobile_suspended.store(true, Ordering::Release);
        release.send(()).unwrap();
        let err = tokio::time::timeout(Duration::from_secs(5), opening)
            .await
            .expect("the open ends")
            .unwrap()
            .unwrap_err();
        assert!(err.contains("not in the foreground"), "{err}");
        assert_eq!(page.state.tunnels.live_count(), 0);
        assert_eq!(
            control(&mut devserver).await.1,
            ControlFrame::Failed { message: err },
            "the devserver hears why, not Ready"
        );
    }

    #[tokio::test]
    async fn a_settings_read_failure_refuses_and_reports_the_tunnel() {
        let mut page = page_on_a_devserver().await;
        let named = free_port_in(&LAUNCHER_PORTS);
        page.state.store.lock().unwrap().fail_reads_for_test();
        for (id, port) in [("tun-named", named), ("tun-picked", 0)] {
            let err = open_reverse_tunnel_impl(
                &page.main,
                &page.state,
                TunnelOpen {
                    desktop_port: port,
                    ..payload(id, "127.0.0.1")
                },
            )
            .await
            .unwrap_err();
            assert!(
                err.contains("reading the phone app's settings failed"),
                "{id}: {err}"
            );
            assert_eq!(
                control(&mut page.devserver).await.1,
                ControlFrame::Failed { message: err }
            );
        }
        assert_eq!(page.state.tunnels.live_count(), 0);
    }

    #[tokio::test]
    async fn a_named_port_that_cannot_be_bound_is_refused_by_whose_it_is() {
        let mut page = page_on_a_devserver().await;
        // The launcher's saved port, held as its live listener holds it.
        let own = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let own_port = own.local_addr().unwrap().port();
        page.state
            .store
            .lock()
            .unwrap()
            .save_embedded_port_if_absent(own_port)
            .unwrap();
        let other_port = free_port_in(&TUNNEL_PICK_PORTS);
        let _other = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, other_port)).unwrap();
        for (id, port, says) in [
            ("tun-own", own_port, "the phone app's own"),
            ("tun-busy", other_port, "cannot listen on"),
        ] {
            let err = open_reverse_tunnel_impl(
                &page.main,
                &page.state,
                TunnelOpen {
                    desktop_port: port,
                    ..payload(id, "127.0.0.1")
                },
            )
            .await
            .unwrap_err();
            assert!(err.contains(says), "{id}: {err}");
            assert_eq!(
                control(&mut page.devserver).await.1,
                ControlFrame::Failed { message: err }
            );
        }
    }

    /// The wait comes before every answer, a refusal included: a phone that
    /// refused at once could end a `cs tunnel` a desktop was about to serve.
    #[tokio::test]
    async fn a_phone_waits_before_it_answers_or_refuses_a_trigger() {
        let wait = Duration::from_millis(300);
        for bind in ["127.0.0.1", "0.0.0.0"] {
            let mut page = page_on_a_devserver().await;
            *page.state.tunnels.yield_delay.lock().unwrap() = Some(wait);
            let started = std::time::Instant::now();
            let opening = tokio::spawn({
                let main = page.main.clone();
                let state = Arc::clone(&page.state);
                async move { open_reverse_tunnel_impl(&main, &state, payload("tun-1", bind)).await }
            });
            let (_control, frame) = control(&mut page.devserver).await;
            assert!(
                started.elapsed() >= wait,
                "{bind}: the phone dialed after {:?}",
                started.elapsed()
            );
            let answer = opening.await.unwrap();
            match (bind, frame) {
                ("127.0.0.1", ControlFrame::Ready { .. }) => answer.unwrap(),
                ("0.0.0.0", ControlFrame::Failed { message }) => {
                    assert_eq!(answer, Err(message))
                }
                (_, frame) => panic!("{bind}: {frame:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_connection_retired_during_the_wait_is_refused_before_the_bind() {
        let mut page = page_on_a_devserver().await;
        *page.state.tunnels.yield_delay.lock().unwrap() = Some(Duration::from_millis(300));
        let port = free_port_in(&LAUNCHER_PORTS);
        let opening = tokio::spawn({
            let main = page.main.clone();
            let state = Arc::clone(&page.state);
            async move {
                let request = TunnelOpen {
                    desktop_port: port,
                    ..payload("tun-1", "127.0.0.1")
                };
                open_reverse_tunnel_impl(&main, &state, request).await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        // A Reconnect with a new token retires the connection.
        let current = page.state.devservers.get("ds:1").unwrap();
        page.state.devservers.set(
            "ds:1".into(),
            DevserverConn {
                token: "new".into(),
                ..current
            },
        );
        let err = opening.await.unwrap().unwrap_err();
        assert_eq!(err, RETIRED);
        assert_eq!(
            control(&mut page.devserver).await.1,
            ControlFrame::Failed { message: err }
        );
        // Refused before the bind, so its port is not kept.
        let kept = page.state.store.lock().unwrap().get().unwrap().tunnel_ports;
        assert!(!kept.contains(&port), "{port} in {kept:?}");
    }

    /// A devserver that answers every control dial with `status`, as one does
    /// when another app holds the tunnel or the tunnel has ended.
    async fn answering_devserver(status: &'static str) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut seen = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => seen.extend_from_slice(&buf[..n]),
                        }
                    }
                    let reply = format!(
                        "HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        addr
    }

    /// A whole HTTP response with `body`.
    fn answer(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// A devserver that answers the tunnel-state request with `reply`, a
    /// whole HTTP response, or holds it unanswered when `reply` is empty, and
    /// accepts every other connection as a WebSocket handed to the test, as
    /// `mock_devserver` does. `asked` hears the head of each state request.
    async fn devserver_with_state(
        reply: String,
    ) -> (
        std::net::SocketAddr,
        tokio::sync::mpsc::Receiver<WsServer>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let (asked_tx, asked) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut unanswered = Vec::new();
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                if head.starts_with(&format!("GET {}?", chan_revtunnel::wire::STATE_PATH)) {
                    let _ = asked_tx.send(head);
                    if reply.is_empty() {
                        unanswered.push(sock);
                    } else {
                        let _ = sock.write_all(reply.as_bytes()).await;
                    }
                    continue;
                }
                let key = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim().to_string())
                });
                let Some(key) = key else {
                    continue;
                };
                let accept =
                    tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
                let switching = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {accept}\r\n\r\n"
                );
                if sock.write_all(switching.as_bytes()).await.is_err() {
                    continue;
                }
                let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                    sock,
                    tokio_tungstenite::tungstenite::protocol::Role::Server,
                    None,
                )
                .await;
                if tx.send(ws).await.is_err() {
                    break;
                }
            }
        });
        (addr, rx, asked)
    }

    /// The app's page on a devserver whose tunnel-state request answers
    /// `reply`, with the phone asking it.
    async fn page_asking_state(
        reply: String,
    ) -> (
        Page,
        tokio::sync::mpsc::Receiver<WsServer>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let page = page_on_a_devserver().await;
        *page.state.tunnels.asks_state.lock().unwrap() = true;
        let (addr, devserver, asked) = devserver_with_state(reply).await;
        page.state.devservers.set("ds:1".into(), direct(addr));
        page.main
            .navigate(format!("http://{addr}/notes/").parse().unwrap())
            .unwrap();
        (page, devserver, asked)
    }

    #[tokio::test]
    async fn a_held_or_ended_tunnel_is_left_before_anything_is_bound() {
        for state in ["held", "ended"] {
            for bind in ["127.0.0.1", "0.0.0.0"] {
                let reply = answer("200 OK", &format!(r#"{{"state":"{state}"}}"#));
                let (page, mut devserver, mut asked) = page_asking_state(reply).await;
                let port = free_port_in(&LAUNCHER_PORTS);
                let request = TunnelOpen {
                    desktop_port: port,
                    ..payload("tun-1", bind)
                };
                open_reverse_tunnel_impl(&page.main, &page.state, request)
                    .await
                    .unwrap_or_else(|err| panic!("{state} {bind}: {err}"));
                let head = tokio::time::timeout(Duration::from_secs(5), asked.recv())
                    .await
                    .expect("the phone asks the tunnel's state")
                    .unwrap();
                assert!(head.contains("?tunnel=tun-1 "), "{head}");
                assert!(
                    head.to_ascii_lowercase()
                        .contains("authorization: bearer tok"),
                    "{head}"
                );
                // Neither an answer nor a refusal reaches the devserver.
                assert!(
                    tokio::time::timeout(Duration::from_millis(200), devserver.recv())
                        .await
                        .is_err(),
                    "{state} {bind}: the phone dialed the control socket"
                );
                let kept = page.state.store.lock().unwrap().get().unwrap().tunnel_ports;
                assert!(!kept.contains(&port), "{state} {bind}: {port} kept");
                assert_eq!(page.state.tunnels.live_count(), 0);
            }
        }
    }

    #[tokio::test]
    async fn a_waiting_tunnel_or_an_unclear_answer_is_answered_as_before() {
        for reply in [
            answer("200 OK", r#"{"state":"waiting"}"#),
            answer("404 Not Found", r#"{"error":"not found"}"#),
            answer("401 Unauthorized", ""),
            answer("500 Internal Server Error", ""),
            answer("200 OK", "<html>"),
            answer("200 OK", r#"{"state":"later"}"#),
            // Only a 200 counts, whatever another status carries.
            answer("404 Not Found", r#"{"state":"ended"}"#),
            answer("500 Internal Server Error", r#"{"state":"held"}"#),
        ] {
            let (page, mut devserver, mut asked) = page_asking_state(reply.clone()).await;
            open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
                .await
                .unwrap_or_else(|err| panic!("{reply}: {err}"));
            tokio::time::timeout(Duration::from_secs(5), asked.recv())
                .await
                .expect("the phone asks the tunnel's state");
            let (_control, frame) = control(&mut devserver).await;
            assert!(
                matches!(frame, ControlFrame::Ready { .. }),
                "{reply}: {frame:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_state_request_that_outlasts_its_bound_is_answered_as_before() {
        let (page, mut devserver, mut asked) = page_asking_state(String::new()).await;
        // The dial bound stays at its default, well past this test's limit.
        *page.state.tunnels.state_bound.lock().unwrap() = Some(Duration::from_millis(300));
        tokio::time::timeout(
            Duration::from_secs(5),
            open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1")),
        )
        .await
        .expect("the phone goes on once the state request's bound passes")
        .unwrap();
        asked
            .try_recv()
            .expect("the phone asked the tunnel's state");
        let (_control, frame) = control(&mut devserver).await;
        assert!(matches!(frame, ControlFrame::Ready { .. }), "{frame:?}");
    }

    /// Through a gateway the phone asks at the proxy origin with its gateway
    /// session and never the devserver's bearer, and leaves a held tunnel
    /// before it dials.
    #[tokio::test]
    async fn through_a_gateway_a_held_tunnel_is_left_on_the_sessions_answer() {
        let page = page_on_a_devserver().await;
        *page.state.tunnels.asks_state.lock().unwrap() = true;
        let (addr, mut devserver, mut asked) =
            devserver_with_state(answer("200 OK", r#"{"state":"held"}"#)).await;
        let host = "alice--aaaaaaaaaaaa.p1.localtest.me";
        let origin = format!("http://{host}:{}", addr.port());
        let gw = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf");
        // The connection's own address reaches nothing: only the proxy
        // origin answers.
        page.state.devservers.set(
            "ds:1".into(),
            DevserverConn {
                host: "direct.invalid".into(),
                port: 9,
                https: false,
                token: "devserver-bearer".into(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        page.main
            .navigate(format!("{origin}/notes/").parse().unwrap())
            .unwrap();
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .unwrap();
        let head = tokio::time::timeout(Duration::from_secs(5), asked.recv())
            .await
            .expect("the phone asks the tunnel's state through the gateway")
            .unwrap();
        let lower = head.to_ascii_lowercase();
        assert!(head.contains("?tunnel=tun-1 "), "{head}");
        assert!(
            lower.contains("cookie: __host-devserver_gate=test-gate"),
            "{head}"
        );
        assert!(!lower.contains("authorization:"), "{head}");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), devserver.recv())
                .await
                .is_err(),
            "the phone dialed the control socket"
        );
        assert_eq!(page.state.tunnels.live_count(), 0);
    }

    #[tokio::test]
    async fn a_taken_or_ended_tunnel_is_left_silently() {
        let page = page_on_a_devserver().await;
        for (status, id) in [
            ("409 Conflict", "tun-taken"),
            ("404 Not Found", "tun-ended"),
        ] {
            let addr = answering_devserver(status).await;
            page.state.devservers.set("ds:2".into(), direct(addr));
            page.main
                .navigate(format!("http://{addr}/notes/").parse().unwrap())
                .unwrap();
            open_reverse_tunnel_impl(&page.main, &page.state, payload(id, "127.0.0.1"))
                .await
                .unwrap_or_else(|err| {
                    panic!("{status}: an open of a taken or ended tunnel: {err}")
                });
            // A refusal the tunnel's state made moot is not reported, nor an
            // error.
            page.state.mobile_suspended.store(true, Ordering::Release);
            open_reverse_tunnel_impl(&page.main, &page.state, payload(id, "127.0.0.1"))
                .await
                .unwrap_or_else(|err| {
                    panic!("{status}: a refusal of a taken or ended tunnel: {err}")
                });
            page.state.mobile_suspended.store(false, Ordering::Release);
        }
        assert_eq!(page.state.tunnels.live_count(), 0);
    }

    #[tokio::test]
    async fn a_tunnel_whose_connection_retired_after_its_announcement_is_not_kept() {
        let page = page_on_a_devserver().await;
        let (addr, _devserver) = mock_devserver().await;
        let cfg = client_config(
            &direct(addr),
            &payload("tun-1", "127.0.0.1"),
            spec_from_payload(&payload("tun-1", "127.0.0.1")).unwrap(),
        )
        .await
        .unwrap();
        let handle = chan_revtunnel::client::open(cfg).await.unwrap();
        let err = page
            .state
            .tunnels
            .keep(
                key("ds:1", "tun-1"),
                Tunnel {
                    devserver_port: 3000,
                    handle,
                },
                &AtomicBool::new(false),
                || false,
            )
            .unwrap_err();
        assert!(err.contains("closed while the tunnel opened"), "{err}");
        assert_eq!(page.state.tunnels.live_count(), 0);
    }

    #[tokio::test]
    async fn a_port_the_launcher_holds_or_held_is_refused_and_reported() {
        let mut page = page_on_a_devserver().await;
        {
            let mut store = page.state.store.lock().unwrap();
            store.save_embedded_port_if_absent(4567).unwrap();
            // Retires the saved 4567 with 4568.
            store.retire_embedded_port(4568).unwrap();
            store.save_embedded_port_if_absent(4569).unwrap();
        }
        // A port the launcher held a grant on this run, though no longer in
        // the config.
        let granted = free_port_in(&LAUNCHER_PORTS);
        crate::runtime_capability::mint_launcher_origin_grant(
            page._app.handle(),
            std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, granted)),
        )
        .unwrap();
        for port in [4567, 4568, 4569, granted] {
            let err = open_reverse_tunnel_impl(
                &page.main,
                &page.state,
                TunnelOpen {
                    desktop_port: port,
                    ..payload(&format!("tun-{port}"), "127.0.0.1")
                },
            )
            .await
            .unwrap_err();
            assert!(err.contains("the phone app's own"), "{err}");
            assert_eq!(
                control(&mut page.devserver).await.1,
                ControlFrame::Failed { message: err }
            );
        }
        assert_eq!(page.state.tunnels.live_count(), 0);
    }

    #[tokio::test]
    async fn a_new_port_in_the_launchers_range_past_the_cap_is_refused_and_reported() {
        let mut page = page_on_a_devserver().await;
        let used = free_port_in(&LAUNCHER_PORTS);
        let new = loop {
            let port = free_port_in(&LAUNCHER_PORTS);
            if port != used {
                break port;
            }
        };
        {
            let mut store = page.state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.tunnel_ports = LAUNCHER_PORTS
                .filter(|port| *port != used && *port != new)
                .take(MAX_TUNNEL_PORTS - 1)
                .collect();
            cfg.tunnel_ports.push(used);
            store.save(&cfg).unwrap();
        }
        let err = open_reverse_tunnel_impl(
            &page.main,
            &page.state,
            TunnelOpen {
                desktop_port: new,
                ..payload("tun-new", "127.0.0.1")
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("ask for a port below"), "{err}");
        assert_eq!(
            control(&mut page.devserver).await.1,
            ControlFrame::Failed { message: err }
        );
        // Port 0, a port below the range and a port used before all open.
        let mut sockets = Vec::new();
        for (id, port) in [
            ("tun-picked", 0),
            ("tun-low", free_port_in(&TUNNEL_PICK_PORTS)),
            ("tun-again", used),
        ] {
            open_reverse_tunnel_impl(
                &page.main,
                &page.state,
                TunnelOpen {
                    desktop_port: port,
                    ..payload(id, "127.0.0.1")
                },
            )
            .await
            .unwrap_or_else(|err| panic!("{id}: {err}"));
            sockets.push(control(&mut page.devserver).await);
        }
        let cfg = page.state.store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.tunnel_ports.len(), MAX_TUNNEL_PORTS);
    }

    #[tokio::test]
    async fn a_tunnel_whose_port_cannot_be_recorded_is_refused_and_reported() {
        let mut page = page_on_a_devserver().await;
        let port = free_port_in(&LAUNCHER_PORTS);
        page.state
            .store
            .lock()
            .unwrap()
            .fail_saves_for_test(false, 0);
        let err = open_reverse_tunnel_impl(
            &page.main,
            &page.state,
            TunnelOpen {
                desktop_port: port,
                ..payload("tun-1", "127.0.0.1")
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("recording the tunnel's port failed"), "{err}");
        assert_eq!(
            control(&mut page.devserver).await.1,
            ControlFrame::Failed { message: err },
            "the devserver hears why, not Ready"
        );
        assert_eq!(page.state.tunnels.live_count(), 0);
        assert!(
            std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err(),
            "nothing listens on the port"
        );
    }

    #[tokio::test]
    async fn a_refusal_to_a_devserver_that_never_answers_ends_within_the_bound() {
        let page = page_on_a_devserver().await;
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = silent.local_addr().unwrap();
        let _held = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = silent.accept().await {
                held.push(sock);
            }
        });
        page.state.devservers.set("ds:1".into(), direct(addr));
        page.main
            .navigate(format!("http://{addr}/notes/").parse().unwrap())
            .unwrap();
        *page.state.tunnels.dial_bound.lock().unwrap() = Some(Duration::from_millis(300));
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "0.0.0.0")),
        )
        .await
        .expect("the refusal gives up within its bound")
        .unwrap_err();
        assert!(err.contains("127.0.0.1 only"), "{err}");
    }

    #[tokio::test]
    async fn another_devservers_tunnel_of_the_same_id_at_the_cap_is_not_a_replay() {
        let mut page = page_on_a_devserver().await;
        let mut sockets = Vec::new();
        for n in 0..MAX_TUNNELS {
            open_reverse_tunnel_impl(
                &page.main,
                &page.state,
                payload(&format!("tun-{n}"), "127.0.0.1"),
            )
            .await
            .unwrap();
            sockets.push(page.devserver.recv().await.unwrap());
        }
        let (other, mut other_devserver) = mock_devserver().await;
        page.state.devservers.set("ds:2".into(), direct(other));
        page.main
            .navigate(format!("http://{other}/notes/").parse().unwrap())
            .unwrap();
        let err = open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-0", "127.0.0.1"))
            .await
            .unwrap_err();
        assert!(err.contains(&format!("at most {MAX_TUNNELS}")), "{err}");
        assert_eq!(
            control(&mut other_devserver).await.1,
            ControlFrame::Failed { message: err }
        );
        assert_eq!(page.state.tunnels.live_count(), MAX_TUNNELS);
    }

    #[tokio::test]
    async fn suspending_the_app_closes_every_tunnel() {
        let mut page = page_on_a_devserver().await;
        page._app.manage(Arc::clone(&page.state));
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .unwrap();
        let mut ws = page.devserver.recv().await.unwrap();
        let _ready = ws.next().await;

        crate::mobile_auth::suspend_mobile(page._app.handle()).unwrap();

        assert_eq!(page.state.tunnels.live_count(), 0);
        let closed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(frame) = ws.next().await {
                if matches!(frame, Ok(Message::Close(_)) | Err(_)) {
                    return;
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "the devserver never saw the tunnel close");
    }

    #[tokio::test]
    async fn a_request_while_suspended_is_refused_and_reported() {
        let mut page = page_on_a_devserver().await;
        page.state.mobile_suspended.store(true, Ordering::Release);
        let err = open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .unwrap_err();
        assert!(err.contains("not in the foreground"), "{err}");
        assert_eq!(
            control(&mut page.devserver).await.1,
            ControlFrame::Failed { message: err }
        );
        assert_eq!(page.state.tunnels.live_count(), 0);
    }

    #[tokio::test]
    async fn a_tunnel_opened_across_a_suspension_is_not_kept() {
        let page = page_on_a_devserver().await;
        let (addr, _devserver) = mock_devserver().await;
        let cfg = client_config(
            &direct(addr),
            &payload("tun-1", "127.0.0.1"),
            spec_from_payload(&payload("tun-1", "127.0.0.1")).unwrap(),
        )
        .await
        .unwrap();
        let handle = chan_revtunnel::client::open(cfg).await.unwrap();
        let suspended = AtomicBool::new(true);
        let err = page
            .state
            .tunnels
            .keep(
                key("ds:1", "tun-1"),
                Tunnel {
                    devserver_port: 3000,
                    handle,
                },
                &suspended,
                || true,
            )
            .unwrap_err();
        assert!(err.contains("not in the foreground"), "{err}");
        assert_eq!(page.state.tunnels.live_count(), 0);
    }

    #[tokio::test]
    async fn a_page_lists_and_opens_only_its_own_devservers_tunnels() {
        let mut page = page_on_a_devserver().await;
        open_reverse_tunnel_impl(&page.main, &page.state, payload("tun-1", "127.0.0.1"))
            .await
            .unwrap();
        let (_control, ControlFrame::Ready { bound }) = control(&mut page.devserver).await else {
            panic!("the devserver hears Ready");
        };

        open_reverse_tunnel_view_impl(&page.main, &page.state, "tun-1").unwrap();
        assert_eq!(
            page.platform.calls.lock().unwrap().as_slice(),
            [format!("open-tunnel-view:http://{bound}/")]
        );
        assert!(open_reverse_tunnel_view_impl(&page.main, &page.state, "tun-2").is_err());

        // Another devserver's page sees none of them.
        let (other, _other_devserver) = mock_devserver().await;
        page.state.devservers.set("ds:2".into(), direct(other));
        page.main
            .navigate(format!("http://{other}/notes/").parse().unwrap())
            .unwrap();
        assert_eq!(
            list_reverse_tunnels_impl(&page.main, &page.state).unwrap(),
            vec![]
        );
        assert_eq!(
            open_reverse_tunnel_view_impl(&page.main, &page.state, "tun-1").unwrap_err(),
            "that tunnel is not open"
        );
        assert_eq!(page.platform.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_gateway_tunnel_dials_the_proxy_origin_with_the_session() {
        let origin = "https://owner--box.p1.proxy.example".to_string();
        let gw = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf");
        let conn = DevserverConn {
            host: "owner--box.p1.proxy.example".into(),
            port: 443,
            https: false,
            token: "devserver-bearer".into(),
            name: "box".into(),
            gateway: Some(Box::new(gw)),
        };
        let cfg = client_config(
            &conn,
            &payload("tun-1", "127.0.0.1"),
            spec_from_payload(&payload("tun-1", "127.0.0.1")).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(cfg.base_ws_url, "wss://owner--box.p1.proxy.example/");
        assert_eq!(
            cfg.bearer, None,
            "the devserver bearer never leaves the phone"
        );
        assert!(cfg.cookie.is_some());
        assert_eq!(cfg.origin.as_deref(), Some(origin.as_str()));
        assert!(cfg.connector.is_some());
        assert!(cfg.transport.is_some());
    }

    #[tokio::test]
    async fn a_direct_tunnel_dials_the_devservers_address_with_its_bearer() {
        let mut conn = direct("127.0.0.1:8787".parse().unwrap());
        let p = payload("tun-1", "127.0.0.1");
        let cfg = client_config(&conn, &p, spec_from_payload(&p).unwrap())
            .await
            .unwrap();
        assert_eq!(cfg.base_ws_url, "ws://127.0.0.1:8787");
        assert_eq!(cfg.bearer.as_deref(), Some("tok"));
        assert!(cfg.cookie.is_none() && cfg.origin.is_none());
        assert!(cfg.connector.is_none(), "a ws:// origin runs no TLS");

        conn.https = true;
        conn.port = 443;
        conn.host = "box.example".into();
        let cfg = client_config(&conn, &p, spec_from_payload(&p).unwrap())
            .await
            .unwrap();
        assert_eq!(cfg.base_ws_url, "wss://box.example");
        assert!(
            cfg.connector.is_some(),
            "a wss:// origin runs the app's TLS"
        );
    }
}
