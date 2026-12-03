//! Connected-devserver window feed (`/api/library/windows/watch`) for mobile.
//!
//! Streams window and tmux updates from a connected gateway devserver and
//! measures round-trip reply times and missed pings through
//! [`ConnectionReading`](crate::connection_health::ConnectionReading), feeding
//! the launcher's connection face and link health sparkline.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::connection_health::{Clock, ConnectionReading, ProbePace, SystemClock};
use crate::devserver::{ConnectionRows, DevserverConn};
use crate::state::DevserverWindowSnapshot;
use crate::AppState;

type GatewayWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const FEED_PING_INTERVAL: Duration = Duration::from_secs(30);
const FEED_MAX_MISSED: u32 = 2;
const FEED_UNREACHABLE_AFTER: u32 = 2;
const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WARN_EVERY: Duration = Duration::from_secs(5 * 60);
const FEED_PING_FRAME: &str = r#"{"type":"ping"}"#;

fn next_reconnect_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(RECONNECT_BACKOFF_MAX)
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum FeedServerFrame {
    Pong,
}

fn is_feed_pong(text: &str) -> bool {
    text.len() <= 64
        && matches!(
            serde_json::from_str::<FeedServerFrame>(text),
            Ok(FeedServerFrame::Pong)
        )
}

#[derive(serde::Deserialize)]
struct WindowFeedFrame {
    windows: Vec<serde_json::Value>,
    #[serde(default)]
    tmux_connections: Vec<chan_server::TmuxConnectionRecord>,
}

fn decode_window_frame(
    devserver_id: &str,
    text: &str,
    seen: &mut ConnectionRows,
) -> Option<(
    Vec<chan_server::WindowRecord>,
    Vec<chan_server::TmuxConnectionRecord>,
)> {
    match serde_json::from_str::<WindowFeedFrame>(text) {
        Ok(frame) => Some((
            crate::devserver::decode_window_rows(devserver_id, "watch frame", frame.windows, seen),
            frame.tmux_connections,
        )),
        Err(error) => {
            tracing::warn!(
                devserver = %devserver_id,
                %error,
                "unreadable devserver window frame is skipped; the view keeps its last snapshot"
            );
            None
        }
    }
}

fn gateway_ws_origin(conn: &DevserverConn) -> Result<&str, String> {
    conn.gateway
        .as_ref()
        .map(|gateway| gateway.proxy_origin.as_str())
        .ok_or_else(|| "not a gateway connection".to_string())
}

async fn gateway_ws_request(
    conn: &DevserverConn,
    path: &str,
) -> Result<
    (
        tokio_tungstenite::tungstenite::handshake::client::Request,
        String,
    ),
    String,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = crate::devserver::gateway_ws_url(conn, path)?;
    let mut request = url
        .into_client_request()
        .map_err(|e| format!("bad gateway watch url: {e}"))?;
    let cookie_header = crate::devserver::gateway_cookie_header(conn).await?;
    request.headers_mut().insert(
        "Cookie",
        cookie_header
            .clone()
            .parse()
            .map_err(|e| format!("bad gateway cookie header: {e}"))?,
    );
    request.headers_mut().insert(
        "Origin",
        gateway_ws_origin(conn)?
            .parse()
            .map_err(|e| format!("bad gateway origin header: {e}"))?,
    );
    Ok((request, cookie_header))
}

fn ws_http_status(e: &tokio_tungstenite::tungstenite::Error) -> Option<u16> {
    match e {
        tokio_tungstenite::tungstenite::Error::Http(resp) => Some(resp.status().as_u16()),
        _ => None,
    }
}

async fn ws_connect(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<GatewayWs, tokio_tungstenite::tungstenite::Error> {
    tokio::time::timeout(CONNECT_TIMEOUT, ws_connect_inner(request))
        .await
        .map_err(|_| {
            tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "devserver window feed connection timed out",
            ))
        })?
}

async fn ws_connect_inner(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<GatewayWs, tokio_tungstenite::tungstenite::Error> {
    let connector = crate::devserver::ws_connector()
        .map_err(|e| tokio_tungstenite::tungstenite::Error::Io(std::io::Error::other(e)))?;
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
    let route = crate::wireguard::ws_route(request.uri(), override_proxy.as_ref())
        .map_err(|e| tokio_tungstenite::tungstenite::Error::Io(std::io::Error::other(e)))?;
    match route {
        None => {
            tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
                .await
                .map(|(ws, _)| ws)
        }
        Some(route) => {
            let stream = crate::wireguard::connect_through(route.proxy, &route.host, route.port)
                .await
                .map_err(tokio_tungstenite::tungstenite::Error::Io)?;
            tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(connector))
                .await
                .map(|(ws, _)| ws)
        }
    }
}

async fn connect_gateway_ws(conn: &DevserverConn, path: &str) -> Result<GatewayWs, String> {
    let (request, cookie_header) = gateway_ws_request(conn, path).await?;
    match ws_connect(request).await {
        Ok(ws) => Ok(ws),
        Err(e) if ws_http_status(&e) == Some(401) => {
            crate::devserver::refresh_gateway_session_if_current(conn, &cookie_header).await?;
            let (request, _) = gateway_ws_request(conn, path).await?;
            ws_connect(request)
                .await
                .map_err(|e| format!("connect gateway watch after refresh: {e}"))
        }
        Err(e) if ws_http_status(&e) == Some(404) => {
            // A gateway proxy rejects an expired gate cookie with 404 across
            // `/api/library/*`, while a stub server without `/watch` still
            // answers `/api/library/windows` with the current cookie. Probe
            // windows so only an expired cookie re-mints a session and
            // `/api/library/workspaces` poll counters stay untouched.
            crate::devserver::fetch_library_windows("", conn).await?;
            if crate::devserver::cached_gateway_cookie_header(conn).as_deref()
                != Some(cookie_header.as_str())
            {
                let (request, _) = gateway_ws_request(conn, path).await?;
                ws_connect(request)
                    .await
                    .map_err(|e| format!("connect gateway watch after refresh: {e}"))
            } else {
                Err(format!("connect gateway watch: {e}"))
            }
        }
        Err(e) => Err(format!("connect gateway watch: {e}")),
    }
}

struct FeedProbe<'a> {
    snapshot: &'a Mutex<DevserverWindowSnapshot>,
    clock: &'a dyn Clock,
    pace: watch::Receiver<ProbePace>,
    pace_closed: bool,
    on_face: &'a mut (dyn FnMut() + Send),
    last_ping: tokio::time::Instant,
    focused: bool,
    nudges: u64,
    tick_at: Option<tokio::time::Instant>,
}

impl<'a> FeedProbe<'a> {
    fn new(
        snapshot: &'a Mutex<DevserverWindowSnapshot>,
        clock: &'a dyn Clock,
        pace: watch::Receiver<ProbePace>,
        on_face: &'a mut (dyn FnMut() + Send),
    ) -> Self {
        Self {
            snapshot,
            clock,
            pace,
            pace_closed: false,
            on_face,
            last_ping: tokio::time::Instant::now(),
            focused: false,
            nudges: 0,
            tick_at: None,
        }
    }

    fn record(
        &mut self,
        event: impl FnOnce(&mut ConnectionReading, crate::connection_health::Stamp) -> bool,
    ) {
        let (changed, waits) = {
            let mut snapshot = self.snapshot.lock().unwrap();
            let now = self.clock.now();
            let changed = event(&mut snapshot.health, now);
            (changed, snapshot.health.waits())
        };
        self.tick_at = match (waits, self.tick_at) {
            (false, _) => None,
            (true, None) => Some(tokio::time::Instant::now() + crate::connection_health::WAKE_TICK),
            (true, kept) => kept,
        };
        if changed {
            (self.on_face)();
        }
    }

    fn opened(&mut self) {
        self.snapshot.lock().unwrap().feed_open = true;
        self.record(ConnectionReading::opened);
        let pace = *self.pace.borrow_and_update();
        self.focused = pace.focused;
        self.nudges = pace.nudges;
    }

    async fn ping<S>(&mut self, ws: &mut S)
    where
        S: futures::Sink<
                tokio_tungstenite::tungstenite::Message,
                Error = tokio_tungstenite::tungstenite::Error,
            > + Unpin,
    {
        use futures::SinkExt;
        self.record(ConnectionReading::ping_sent);
        self.last_ping = tokio::time::Instant::now();
        if let Err(error) = ws
            .send(tokio_tungstenite::tungstenite::Message::text(
                FEED_PING_FRAME,
            ))
            .await
        {
            tracing::debug!(%error, "devserver window feed ping not sent");
        }
    }

    fn pong(&mut self) {
        self.record(ConnectionReading::pong);
    }

    fn set_arrived(&mut self) {
        self.record(ConnectionReading::set_arrived);
    }

    fn tick(&mut self) {
        self.tick_at = None;
        self.record(ConnectionReading::tick);
    }

    fn lost(&mut self) {
        self.snapshot.lock().unwrap().feed_open = false;
        self.record(ConnectionReading::lost);
    }

    fn answered(&self) -> bool {
        self.snapshot.lock().unwrap().health.socket_answered()
    }

    fn next_ping(&self) -> Option<tokio::time::Instant> {
        self.answered()
            .then(|| self.last_ping + crate::connection_health::cadence(self.focused))
    }

    fn paced(&mut self, pace: ProbePace) -> bool {
        self.focused = pace.focused;
        let nudged = pace.nudges != self.nudges;
        self.nudges = pace.nudges;
        nudged && self.answered()
    }
}

async fn pace_change(probe: &mut FeedProbe<'_>) -> Option<ProbePace> {
    if probe.pace_closed {
        std::future::pending().await
    } else {
        match probe.pace.changed().await {
            Ok(()) => Some(*probe.pace.borrow_and_update()),
            Err(_) => None,
        }
    }
}

async fn sleep_until_some(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn feed_pump<S>(
    ws: &mut S,
    ping_interval: Duration,
    max_missed: u32,
    probe: &mut FeedProbe<'_>,
    mut on_text: impl FnMut(&str),
) -> Result<(), String>
where
    S: futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + futures::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + Unpin,
{
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    probe.opened();
    probe.ping(ws).await;
    let result = async {
        let mut missed = 0u32;
        let mut idle_at = tokio::time::Instant::now() + ping_interval;
        loop {
            let ping_at = probe.next_ping();
            let tick_at = probe.tick_at;
            tokio::select! {
                message = ws.next() => {
                    let Some(message) = message else { break };
                    let message = message.map_err(|e| format!("watch stream: {e}"))?;
                    if let Message::Text(text) = &message {
                        if is_feed_pong(text) {
                            probe.pong();
                            continue;
                        }
                        probe.set_arrived();
                    }
                    missed = 0;
                    idle_at = tokio::time::Instant::now() + ping_interval;
                    match message {
                        Message::Text(text) => on_text(&text),
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                () = tokio::time::sleep_until(idle_at) => {
                    missed += 1;
                    if missed > max_missed {
                        return Err("feed idle: no frame or pong within deadline".to_string());
                    }
                    ws.send(Message::Ping(Vec::new().into()))
                        .await
                        .map_err(|e| format!("feed keepalive ping: {e}"))?;
                    idle_at = tokio::time::Instant::now() + ping_interval;
                }
                () = sleep_until_some(ping_at) => {
                    probe.ping(ws).await;
                }
                () = sleep_until_some(tick_at) => {
                    probe.tick();
                }
                pace = pace_change(probe) => {
                    match pace {
                        Some(pace) => {
                            if probe.paced(pace) {
                                probe.ping(ws).await;
                            }
                        }
                        None => probe.pace_closed = true,
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    probe.lost();
    result
}

async fn stream_window_feed(
    id: &str,
    conn: &DevserverConn,
    snapshot: &Mutex<DevserverWindowSnapshot>,
    state: &Arc<AppState>,
    saw_frame: &AtomicBool,
) -> Result<(), String> {
    let mut ws = connect_gateway_ws(conn, "/api/library/windows/watch").await?;
    let mut rows = ConnectionRows::default();
    let mut announce_face = || {
        if let Some(embedded) = state.embedded() {
            embedded.signal_library_change();
        }
    };
    let mut probe = FeedProbe::new(
        snapshot,
        &SystemClock,
        state.devserver_feed.probe_pace(),
        &mut announce_face,
    );
    feed_pump(
        &mut ws,
        FEED_PING_INTERVAL,
        FEED_MAX_MISSED,
        &mut probe,
        |text| {
            let mut changed = false;
            if !saw_frame.swap(true, Ordering::Relaxed)
                && state.devserver_feed.set_unreachable(id, false)
            {
                changed = true;
            }
            if let Some((windows, tmux_connections)) = decode_window_frame(id, text, &mut rows) {
                if let Some(lib_id) = windows
                    .first()
                    .map(|w| w.library_id.clone())
                    .filter(|lib_id| !lib_id.is_empty())
                    .or_else(|| {
                        tmux_connections
                            .first()
                            .map(|t| t.library_id.clone())
                            .filter(|lib_id| !lib_id.is_empty())
                    })
                {
                    state.devserver_feed.seed_library_id(id.to_string(), lib_id);
                }
                let mut snap = snapshot.lock().unwrap();
                if snap.windows != windows {
                    snap.windows = windows;
                    changed = true;
                }
                if snap.tmux_connections != tmux_connections {
                    snap.tmux_connections = tmux_connections;
                    changed = true;
                }
            }
            if changed {
                if let Some(embedded) = state.embedded() {
                    embedded.signal_library_change();
                }
            }
        },
    )
    .await
}

/// Spawn the `/api/library/windows/watch` WebSocket stream + link health probe
/// for a connected rostered devserver. Stops when `cancel` fires or when `id`
/// is no longer registered with `conn`, and parks while mobile background
/// suspension holds.
pub(crate) fn spawn_rostered_devserver_feed(
    state: Arc<AppState>,
    id: String,
    conn: DevserverConn,
    snapshot: Arc<Mutex<DevserverWindowSnapshot>>,
    cancel: CancellationToken,
) {
    #[cfg(test)]
    let test_scope = crate::devserver::capture_test_wireguard_scope();
    let task = async move {
        let mut last_warn: Option<std::time::Instant> = None;
        let mut ever_saw_frame = false;
        let mut dead_rounds = 0u32;
        let mut reconnect_backoff = RECONNECT_BACKOFF;
        let mut resync = std::pin::pin!(state.devserver_poll_resync.notified());
        resync.as_mut().enable();
        loop {
            if cancel.is_cancelled() || !state.devservers.is_same_conn(&id, &conn) {
                return;
            }
            if crate::is_rostered_devserver_poll_suspended(&state) {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = &mut resync => {}
                }
                resync.set(state.devserver_poll_resync.notified());
                resync.as_mut().enable();
                continue;
            }
            let suspend_gen = crate::rostered_devserver_poll_suspend_generation(&state);
            #[cfg(test)]
            state
                .feed_connect_starts
                .lock()
                .unwrap()
                .push(tokio::time::Instant::now());
            let saw_frame = AtomicBool::new(false);
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                r = stream_window_feed(&id, &conn, &snapshot, &state, &saw_frame) => r,
            };
            #[cfg(test)]
            state
                .feed_connect_ends
                .lock()
                .unwrap()
                .push(tokio::time::Instant::now());
            if cancel.is_cancelled() || !state.devservers.is_same_conn(&id, &conn) {
                return;
            }
            if crate::is_rostered_devserver_poll_suspended(&state)
                || crate::rostered_devserver_poll_suspend_generation(&state) != suspend_gen
            {
                continue;
            }
            let received_frame = saw_frame.load(Ordering::Relaxed);
            if received_frame {
                ever_saw_frame = true;
                dead_rounds = 0;
                reconnect_backoff = RECONNECT_BACKOFF;
            } else if ever_saw_frame {
                dead_rounds = dead_rounds.saturating_add(1);
                if dead_rounds >= FEED_UNREACHABLE_AFTER
                    && state.devservers.is_connected(&id)
                    && state.devserver_feed.set_unreachable(&id, true)
                {
                    if let Some(embedded) = state.embedded() {
                        embedded.signal_library_change();
                    }
                }
            }
            if let Err(e) = result {
                if ever_saw_frame && last_warn.is_none_or(|t| t.elapsed() >= WARN_EVERY) {
                    last_warn = Some(std::time::Instant::now());
                    tracing::warn!(
                        host = %conn.host,
                        error = %e,
                        "devserver window feed disconnected; reconnecting",
                    );
                } else {
                    tracing::debug!(
                        host = %conn.host,
                        error = %e,
                        "devserver window feed disconnected; reconnecting",
                    );
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = &mut resync => {
                    resync.set(state.devserver_poll_resync.notified());
                    resync.as_mut().enable();
                }
                _ = tokio::time::sleep(reconnect_backoff) => {
                    if !received_frame {
                        reconnect_backoff = next_reconnect_backoff(reconnect_backoff);
                    }
                }
            }
        }
    };
    #[cfg(test)]
    if let Some(scope) = test_scope {
        tauri::async_runtime::spawn(scope.run(task));
        return;
    }
    #[cfg(test)]
    {
        tokio::spawn(task);
    }
    #[cfg(not(test))]
    tauri::async_runtime::spawn(task);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection_health::ProbePacer;

    /// The first `n` reconnect delays: from the end of each attempt to the
    /// start of the next. An attempt's own length stays out of it, since the
    /// paused clock moves on to the test's polling timer whenever the
    /// runtime waits on real I/O, and a loaded machine makes that wait longer.
    fn reconnect_gaps(state: &AppState, n: usize) -> Vec<Duration> {
        let starts = state.feed_connect_starts.lock().unwrap();
        let ends = state.feed_connect_ends.lock().unwrap();
        (0..n).map(|i| starts[i + 1] - ends[i]).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_feed_loop_uses_growing_reconnect_delays() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let origin = format!("http://127.0.0.1:{port}");
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let gateway = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat-feed".into(),
        );
        gateway.seed_fresh_session_for_test("csrf-feed");
        let conn = DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port,
            token: String::new(),
            name: "offline".into(),
            gateway: Some(Box::new(gateway)),
        };
        let id = "gw:offline".to_string();
        state.devservers.set(id.clone(), conn.clone());
        let cancel = CancellationToken::new();
        spawn_rostered_devserver_feed(
            Arc::clone(&state),
            id,
            conn,
            Arc::new(Mutex::new(DevserverWindowSnapshot::default())),
            cancel.clone(),
        );
        tokio::time::timeout(Duration::from_secs(20), async {
            while state.feed_connect_starts.lock().unwrap().len() < 4 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("three failed feed attempts");
        cancel.cancel();
        let gaps = reconnect_gaps(&state, 3);
        for (actual, expected) in gaps.into_iter().zip([
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
        ]) {
            assert!(
                actual >= expected && actual <= expected + Duration::from_millis(500),
                "retry gap {actual:?} misses {expected:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn feed_frame_resets_the_loop_reconnect_delay() {
        use futures::SinkExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let server = tokio::spawn(async move {
            // Two failed connects grow the delay before this one-frame watch
            // opens; the next reconnect must start over at the minimum.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"windows":[],"tmux_connections":[]}"#.into(),
            ))
            .await
            .unwrap();
            ws.close(None).await.unwrap();
        });
        let origin = format!("http://127.0.0.1:{port}");
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let gateway = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat-feed".into(),
        );
        gateway.seed_fresh_session_for_test("csrf-feed");
        let conn = DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port,
            token: String::new(),
            name: "one-frame".into(),
            gateway: Some(Box::new(gateway)),
        };
        let id = "gw:one-frame".to_string();
        state.devservers.set(id.clone(), conn.clone());
        let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
        state
            .devserver_feed
            .register_windows(id.clone(), Arc::clone(&snapshot));
        let cancel = CancellationToken::new();
        spawn_rostered_devserver_feed(Arc::clone(&state), id, conn, snapshot, cancel.clone());
        tokio::time::timeout(Duration::from_secs(25), async {
            while state.feed_connect_starts.lock().unwrap().len() < 5 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("two failures, a frame, and two more attempts");
        cancel.cancel();
        server.await.unwrap();
        let gaps = reconnect_gaps(&state, 4);
        for (actual, expected) in gaps.into_iter().zip([
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(2),
            Duration::from_secs(2),
        ]) {
            assert!(
                actual >= expected && actual <= expected + Duration::from_millis(500),
                "retry gap {actual:?} misses {expected:?}"
            );
        }
    }

    #[test]
    fn reconnect_backoff_grows_and_caps() {
        assert_eq!(
            next_reconnect_backoff(RECONNECT_BACKOFF),
            Duration::from_secs(4)
        );
        assert_eq!(
            next_reconnect_backoff(Duration::from_secs(16)),
            RECONNECT_BACKOFF_MAX
        );
        assert_eq!(
            next_reconnect_backoff(RECONNECT_BACKOFF_MAX),
            RECONNECT_BACKOFF_MAX
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_watch_handshake_has_its_own_deadline() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let request = format!("ws://127.0.0.1:{port}/watch")
            .into_client_request()
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(11), ws_connect(request)).await;
        assert!(matches!(
            result,
            Ok(Err(tokio_tungstenite::tungstenite::Error::Io(error)))
                if error.kind() == std::io::ErrorKind::TimedOut
        ));
        server.abort();
    }

    #[derive(Default)]
    struct FixedClock {
        base_mono: Option<std::time::Instant>,
    }

    impl Clock for FixedClock {
        fn now(&self) -> crate::connection_health::Stamp {
            let now = tokio::time::Instant::now().into_std();
            let start = self.base_mono.unwrap_or(now);
            let elapsed_ms =
                u64::try_from(now.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX);
            crate::connection_health::Stamp {
                mono: now,
                wall_ms: 1_700_000_000_000 + elapsed_ms,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn feed_pump_pairs_pings_and_pongs_into_snapshot_health() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (client_ws, server_ws) = tokio::join!(
            tokio_tungstenite::client_async("ws://localhost/watch", client_io),
            tokio_tungstenite::accept_async(server_io),
        );
        let mut client = client_ws.unwrap().0;
        let mut server = server_ws.unwrap();

        let pacer = ProbePacer::default();
        let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
        let clock = FixedClock {
            base_mono: Some(tokio::time::Instant::now().into_std()),
        };

        let server_task = tokio::spawn(async move {
            let _ = server.send(Message::Text(r#"{"windows":[]}"#.into())).await;
            for delay_ms in [25u64, 40, 55] {
                let Some(Ok(Message::Text(frame))) = server.next().await else {
                    panic!("expected ping text frame");
                };
                assert_eq!(&*frame, FEED_PING_FRAME);
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                server
                    .send(Message::Text(r#"{"type":"pong"}"#.into()))
                    .await
                    .unwrap();
            }
            let _ = server.close(None).await;
        });

        let mut faces = 0usize;
        let mut on_face = || faces += 1;
        let mut probe = FeedProbe::new(&snapshot, &clock, pacer.subscribe(), &mut on_face);
        let mut sets = 0usize;
        feed_pump(
            &mut client,
            FEED_PING_INTERVAL,
            FEED_MAX_MISSED,
            &mut probe,
            |_| sets += 1,
        )
        .await
        .unwrap();
        server_task.await.unwrap();

        assert_eq!(sets, 1, "pongs never reach the window-set decoder");
        assert!(faces >= 2, "unknown -> healthy -> reconnecting announced");
        let health = snapshot
            .lock()
            .unwrap()
            .health
            .health(clock.now())
            .expect("reading recorded");
        assert_eq!(health.face, chan_server::ConnectionFace::Reconnecting);
        assert_eq!(health.rtt_ms, Some(55));
        assert_eq!(health.samples, vec![Some(25), Some(40), Some(55)]);
    }
}
