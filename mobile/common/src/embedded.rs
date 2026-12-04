//! Embedded launcher server for the mobile app.
//!
//! This owns one loopback listener for the app process. Remote machines are
//! managed here; local workspace and terminal tenants are unavailable.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::Router;
#[cfg(test)]
use chan_server::WindowRecord;
#[cfg(test)]
use chan_server::WorkspaceLifecycleOutcome;
use chan_server::{DesktopBridge, DesktopWindowOp, WindowTitles};
#[cfg(test)]
use tokio::sync::Notify;
use tokio::sync::{mpsc, watch};

use crate::config::{
    ConfigStore, DevserverConfigRegistry, DevserverRemoveHook, GatewayConfigRegistry,
    GatewayRemoveHook,
};
use crate::devserver::DevserverConns;

/// Bound on the window-ops channel: interactive `cs window` calls are
/// low-rate, so 32 is far above any real concurrency while still capping a
/// runaway caller.
const WINDOW_OPS_CHANNEL_CAPACITY: usize = 32;
#[cfg(test)]
const LOCAL_TENANT_REFUSAL: &str = "local workspaces and terminals are unavailable on mobile";

pub struct EmbeddedServer {
    host: Arc<chan_server::WorkspaceHost>,
    /// Host-only lifecycle fixtures retain their extension runtime until
    /// `shutdown_all` drains them; phone hosts construct no tenants.
    #[cfg_attr(not(test), allow(dead_code))]
    extension_runtime: Option<chan_server::ExtensionRuntime>,
    addr: Arc<Mutex<SocketAddr>>,
    port_store: Option<Arc<Mutex<ConfigStore>>>,
    /// A failed proof poisons this origin across throttled retries.
    origin_unproved: AtomicBool,
    shutdown_tx: watch::Sender<bool>,
    router: Option<Router>,
    serve_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    restart_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    restart_pause: Arc<Mutex<Option<RestartPause>>>,
    #[cfg(test)]
    forced_probe_error: Mutex<Option<std::io::ErrorKind>>,
    #[cfg(test)]
    _test_listener_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    /// Host-only lifecycle fixtures retain a terminal tenant for testing.
    #[cfg(test)]
    terminal_url: tokio::sync::Mutex<Option<String>>,
    /// Receiver end of the `cs window <op>` bridge, parked here until Tauri
    /// `.setup()` (where the `AppHandle` exists) takes it and spawns the
    /// consumer task. `None` once taken, so a double-take can't spawn two
    /// consumers. The sender lives inside the host's [`DesktopBridge`].
    pending_window_ops: tokio::sync::Mutex<Option<mpsc::Receiver<DesktopWindowOp>>>,
    /// The launcher's rotatable bearer is shared with chan-server's route gate.
    launcher_bearer: Arc<std::sync::RwLock<String>>,
    /// Private MAC key used only to identify this loopback listener.
    listener_proof: Arc<[u8; 32]>,
    proof_addr: Arc<std::sync::RwLock<Option<SocketAddr>>>,
    #[cfg(test)]
    local_tenants_allowed: bool,
}

struct ListenerIdentity {
    launcher_bearer: Arc<std::sync::RwLock<String>>,
    listener_proof: Arc<[u8; 32]>,
    proof_addr: Arc<std::sync::RwLock<Option<SocketAddr>>>,
    port_store: Option<Arc<Mutex<ConfigStore>>>,
    #[cfg(test)]
    local_tenants_allowed: bool,
}

#[cfg(test)]
#[derive(Clone)]
struct RestartPause {
    stopped: Arc<Notify>,
    resume: Arc<Notify>,
}

/// Everything the launcher's registries and stores need from the desktop,
/// bundled so [`EmbeddedServer::start`] stays one readable argument as the
/// registry surface grows. All handles are shared with `AppState`.
pub struct RegistryDeps {
    pub config_store: Arc<Mutex<ConfigStore>>,
    pub devserver_remove_hook: Arc<OnceLock<DevserverRemoveHook>>,
    pub gateway_remove_hook: Arc<OnceLock<GatewayRemoveHook>>,
    pub gateway_manager: Arc<crate::gateway::GatewayManager>,
    pub devserver_conns: Arc<DevserverConns>,
    pub devserver_connecting: Arc<Mutex<HashSet<String>>>,
    pub devserver_feed: Arc<crate::DevserverFeed>,
    /// Runs on every change of the desktop's `server.toml` on disk, so a value
    /// the desktop owns (the terminal background opacity) reaches its windows
    /// whichever tenant or tool wrote the file.
    pub server_config_hook: chan_server::ServerConfigHook,
}

/// How many ports the launcher draws for a fresh origin before its bind
/// fails.
const LAUNCHER_PORT_DRAWS: usize = 64;

/// Bind the launcher's listener: on the saved port, when it is not excluded
/// and binds, or else on a port drawn from [`crate::config::LAUNCHER_PORTS`]
/// that is not excluded. The app draws the port rather than asking the OS
/// for one, because the OS hands out neighbouring ports on Darwin, so tries
/// in a row could all land in a block of excluded ports. An excluded port is
/// never returned: past the draws the bind fails. The flag says a saved port
/// was passed over.
fn bind_embedded_port(
    saved_port: Option<u16>,
    excluded_ports: &[u16],
) -> std::io::Result<(TcpListener, bool)> {
    bind_embedded_port_drawing(saved_port, excluded_ports, draw_launcher_port)
}

fn bind_embedded_port_drawing(
    saved_port: Option<u16>,
    excluded_ports: &[u16],
    mut draw: impl FnMut() -> std::io::Result<u16>,
) -> std::io::Result<(TcpListener, bool)> {
    let mut excluded = excluded_ports.to_vec();
    if let Some(port) = saved_port.filter(|port| *port != 0) {
        if !excluded_ports.contains(&port) {
            if let Ok(listener) =
                bind_embedded_listener(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
            {
                return Ok((listener, false));
            }
        }
        excluded.push(port);
    }
    for _ in 0..LAUNCHER_PORT_DRAWS {
        let port = draw()?;
        if excluded.contains(&port) {
            continue;
        }
        match bind_embedded_listener(SocketAddr::from((Ipv4Addr::LOCALHOST, port))) {
            Ok(listener) => return Ok((listener, saved_port.is_some())),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        format!("no launcher port it may take was free in {LAUNCHER_PORT_DRAWS} draws"),
    ))
}

fn draw_launcher_port() -> std::io::Result<u16> {
    #[cfg(test)]
    {
        if let Some(port) = test_launcher_draws().lock().unwrap().pop_front() {
            return Ok(port);
        }
    }
    crate::config::draw_port(&crate::config::LAUNCHER_PORTS)
}

#[cfg(test)]
fn test_launcher_draws() -> &'static Mutex<std::collections::VecDeque<u16>> {
    static DRAWS: OnceLock<Mutex<std::collections::VecDeque<u16>>> = OnceLock::new();
    DRAWS.get_or_init(Default::default)
}

pub(crate) fn bind_embedded_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    // std sets SO_REUSEADDR on Unix for both the initial and replacement bind.
    // An accepted keep-alive stream can retain the port after the accept
    // socket closes; both listeners must use the same bind behavior.
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[cfg(test)]
pub(crate) fn bind_test_port_with_retry(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        match bind_embedded_listener(addr) {
            Ok(listener) => return Ok(listener),
            Err(error)
                if error.kind() == std::io::ErrorKind::AddrInUse
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
fn bind_test_embedded_listener() -> TcpListener {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static ALLOCATED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    // Keep the fixture outside the usual ephemeral source-port range so a
    // test client's just-closed loopback connection cannot occupy the server
    // port during a same-origin restart. Reserve each chosen port for this
    // test process's lifetime, including its deliberate close/rebind gap.
    let first =
        (u64::from(std::process::id()) * 131 + NEXT.fetch_add(1, Ordering::Relaxed)) % 10_000;
    let mut allocated = ALLOCATED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap();
    for step in 0..10_000 {
        let port = 20_000 + ((first + step) % 10_000) as u16;
        if allocated.contains(&port) {
            continue;
        }
        match bind_embedded_listener(SocketAddr::from((Ipv4Addr::LOCALHOST, port))) {
            Ok(listener) => {
                allocated.insert(port);
                return listener;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(error) => panic!("binding test embedded listener: {error}"),
        }
    }
    panic!("no free test embedded listener port between 20000 and 29999")
}

fn new_listener_proof_key() -> Result<Arc<[u8; 32]>, String> {
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key)
        .map_err(|error| format!("generating listener proof: {error}"))?;
    Ok(Arc::new(key))
}

impl EmbeddedServer {
    pub async fn start(deps: RegistryDeps) -> Result<Self, String> {
        let RegistryDeps {
            config_store,
            devserver_remove_hook,
            gateway_remove_hook,
            gateway_manager,
            devserver_conns,
            devserver_connecting,
            devserver_feed,
            server_config_hook,
        } = deps;
        let port_store = Arc::clone(&config_store);
        let (saved_port, retired_ports) = match config_store.lock().unwrap().get() {
            Ok(cfg) => (
                cfg.embedded_port.filter(|port| *port != 0),
                cfg.launcher_excluded_ports(),
            ),
            // Starting matters more than the exclusions here. With none, the
            // draw may land on a port a tunnel held; the next start that
            // reads them passes over a saved port a tunnel held.
            Err(e) => {
                tracing::warn!(error = %e, "reading saved embedded port failed");
                (None, Vec::new())
            }
        };
        let library = chan_workspace::Library::open()
            .map_err(|e| format!("opening chan workspace registry for embedded server: {e}"))?;
        // Install the desktop bridge: a window-ops channel (the consumer
        // is spawned in Tauri `.setup()` once the AppHandle exists) plus a
        // shared title map every tenant reads and the desktop writes as it
        // builds/destroys webviews.
        let (window_ops_tx, window_ops_rx) = mpsc::channel(WINDOW_OPS_CHANNEL_CAPACITY);
        let bridge = DesktopBridge {
            window_ops: Some(window_ops_tx),
            window_titles: Arc::new(WindowTitles::new()),
        };
        let host = Arc::new(
            chan_server::WorkspaceHost::with_desktop_bridge(
                library,
                bridge,
                chan_server::phone_route_builder_with_config_hook(server_config_hook),
            )
            .without_tunnels(),
        );
        // Register the host's self-handle so its per-tenant control sockets can
        // reach it for teardown -- otherwise the desktop's tenants report
        // `UnserveMode::Unsupported` and `chan close` fails. Parity with the
        // devserver path's `host.install_self()`.
        host.install_self();
        // Persisted local rows remain on disk but do not become phone tenants.
        // Every launcher store below is installed over the one shared desktop
        // `ConfigStore`, so the launcher's `/api/library/*` CRUD and the
        // desktop's own reads agree: devservers, gateways, the local pane
        // colour and the launcher theme. The embedded loopback port is read
        // from and saved to this store separately; origin-keyed local storage
        // survives a restart only when that saved port binds again.
        // The headless devserver and plain
        // `chan serve` install no devserver or gateway registry (empty list,
        // 404 mutation).
        host.install_devserver_registry(Arc::new(DevserverConfigRegistry::new(
            Arc::clone(&config_store),
            devserver_remove_hook,
            devserver_conns,
            devserver_connecting,
            devserver_feed,
            Arc::clone(&gateway_manager),
        )));
        host.install_gateway_registry(Arc::new(GatewayConfigRegistry::new(
            Arc::clone(&config_store),
            gateway_remove_hook,
            gateway_manager,
        )));
        host.install_local_color_store(Arc::new(crate::config::LocalColorConfig::new(Arc::clone(
            &config_store,
        ))));
        host.install_local_theme_store(Arc::new(crate::config::LocalThemeConfig::new(
            config_store,
        )));
        // Install the launcher SPA as the loopback's root fallback so the
        // phone launcher loads the same web-launcher served at `/` on every
        // surface -- parity with the devserver's `build_devserver_app`. Without
        // it the root `/` 404s (`host_dispatch` only matches tenant prefixes).
        //
        // The loopback serves remote management and refuses local tenants.
        // The bearer guards launcher calls; the address cell is filled after bind.
        let launcher_bearer = Arc::new(std::sync::RwLock::new(uuid::Uuid::new_v4().to_string()));
        let listener_proof = new_listener_proof_key()?;
        let addr_cell: Arc<OnceLock<SocketAddr>> = Arc::new(OnceLock::new());
        let proof_addr = Arc::new(std::sync::RwLock::new(None));
        // The bearer parameter is a shared cell so recovery can invalidate
        // a launcher page's old credential before loading it again.
        chan_server::install_phone_launcher_root_fallback(
            &host,
            Some(Arc::clone(&launcher_bearer)),
            addr_cell.clone(),
            Arc::clone(&listener_proof),
            Arc::clone(&proof_addr),
        );
        let (listener, fell_back) = bind_embedded_port(saved_port, &retired_ports)
            .map_err(|e| format!("binding embedded chan server: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("setting embedded listener nonblocking: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("reading embedded listener addr: {e}"))?;
        if fell_back {
            if let Some(saved) = saved_port {
                port_store
                    .lock()
                    .unwrap()
                    .retire_embedded_port(saved)
                    .map_err(|error| format!("retiring unavailable launcher port: {error}"))?;
            }
            tracing::warn!(
                saved_port = ?saved_port,
                actual_port = addr.port(),
                "saved embedded port unavailable; using a fresh launcher origin"
            );
        } else if saved_port.is_none() && !retired_ports.contains(&addr.port()) {
            if let Err(e) = port_store
                .lock()
                .unwrap()
                .save_embedded_port_if_absent(addr.port())
            {
                tracing::warn!(error = %e, "saving embedded port failed");
            }
        }
        let _ = addr_cell.set(addr);
        *proof_addr.write().unwrap() = Some(addr);
        let listener = tokio::net::TcpListener::from_std(listener)
            .map_err(|e| format!("adopting embedded listener: {e}"))?;
        let (shutdown_tx, _) = watch::channel(false);
        let router = chan_server::metrics::with_metrics(own_origin_only(
            Arc::clone(&host).router(),
            Arc::clone(&proof_addr),
        ));
        let serve_task = spawn_server(listener, router.clone(), shutdown_tx.subscribe());
        Ok(Self::assemble(
            host,
            None,
            addr,
            shutdown_tx,
            Some((router, serve_task)),
            Some(window_ops_rx),
            ListenerIdentity {
                launcher_bearer,
                listener_proof,
                proof_addr,
                port_store: Some(port_store),
                #[cfg(test)]
                local_tenants_allowed: false,
            },
        ))
    }

    /// Assemble the server around a built host and start the lifecycle work
    /// every embedded server owns however it was constructed.
    ///
    /// The root health probe starts here rather than in each constructor
    /// because serving the launcher routes means owning their root health:
    /// nothing in the request path re-checks a mounted root while the user is
    /// idle, so a construction path that skipped the probe would report a gone
    /// or replaced workspace as `running` until a redundant add or on, and one
    /// degraded by a transient outage would stay degraded with minting refused.
    /// A single owner is also what keeps that true, since a second construction
    /// path is exactly where the probe would be forgotten. It stops when the
    /// server is dropped: `Drop` sends on `shutdown_tx` and the probe returns
    /// on that signal.
    fn assemble(
        host: Arc<chan_server::WorkspaceHost>,
        extension_runtime: Option<chan_server::ExtensionRuntime>,
        addr: SocketAddr,
        shutdown_tx: watch::Sender<bool>,
        serving: Option<(Router, tokio::task::JoinHandle<()>)>,
        pending_window_ops: Option<mpsc::Receiver<DesktopWindowOp>>,
        identity: ListenerIdentity,
    ) -> Self {
        let ListenerIdentity {
            launcher_bearer,
            listener_proof,
            proof_addr,
            port_store,
            #[cfg(test)]
            local_tenants_allowed,
        } = identity;
        let _root_health =
            chan_server::spawn_root_health_probe(host.clone(), shutdown_tx.subscribe());
        let (router, serve_task) = match serving {
            Some((router, task)) => (Some(router), Some(task)),
            None => (None, None),
        };
        Self {
            host,
            extension_runtime,
            addr: Arc::new(Mutex::new(addr)),
            port_store,
            origin_unproved: AtomicBool::new(false),
            shutdown_tx,
            router,
            serve_task: Arc::new(Mutex::new(serve_task)),
            restart_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            restart_pause: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            forced_probe_error: Mutex::new(None),
            #[cfg(test)]
            _test_listener_guard: None,
            #[cfg(test)]
            terminal_url: tokio::sync::Mutex::new(None),
            pending_window_ops: tokio::sync::Mutex::new(pending_window_ops),
            launcher_bearer,
            listener_proof,
            proof_addr,
            #[cfg(test)]
            local_tenants_allowed,
        }
    }

    /// A host-only server for tests: a real `WorkspaceHost` over `library`,
    /// with no loopback listener, no registries and no root fallback. Enough to
    /// mount and unmount real tenants, which is what the serve-lifecycle tests
    /// drive; anything that needs the HTTP surface is out of its reach.
    #[cfg(test)]
    pub async fn for_tests(library: chan_workspace::Library) -> Self {
        let host = Arc::new(chan_server::WorkspaceHost::new(
            library,
            chan_server::route_builder(),
        ));
        host.install_self();
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        // Through the same assembly the real constructor uses, so a test
        // observes the production wiring instead of a copy made for it.
        Self::assemble(
            host,
            Some(chan_server::ExtensionRuntime::start().await),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            shutdown_tx,
            None,
            None,
            ListenerIdentity {
                launcher_bearer: Arc::new(std::sync::RwLock::new(String::new())),
                listener_proof: new_listener_proof_key().unwrap(),
                proof_addr: Arc::new(std::sync::RwLock::new(None)),
                port_store: None,
                local_tenants_allowed: true,
            },
        )
    }

    #[cfg(test)]
    pub async fn for_tests_listening(library: chan_workspace::Library) -> Self {
        let host = Arc::new(chan_server::WorkspaceHost::new(
            library,
            chan_server::phone_route_builder(),
        ));
        host.install_self();
        let launcher_bearer = Arc::new(std::sync::RwLock::new(uuid::Uuid::new_v4().to_string()));
        let listener_proof = new_listener_proof_key().unwrap();
        let addr_cell: Arc<OnceLock<SocketAddr>> = Arc::new(OnceLock::new());
        let proof_addr = Arc::new(std::sync::RwLock::new(None));
        chan_server::install_phone_launcher_root_fallback(
            &host,
            Some(Arc::clone(&launcher_bearer)),
            addr_cell.clone(),
            Arc::clone(&listener_proof),
            Arc::clone(&proof_addr),
        );
        let listener = tokio::net::TcpListener::from_std(bind_test_embedded_listener())
            .expect("adopt test embedded listener");
        let addr = listener.local_addr().expect("read test embedded addr");
        let _ = addr_cell.set(addr);
        *proof_addr.write().unwrap() = Some(addr);
        let (shutdown_tx, _) = watch::channel(false);
        let router = chan_server::metrics::with_metrics(own_origin_only(
            Arc::clone(&host).router(),
            Arc::clone(&proof_addr),
        ));
        let serve_task = spawn_server(listener, router.clone(), shutdown_tx.subscribe());
        Self::assemble(
            host,
            None,
            addr,
            shutdown_tx,
            Some((router, serve_task)),
            None,
            ListenerIdentity {
                launcher_bearer,
                listener_proof,
                proof_addr,
                port_store: None,
                local_tenants_allowed: false,
            },
        )
    }

    #[cfg(test)]
    async fn for_tests_listening_serial(library: chan_workspace::Library) -> Self {
        static LOCK: OnceLock<Arc<tokio::sync::Mutex<()>>> = OnceLock::new();
        let lock = LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())));
        let guard = Arc::clone(lock).lock_owned().await;
        let mut server = Self::for_tests_listening(library).await;
        server._test_listener_guard = Some(guard);
        server
    }

    /// Install a workspace overlay at `store`, which
    /// [`for_tests`](Self::for_tests) leaves out, so a test can observe the
    /// on-set snapshot the desktop writes there.
    #[cfg(test)]
    pub fn install_workspace_overlay_for_tests(&self, store: std::path::PathBuf) {
        self.host
            .install_workspace_overlay(Arc::new(chan_server::WorkspaceOverlay::open(store)));
    }

    /// Install the local window registry, which [`for_tests`](Self::for_tests)
    /// leaves out, at its production store under the chan home. That store is
    /// `CHAN_HOME`'s, and the user's `~/.chan/windows.json` when none is set,
    /// so only a test running under [`in_own_chan_home`] may install it.
    #[cfg(test)]
    pub fn install_local_window_registry_for_tests(&self) {
        assert!(
            std::env::var_os("CHAN_HOME").is_some(),
            "a test that installs the local window registry runs in its own chan home"
        );
        chan_server::install_local_window_registry(&self.host);
    }

    /// Every workspace window record in the local registry, as its window id
    /// and the path it stores, the ones the live feed hides included, so a
    /// test sees what a mint stored whether or not the feed shows it.
    #[cfg(test)]
    pub fn workspace_window_paths_for_tests(&self) -> Vec<(String, String)> {
        self.host
            .window_registry()
            .map(|registry| {
                registry
                    .snapshot()
                    .into_iter()
                    .filter(|row| row.kind == chan_server::WindowKind::Workspace)
                    .filter_map(|row| Some((row.window_id, row.workspace_path?)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The per-launch launcher bearer. The app bakes it into the URL the
    /// launcher webview loads as `?t=`, so the loopback `/api/library/*`
    /// surface accepts the launcher's calls.
    pub fn launcher_token(&self) -> String {
        self.launcher_bearer.read().unwrap().clone()
    }

    pub(crate) fn rotate_launcher_bearer(&self) {
        *self.launcher_bearer.write().unwrap() = uuid::Uuid::new_v4().to_string();
    }

    #[cfg(test)]
    pub(crate) fn fail_next_probe_for_test(&self, kind: std::io::ErrorKind) {
        *self.forced_probe_error.lock().unwrap() = Some(kind);
    }

    /// Prove that the address currently answers under this process's key and
    /// on this TCP connection. A relay has different endpoint tuples.
    pub(crate) async fn probe_listener(&self) -> std::io::Result<bool> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _probe_owner = self.restart_lock.try_lock().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "embedded listener restart or proof is in progress",
            )
        })?;
        #[cfg(test)]
        if let Some(kind) = self.forced_probe_error.lock().unwrap().take() {
            return Err(std::io::Error::new(kind, "injected listener probe error"));
        }
        let mut nonce = [0u8; 32];
        getrandom::getrandom(&mut nonce).map_err(std::io::Error::other)?;
        let addr = self.addr();
        tokio::time::timeout(std::time::Duration::from_millis(500), async {
            let mut socket = tokio::net::TcpStream::connect(addr).await?;
            let client_addr = socket.local_addr()?;
            let server_addr = socket.peer_addr()?;
            let request = format!(
                "POST /_chan/mobile/listener-proof HTTP/1.1\r\nHost: {}\r\nContent-Length: 32\r\nConnection: close\r\n\r\n",
                addr
            );
            socket.write_all(request.as_bytes()).await?;
            socket.write_all(&nonce).await?;
            let mut response = [0u8; 2048];
            let mut used = 0;
            let body_at = loop {
                if let Some(end) = response[..used].windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break end + 4;
                }
                if used == response.len() {
                    return Ok(false);
                }
                let read = socket.read(&mut response[used..]).await?;
                if read == 0 {
                    return Ok(false);
                }
                used += read;
            };
            if !response.starts_with(b"HTTP/1.1 200 ") {
                return Ok(false);
            }
            if body_at + 32 > response.len() {
                return Ok(false);
            }
            while used < body_at + 32 {
                let read = socket.read(&mut response[used..]).await?;
                if read == 0 {
                    return Ok(false);
                }
                used += read;
            }
            use subtle::ConstantTimeEq;
            let expected = chan_server::launcher_listener_proof_mac(
                &self.listener_proof,
                &nonce,
                client_addr,
                server_addr,
            );
            Ok(bool::from(expected.ct_eq(&response[body_at..body_at + 32])))
        })
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "embedded listener probe timed out"))?
    }

    /// Take the `cs window <op>` receiver exactly once (in Tauri
    /// `.setup()`). Returns `None` on a second call so a re-entrant setup
    /// can't spawn two consumer tasks.
    pub fn take_window_ops_rx(&self) -> Option<mpsc::Receiver<DesktopWindowOp>> {
        self.pending_window_ops
            .try_lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    /// Mount the registered workspace at `key` and answer its launch URL.
    #[cfg(test)]
    pub async fn open_workspace(&self, key: &str) -> Result<String, String> {
        if !self.local_tenants_allowed {
            return Err(LOCAL_TENANT_REFUSAL.into());
        }
        tokio::time::timeout(
            chan_server::WORKSPACE_MOUNT_TIMEOUT,
            self.open_workspace_attempts(key),
        )
        .await
        .unwrap_or_else(|_| Err(chan_server::mount_timed_out(Path::new(key))))
    }

    /// [`open_workspace`](Self::open_workspace)'s attempts, unbounded.
    #[cfg(test)]
    async fn open_workspace_attempts(&self, key: &str) -> Result<String, String> {
        use chan_workspace::ChanError;
        const MAX_ATTEMPTS: usize = 8;
        const BACKOFF: std::time::Duration = std::time::Duration::from_millis(150);
        let prefix = prefix_for_key(key);
        for attempt in 1..=MAX_ATTEMPTS {
            match self
                .host
                .open_or_get_registered_workspace(
                    Path::new(key),
                    serve_config(self.addr(), &prefix),
                )
                .await
            {
                Ok(hosted) => return Ok(hosted.handle.launch_url()),
                Err(e @ chan_server::Error::Core(ChanError::WorkspaceLocked)) => {
                    if attempt == MAX_ATTEMPTS {
                        return Err(map_open_error(key, e));
                    }
                    tokio::time::sleep(BACKOFF).await;
                }
                Err(other) => return Err(map_open_error(key, other)),
            }
        }
        unreachable!("retry loop returns on the final attempt")
    }

    /// Shared workspace registry handle owned by the embedded host.
    #[cfg(test)]
    pub fn library(&self) -> &chan_workspace::Library {
        self.host.library()
    }

    /// True iff a workspace with this root is mounted right now (under any
    /// prefix), resolving `root` first, so a test can ask by the path it made.
    #[cfg(test)]
    pub fn is_root_mounted(&self, root: &std::path::Path) -> bool {
        self.host.is_root_mounted(root)
    }

    /// True iff a workspace tenant goes by `key`, its canonical root or the
    /// registry row's root it was opened at, under any prefix. Answered from
    /// the keys the host stores, touching no filesystem.
    #[cfg(test)]
    pub fn is_workspace_mounted_by_key(&self, key: &std::path::Path) -> bool {
        self.host.is_workspace_mounted_by_key(key)
    }

    #[cfg(test)]
    pub async fn close_workspace_root(
        &self,
        root: &Path,
        force: bool,
    ) -> Result<WorkspaceLifecycleOutcome, String> {
        self.host
            .close_workspace_for_root(root, force)
            .await
            .map_err(|e| close_root_error(root, e))
    }

    #[cfg(test)]
    pub async fn remove_workspace_root(
        &self,
        root: &Path,
        force: bool,
    ) -> Result<WorkspaceLifecycleOutcome, String> {
        self.host
            .remove_workspace_for_root(root, force)
            .await
            .map_err(|e| match e {
                chan_server::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen) => {
                    format!(
                        "removing {}: {}",
                        root.display(),
                        chan_server::WORKSPACE_STILL_RELEASING
                    )
                }
                other => format!("removing embedded workspace {}: {other}", root.display()),
            })
    }

    /// Drain every hosted workspace, shared-terminal, and control-terminal
    /// tenant concurrently while preserving the persisted workspace overlay.
    #[cfg(test)]
    pub async fn shutdown_all(&self) -> Result<(), String> {
        let hosted = self
            .host
            .shutdown_all()
            .await
            .map_err(|e| format!("shutting down embedded tenants: {e}"));
        if let Some(extension_runtime) = &self.extension_runtime {
            extension_runtime.shutdown().await;
        }
        hosted
    }

    /// Return the tokened launch URL of the single shared `/terminal` tenant
    /// (`http://<addr>/terminal/index.html?t=<token>`), mounting it on first
    /// use. ALL standalone terminal windows load this one URL (each with its
    /// own `?w=<label>` appended by the caller), so their PTYs share a single
    /// registry: cross-window terminal moves work and a global Terminal-N
    /// sequence is possible. The tenant lives for the process lifetime; there
    /// is no per-window teardown (orphaned PTYs idle-prune). The async lock is
    /// held across the mount so two simultaneous first-opens can't both try to
    /// mount `/terminal`.
    #[cfg(test)]
    pub async fn open_terminal(&self) -> Result<String, String> {
        self.open_terminal_in(chan_workspace::paths::config_dir())
            .await
    }

    /// [`open_terminal`](Self::open_terminal) with the tenant's on-disk
    /// state, the per-window layouts and the draft store, under `chan_home`.
    #[cfg(test)]
    pub(crate) async fn open_terminal_in(
        &self,
        chan_home: std::path::PathBuf,
    ) -> Result<String, String> {
        if !self.local_tenants_allowed {
            return Err(LOCAL_TENANT_REFUSAL.into());
        }
        const PREFIX: &str = "/terminal";
        let mut cached = self.terminal_url.lock().await;
        if let Some(url) = cached.as_ref() {
            return Ok(url.clone());
        }
        // Persist each standalone-terminal window's pane layout on disk (keyed
        // by `?w=<window_id>`) so it restores across a desktop relaunch -- with
        // fresh shells, since the PTYs don't survive. Best-effort: if the dir
        // can't be made the tenant falls back to its in-memory layout store.
        let session_dir = local_terminal_session_dir(&chan_home).await;
        let hosted = self
            .host
            .open_terminal_session(
                serve_config(self.addr(), PREFIX),
                session_dir,
                // The desktop host's per-library draft store roots at the
                // chan home itself (`~/.chan/Drafts`); a same-machine
                // devserver keeps a disjoint store under its own
                // `~/.chan/devserver/` state dir.
                Some(chan_home),
            )
            .await
            .map_err(|e| format!("opening the shared embedded terminal tenant: {e}"))?;
        let url = hosted.handle.launch_url();
        *cached = Some(url.clone());
        Ok(url)
    }

    /// Mount a fresh terminal tenant whose PTY runs `command` and return its
    /// tokened launch URL and prefix.
    #[cfg(test)]
    pub async fn open_terminal_with_command(
        &self,
        command: String,
    ) -> Result<(String, String), String> {
        if !self.local_tenants_allowed {
            return Err(LOCAL_TENANT_REFUSAL.into());
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let prefix = format!("/control-{}", SEQ.fetch_add(1, Ordering::Relaxed));
        let hosted = self
            .host
            .open_terminal_session_with_command(
                serve_config(self.addr(), &prefix),
                Some(command),
                None,
            )
            .await
            .map_err(|e| format!("opening a command terminal tenant: {e}"))?;
        Ok((hosted.handle.launch_url(), prefix))
    }

    /// Reap a control terminal's registry row and its `/control-N` tenant,
    /// firing the feed change so the launcher drops the row.
    pub async fn reap_control_window(&self, window_id: &str) -> bool {
        self.host.reap_control_window(window_id).await
    }

    /// The loopback address the embedded server listens on. A window's
    /// tenant URL (`http://{addr}{prefix}...`) is assembled from this plus
    /// the record's prefix/token.
    pub fn addr(&self) -> SocketAddr {
        *self.addr.lock().unwrap()
    }

    pub(crate) fn retire_unproved_origin(&self) -> Result<(), String> {
        self.origin_unproved.store(true, Ordering::Release);
        if let Some(store) = &self.port_store {
            store
                .lock()
                .unwrap()
                .retire_embedded_port(self.addr().port())
                .map_err(|error| format!("retiring unproved launcher port: {error}"))?;
        }
        Ok(())
    }

    pub(crate) fn origin_unproved(&self) -> bool {
        self.origin_unproved.load(Ordering::Acquire)
    }

    pub(crate) fn mark_origin_proved(&self) {
        self.origin_unproved.store(false, Ordering::Release);
    }

    pub(crate) fn save_proved_port(&self) {
        let Some(store) = &self.port_store else {
            return;
        };
        let port = self.addr().port();
        let mut store = store.lock().unwrap();
        match store.get() {
            Ok(cfg) if cfg.launcher_excluded_ports().contains(&port) => {
                tracing::warn!(port, "proved launcher port is one the launcher never takes (retired, or a tunnel's); next start will choose a new origin");
            }
            Ok(_) => {
                if let Err(error) = store.save_embedded_port_if_absent(port) {
                    tracing::warn!(%error, port, "saving proved launcher port failed");
                }
            }
            Err(error) => tracing::warn!(%error, "reading launcher port state failed"),
        }
    }

    pub(crate) fn listener_started(&self) -> bool {
        self.router.is_some()
    }

    #[cfg(test)]
    pub(crate) fn listener_task_alive(&self) -> bool {
        self.serve_task
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }

    #[cfg(test)]
    pub(crate) fn listener_task_id(&self) -> Option<tokio::task::Id> {
        self.serve_task
            .lock()
            .unwrap()
            .as_ref()
            .map(|task| task.id())
    }

    /// Exercise same-origin accept socket replacement in listener tests.
    #[cfg(test)]
    pub async fn restart_listener(&self) -> Result<(), String> {
        let router = self
            .router
            .as_ref()
            .ok_or("embedded listener was not started")?
            .clone();
        let serve_task = Arc::clone(&self.serve_task);
        let restart_lock = Arc::clone(&self.restart_lock);
        let shutdown = self.shutdown_tx.subscribe();
        let addr = self.addr();
        #[cfg(test)]
        let pause = Arc::clone(&self.restart_pause);
        // The owned task finishes the close/rebind sequence even if a
        // foreground call is cancelled while it waits for this answer.
        tokio::spawn(async move {
            let _guard = restart_lock.lock().await;
            let old = serve_task.lock().unwrap().take();
            if let Some(old) = old {
                old.abort();
                let _ = old.await;
            }
            #[cfg(test)]
            {
                let held = pause.lock().unwrap().clone();
                if let Some(held) = held {
                    held.stopped.notify_one();
                    held.resume.notified().await;
                }
            }
            let mut attempts = 0;
            let listener = loop {
                match bind_embedded_listener(addr).and_then(tokio::net::TcpListener::from_std) {
                    Ok(listener) => break listener,
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse && attempts < 6 => {
                        attempts += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "embedded listener rebind failed");
                        return Err(format!(
                            "embedded listener at {addr} cannot be rebound: {error}"
                        ));
                    }
                }
            };
            let task = spawn_server(listener, router, shutdown);
            *serve_task.lock().unwrap() = Some(task);
            tracing::info!(port = addr.port(), "embedded listener replaced");
            Ok(())
        })
        .await
        .map_err(|error| format!("embedded listener restart task ended: {error}"))?
    }

    /// Retire an unproved launcher origin and start on a new loopback port.
    /// The old origin's WebView storage is intentionally left behind.
    pub async fn restart_listener_on_fresh_port(&self) -> Result<(), String> {
        let router = self
            .router
            .as_ref()
            .ok_or("embedded listener was not started")?
            .clone();
        let serve_task = Arc::clone(&self.serve_task);
        let restart_lock = Arc::clone(&self.restart_lock);
        let shutdown = self.shutdown_tx.subscribe();
        let addr = Arc::clone(&self.addr);
        let proof_addr = Arc::clone(&self.proof_addr);
        let port_store = self.port_store.clone();
        tokio::spawn(async move {
            let _guard = restart_lock.lock().await;
            let old_addr = *addr.lock().unwrap();
            if let Some(store) = &port_store {
                store
                    .lock()
                    .unwrap()
                    .retire_embedded_port(old_addr.port())
                    .map_err(|error| format!("retiring unproved launcher port: {error}"))?;
            }
            let old = serve_task.lock().unwrap().take();
            if let Some(old) = old {
                old.abort();
                let _ = old.await;
            }
            // Read the exclusions after the await, just before the bind, so a
            // port a tunnel kept meanwhile is among them.
            let mut excluded_ports = vec![old_addr.port()];
            if let Some(store) = &port_store {
                excluded_ports = store
                    .lock()
                    .unwrap()
                    .get()
                    .map_err(|error| format!("reading retired launcher ports: {error}"))?
                    .launcher_excluded_ports();
            }
            let (listener, _) = bind_embedded_port(None, &excluded_ports)
                .map_err(|error| format!("binding a fresh embedded listener: {error}"))?;
            let listener = tokio::net::TcpListener::from_std(listener)
                .map_err(|error| format!("adopting a fresh embedded listener: {error}"))?;
            let new_addr = listener.local_addr().map_err(|error| error.to_string())?;
            let task = spawn_server(listener, router, shutdown);
            *addr.lock().unwrap() = new_addr;
            *proof_addr.write().unwrap() = Some(new_addr);
            *serve_task.lock().unwrap() = Some(task);
            if old_addr.port() != new_addr.port() {
                tracing::warn!(old_port = old_addr.port(), new_port = new_addr.port(), "launcher origin changed after listener proof failed; origin-local settings were reset");
            }
            Ok(())
        })
        .await
        .map_err(|error| format!("embedded listener port change task ended: {error}"))?
    }

    #[cfg(test)]
    pub(crate) async fn stop_listener_for_test(&self) {
        let task = self.serve_task.lock().unwrap().take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    /// The library's authoritative window set, merging connected devservers'
    /// windows for the launcher.
    #[cfg(test)]
    pub fn assemble_window_records(&self) -> Vec<WindowRecord> {
        self.host.assemble_window_records()
    }

    /// The aggregate window-set change signal.
    #[cfg(test)]
    pub fn library_change_notify(&self) -> Arc<Notify> {
        self.host.library_change_notify()
    }

    /// Install the launcher's connected-devserver feed source so
    /// `assemble_window_records` + the list-workspaces route merge connected
    /// devservers' windows + workspaces into the local launcher surface.
    pub fn install_devserver_feed(&self, feed: Arc<dyn chan_server::DevserverFeedSource>) {
        self.host.install_devserver_feed(feed);
    }

    /// Fire the library-change signal so the launcher's window + workspace watch
    /// feeds re-push.
    pub fn signal_library_change(&self) {
        self.host.signal_library_change();
    }

    /// Resolve the pane-highlight colour for `library_id` across the local
    /// colour store and connected devservers.
    pub fn pane_color(&self, library_id: &str) -> Option<String> {
        self.host.pane_color(library_id)
    }

    /// Mint a local window only in host-only lifecycle fixtures.
    #[cfg(test)]
    pub fn mint_window(
        &self,
        kind: chan_server::WindowKind,
        workspace_path: Option<String>,
    ) -> Result<WindowRecord, String> {
        if !self.local_tenants_allowed {
            return Err(LOCAL_TENANT_REFUSAL.into());
        }
        self.host
            .mint_window(kind, workspace_path)
            .map_err(|e| format!("minting a window: {e}"))
    }

    /// Mint a native workspace window only in host-only lifecycle fixtures.
    #[cfg(test)]
    pub fn mint_workspace_window(&self, key: &Path) -> Result<WindowRecord, String> {
        self.mint_workspace_window_with_origin(key, chan_server::WindowOrigin::Native)
    }

    #[cfg(test)]
    pub fn mint_workspace_window_with_origin(
        &self,
        key: &Path,
        origin: chan_server::WindowOrigin,
    ) -> Result<WindowRecord, String> {
        if !self.local_tenants_allowed {
            return Err(LOCAL_TENANT_REFUSAL.into());
        }
        self.host
            .mint_workspace_window(key, origin)
            .map_err(|e| format!("minting a window: {e}"))
    }

    /// The local library's persisted workspace on/off overlay.
    #[cfg(test)]
    pub fn workspace_overlay(&self) -> Option<&Arc<chan_server::WorkspaceOverlay>> {
        self.host.workspace_overlay()
    }

    /// Discard a window: remove its registry row and reap its terminal
    /// sessions, then fire the aggregate change signal so the watcher reconciles
    /// the native window closed (`^W`/`^D`/empty-pane). The
    /// record is gone, so the watcher never reopens it. Returns whether a row
    /// existed.
    pub fn discard_window(&self, window_id: &str) -> Result<bool, String> {
        self.host
            .discard_window(window_id)
            .map_err(|e| format!("discarding window {window_id}: {e}"))
    }

    /// How many terminal sessions are alive across every tenant this host
    /// mounts: the workspaces, the shared terminal tenant and each control
    /// terminal's tenant. Every one of them ends with the process, which is
    /// what the last shown window guard counts.
    pub fn live_terminal_sessions(&self) -> usize {
        self.host
            .mounted_prefixes()
            .unwrap_or_default()
            .iter()
            .map(|prefix| self.host.tenant_terminal_session_count(prefix))
            .sum()
    }

    /// How many live terminal sessions window `window_id` owns across this
    /// host's tenants, the count behind the `cs window rm` guard.
    pub fn window_terminal_sessions(&self, window_id: &str) -> usize {
        self.host.live_terminal_count(window_id)
    }

    /// How many live terminal sessions the tenant mounted at `prefix` runs:
    /// a control terminal's connect script runs in a tenant of its own.
    pub fn tenant_terminal_sessions(&self, prefix: &str) -> usize {
        self.host.tenant_terminal_session_count(prefix)
    }

    /// Spawn a terminal session running [`LONG_RUNNING_TEST_COMMAND`] in the
    /// tenant `launch_url` names, owned by `window_id`, through the tenant's
    /// own terminal route as a page does, and wait until the host counts it.
    #[cfg(test)]
    pub(crate) async fn spawn_terminal_for_tests(&self, launch_url: &str, window_id: Option<&str>) {
        let url = reqwest::Url::parse(launch_url).expect("launch url");
        let token = url
            .query_pairs()
            .find(|(key, _)| key == "t")
            .map(|(_, value)| value.into_owned())
            .expect("tenant token");
        let prefix = url.path().trim_end_matches("/index.html").to_string();
        let before = self.live_terminal_sessions();
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("listener");
        let addr = listener.local_addr().expect("listener address");
        let router = Arc::clone(&self.host).router();
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let body = serde_json::json!({
            "name": "test",
            "command": LONG_RUNNING_TEST_COMMAND,
            "window_id": window_id,
        });
        let response = reqwest::Client::new()
            .post(format!("http://{addr}{prefix}/api/terminals"))
            .bearer_auth(&token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .expect("terminal create request");
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        server.abort();
        assert_eq!(
            status,
            reqwest::StatusCode::CREATED,
            "terminal spawn: {text}"
        );
        assert_eq!(
            self.live_terminal_sessions(),
            before + 1,
            "the host counts the spawned session"
        );
    }
}

/// A command that outlives any test that spawns it.
#[cfg(test)]
pub(crate) const LONG_RUNNING_TEST_COMMAND: &str = if cfg!(windows) {
    "ping -n 60 127.0.0.1"
} else {
    "sleep 60"
};

impl Drop for EmbeddedServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.serve_task.lock().unwrap().take() {
            task.abort();
        }
    }
}

#[cfg(test)]
fn close_root_error(root: &Path, error: chan_server::Error) -> String {
    match error {
        chan_server::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen) => format!(
            "closing {}: {}",
            root.display(),
            chan_server::WORKSPACE_STILL_RELEASING
        ),
        other => format!("closing embedded workspace {}: {other}", root.display()),
    }
}

#[cfg(test)]
fn map_open_error(key: &str, e: chan_server::Error) -> String {
    use chan_workspace::ChanError;
    match e {
        chan_server::Error::Core(ChanError::WorkspaceLocked) => {
            "This workspace is open in another chan process. Quit it and try again.".to_string()
        }
        chan_server::Error::Core(ChanError::WorkspaceAlreadyOpen) => {
            chan_server::WORKSPACE_STILL_RELEASING.to_string()
        }
        other => format!("opening embedded workspace {key}: {other}"),
    }
}

#[cfg(test)]
async fn local_terminal_session_dir(chan_home: &Path) -> Option<std::path::PathBuf> {
    let dir = chan_home.join("terminal-sessions");
    tokio::fs::create_dir_all(&dir).await.ok()?;
    Some(dir)
}

#[cfg(test)]
fn serve_config(addr: SocketAddr, prefix: &str) -> chan_server::ServeConfig {
    chan_server::ServeConfig {
        addr,
        no_token: false,
        prefix: prefix.to_string(),
        idle_timeout: None,
        open_browser: false,
        search_aggression: None,
        settings_disabled: false,
        verbose: false,
    }
}

#[cfg(test)]
fn prefix_for_key(key: &str) -> String {
    format!("/{}", crate::serve::workspace_window_prefix(key))
}

#[cfg(test)]
fn tenant_prefix_for_window(records: &[WindowRecord], window_id: &str) -> Option<String> {
    records
        .iter()
        .find(|r| r.window_id == window_id)
        .map(|r| r.prefix.clone())
}

/// Answer only requests addressed to this server as itself. `Host` must be
/// the listener's own `127.0.0.1:<port>`, and a request that carries
/// `Origin`, as a page's WebSocket and every cross-origin request does, must
/// carry the launcher's own origin. A DNS-rebinding page names its own host,
/// and a page anywhere else, another loopback port included, names its own
/// origin: both are refused before routing, sockets included, whatever
/// bearer they hold. Native callers send no `Origin`. The address is read
/// per request, so a rebind to a fresh port moves the check with it, and
/// nothing is admitted before there is one.
fn own_origin_only(router: Router, own: Arc<std::sync::RwLock<Option<SocketAddr>>>) -> Router {
    router.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let own = *own.read().unwrap();
            async move {
                if own.is_some_and(|own| addressed_to_own(request.headers(), own)) {
                    next.run(request).await
                } else {
                    use axum::response::IntoResponse;
                    (
                        axum::http::StatusCode::FORBIDDEN,
                        "this server answers its own pages only",
                    )
                        .into_response()
                }
            }
        },
    ))
}

/// Whether `headers` carry exactly one `Host`, the listener's own, and at
/// most one `Origin`, the launcher's own.
fn addressed_to_own(headers: &axum::http::HeaderMap, own: SocketAddr) -> bool {
    use axum::http::header::{HOST, ORIGIN};
    let own_host = own.to_string();
    let own_origin = format!("http://{own_host}");
    let mut hosts = headers.get_all(HOST).iter();
    let host = matches!(
        (hosts.next(), hosts.next()),
        (Some(host), None) if host.as_bytes() == own_host.as_bytes()
    );
    let mut origins = headers.get_all(ORIGIN).iter();
    let origin = match (origins.next(), origins.next()) {
        (None, _) => true,
        (Some(origin), None) => origin.as_bytes() == own_origin.as_bytes(),
        (Some(_), Some(_)) => false,
    };
    host && origin
}

async fn serve_router(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), std::io::Error> {
    axum::serve(
        chan_server::metrics::MeteredListener(listener),
        app.into_make_service_with_connect_info::<chan_server::metrics::MeteredPeerAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .map_err(|e| std::io::Error::other(e.to_string()))
}

fn spawn_server(
    listener: tokio::net::TcpListener,
    app: Router,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let result = serve_router(listener, app, async move {
            let _ = shutdown.changed().await;
        })
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, "embedded chan server stopped");
        }
    })
}

/// Run the test whose full path in the test binary is `test` in a child
/// process of that binary whose `CHAN_HOME` is a fresh temporary directory,
/// and answer whether this process is that child. The chan home's stores,
/// the local window registry among them, are found through `CHAN_HOME`
/// alone, so a test that installs one in this process would share it with
/// every other test, and with the user's own home when none is set; a child
/// gives each such test a private home without racing other tests' reads of
/// the environment. The parent answers `false` once the child has run exactly
/// one test and it passed, and that test is the caller, named by its libtest
/// thread: a `test` typed with another test's name fails the caller instead
/// of passing it with its body run nowhere.
#[cfg(test)]
pub(crate) fn in_own_chan_home(test: &str) -> bool {
    const CHILD: &str = "CHAN_TEST_OWN_HOME";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return true;
    }
    let caller = std::thread::current()
        .name()
        .expect("libtest caller name")
        .to_owned();
    let home = tempfile::tempdir().expect("chan home");
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            test,
            "--nocapture",
            "--test-threads=2",
            "--color=never",
        ])
        .env(CHILD, test)
        .env("CHAN_HOME", home.path())
        .output()
        .expect("run the test in its own chan home");
    let stdout = String::from_utf8_lossy(&output.stdout);
    print!("{stdout}");
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        output.status.success(),
        "{test} failed in its own chan home"
    );
    assert!(
        stdout.contains("test result: ok. 1 passed; 0 failed;"),
        "the child did not run exactly {test}"
    );
    let passed = format!("test {caller} ... ok");
    assert!(
        stdout.lines().any(|line| line == passed),
        "the child ran {test}, not its caller {caller}"
    );
    false
}

/// A clock a test holds, for the pins of a bound on a root that stops
/// answering under `chan_workspace::paths::root_stall`. A paused clock moves
/// only when the test advances it: a blocking task holds tokio's auto-advance
/// off while it is outstanding, and a call held on the root keeps one
/// outstanding. So a bound expires when the test says and at no other time,
/// and the one real-clock bound, the hang guard, only decides how soon a
/// scenario that never ends is reported.
#[cfg(all(test, unix))]
pub(crate) mod paused_clock {
    use std::future::Future;
    use std::sync::mpsc::RecvTimeoutError;
    use std::sync::Arc;
    use std::time::Duration;

    use chan_workspace::paths::root_stall::RootStall;

    /// Far above what a scenario that needs only a healthy root costs on a
    /// loaded host; it decides only how soon a hang is reported.
    pub(crate) const HANG_GUARD: Duration = Duration::from_secs(30);

    /// Run `scenario` on a current-thread runtime whose clock starts paused,
    /// on a thread of its own, and panic naming `what` and the calls `stall`
    /// holds when it has not ended within [`HANG_GUARD`] of real time. The
    /// stall goes before the thread is joined: dropping the scenario's
    /// runtime waits for its blocking tasks, and a held call is one.
    pub(crate) fn on_a_paused_clock(
        stall: Arc<RootStall>,
        what: &str,
        scenario: impl Future<Output = ()> + Send + 'static,
    ) {
        let (done, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("paused runtime");
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(scenario)
            }));
            let _ = done.send(outcome);
        });
        match finished.recv_timeout(HANG_GUARD) {
            Ok(outcome) => {
                drop(stall);
                worker.join().expect("scenario thread");
                if let Err(panic) = outcome {
                    std::panic::resume_unwind(panic);
                }
            }
            Err(RecvTimeoutError::Disconnected) => panic!("{what} ended without an outcome"),
            Err(RecvTimeoutError::Timeout) => panic!(
                "{what} did not finish; calls held on the root: {:#?}",
                stall.entered()
            ),
        }
    }

    /// Wait until a call on the root is held, from a blocking thread, so the
    /// runtime's one thread keeps serving the task that makes it.
    pub(crate) async fn held(stall: &Arc<RootStall>, what: &str) {
        let waiting = Arc::clone(stall);
        let entered =
            tokio::task::spawn_blocking(move || waiting.wait_entered(Duration::from_secs(10)))
                .await
                .expect("wait task");
        assert!(entered, "fixture: {what} never reached its root");
    }

    /// Give the runtime room to fire a timer that is due and to run whatever
    /// it wakes.
    pub(crate) async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listener_probe_rejects_a_replayed_answer_from_another_port_owner() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let server = EmbeddedServer::for_tests_listening_serial(
            chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
        )
        .await;
        assert!(server.probe_listener().await.unwrap());
        let addr = server.addr();
        let token = server.launcher_token();
        let replay = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("http://{addr}/_chan/mobile/listener-proof"))
            .body(vec![7u8; 32])
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(replay.len(), 32);
        server.stop_listener_for_test().await;
        let fake =
            tokio::net::TcpListener::from_std(bind_test_port_with_retry(addr).unwrap()).unwrap();
        let impostor = tokio::spawn(async move {
            let (mut socket, _) = fake.accept().await.unwrap();
            // Read the whole request, the 32-byte nonce the probe writes after
            // its headers included: closing with any of it unread resets the
            // connection, and the probe would see the reset, not the answer.
            let mut request = Vec::new();
            let mut buf = [0u8; 2048];
            let head_end = loop {
                if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                    break end;
                }
                let read = socket.read(&mut buf).await.unwrap();
                assert!(read > 0, "the probe closed before its headers ended");
                request.extend_from_slice(&buf[..read]);
            };
            while request.len() < head_end + 4 + 32 {
                let read = socket.read(&mut buf).await.unwrap();
                assert!(read > 0, "the probe closed before its nonce");
                request.extend_from_slice(&buf[..read]);
            }
            let headers = String::from_utf8_lossy(&request[..head_end]);
            assert!(!headers.contains("Authorization:"));
            assert!(!headers.contains("Cookie:"));
            assert!(!headers.contains(&token));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            socket.write_all(&replay).await.unwrap();
        });
        assert!(!server.probe_listener().await.unwrap());
        impostor.await.unwrap();
    }

    #[tokio::test]
    async fn listener_probe_rejects_a_relay_to_the_real_router() {
        let dir = tempfile::tempdir().unwrap();
        let server = EmbeddedServer::for_tests_listening_serial(
            chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
        )
        .await;
        let addr = server.addr();
        let real_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let real_addr = real_listener.local_addr().unwrap();
        let real = tokio::spawn(serve_router(
            real_listener,
            server.router.as_ref().unwrap().clone(),
            std::future::pending(),
        ));
        server.stop_listener_for_test().await;
        let fake =
            tokio::net::TcpListener::from_std(bind_test_port_with_retry(addr).unwrap()).unwrap();
        let relay = tokio::spawn(async move {
            while let Ok((mut inbound, _)) = fake.accept().await {
                let mut outbound = tokio::net::TcpStream::connect(real_addr).await.unwrap();
                tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                });
            }
        });
        assert!(!server.probe_listener().await.unwrap());
        relay.abort();
        real.abort();
    }

    #[tokio::test]
    async fn launcher_bearer_rotation_invalidates_the_old_page_credential() {
        let dir = tempfile::tempdir().unwrap();
        let server = EmbeddedServer::for_tests_listening_serial(
            chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
        )
        .await;
        let old = server.launcher_token();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{}/api/library/devservers", server.addr());
        let before = client.get(&url).bearer_auth(&old).send().await.unwrap();
        assert_ne!(before.status(), reqwest::StatusCode::UNAUTHORIZED);
        server.rotate_launcher_bearer();
        let new = server.launcher_token();
        assert_ne!(old, new);
        assert_eq!(
            client
                .get(&url)
                .bearer_auth(&old)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
        assert_ne!(
            client
                .get(&url)
                .bearer_auth(&new)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn listener_probe_bounds_a_silent_port_holder() {
        let dir = tempfile::tempdir().unwrap();
        let server = EmbeddedServer::for_tests_listening_serial(
            chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
        )
        .await;
        let addr = server.addr();
        server.stop_listener_for_test().await;
        let fake =
            tokio::net::TcpListener::from_std(bind_test_port_with_retry(addr).unwrap()).unwrap();
        let holder = tokio::spawn(async move {
            let (_socket, _) = fake.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        });
        let started = std::time::Instant::now();
        assert!(server.probe_listener().await.is_err());
        assert!(started.elapsed() < std::time::Duration::from_millis(900));
        holder.abort();
    }

    #[tokio::test]
    async fn reuseaddr_does_not_allow_a_second_listener_on_the_live_origin() {
        let dir = tempfile::tempdir().unwrap();
        let server = EmbeddedServer::for_tests_listening_serial(
            chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
        )
        .await;
        let other = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .unwrap();
        other.set_reuse_address(true).unwrap();
        let result = other
            .bind(&socket2::SockAddr::from(server.addr()))
            .and_then(|()| other.listen(1024));
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
        assert!(server.probe_listener().await.unwrap());
    }

    #[tokio::test]
    async fn listener_restarts_on_the_same_origin_after_accept_task_dies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn request(addr: SocketAddr) -> String {
            let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
            socket
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = Vec::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                socket.read_to_end(&mut response),
            )
            .await
            .unwrap()
            .unwrap();
            String::from_utf8(response).unwrap()
        }

        let dir = tempfile::tempdir().unwrap();
        let server = EmbeddedServer::for_tests_listening_serial(
            chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
        )
        .await;
        let addr = server.addr();
        assert!(request(addr).await.starts_with("HTTP/1.1"));
        let task = server.serve_task.lock().unwrap().take().unwrap();
        task.abort();
        let _ = task.await;
        assert!(!server.probe_listener().await.is_ok_and(|ours| ours));
        server.restart_listener().await.unwrap();
        assert_eq!(server.addr(), addr);
        assert!(request(addr).await.starts_with("HTTP/1.1"));
    }

    #[tokio::test]
    async fn listener_rebind_conflict_reports_error_then_recovers_on_the_same_port() {
        let dir = tempfile::tempdir().unwrap();
        let server = EmbeddedServer::for_tests_listening_serial(
            chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
        )
        .await;
        let addr = server.addr();
        let task = server.serve_task.lock().unwrap().take().unwrap();
        task.abort();
        let _ = task.await;
        let blocker = bind_test_port_with_retry(addr).unwrap();
        let error = server.restart_listener().await.unwrap_err();
        assert!(error.contains("cannot be rebound"), "{error}");
        assert!(!server.listener_task_alive());
        drop(blocker);
        server.restart_listener().await.unwrap();
        assert_eq!(server.addr(), addr);
    }

    #[tokio::test]
    async fn cancelled_restart_finishes_the_rebind_after_closing_the_old_listener() {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::new(
            EmbeddedServer::for_tests_listening_serial(
                chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
            )
            .await,
        );
        let stopped = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        *server.restart_pause.lock().unwrap() = Some(RestartPause {
            stopped: Arc::clone(&stopped),
            resume: Arc::clone(&resume),
        });
        let call = tokio::spawn({
            let server = Arc::clone(&server);
            async move { server.restart_listener().await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), stopped.notified())
            .await
            .unwrap();
        assert!(!server.listener_task_alive());
        assert_eq!(
            server.probe_listener().await.unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        call.abort();
        let _ = call.await;
        resume.notify_one();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if server.probe_listener().await.is_ok_and(|ours| ours) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(server.listener_task_alive());
    }

    #[test]
    fn external_port_holder() {
        use std::io::{Read, Write};

        let Ok(addr) = std::env::var("CHAN_EMBEDDED_TEST_HOLDER_ADDR") else {
            return;
        };
        let _listener = bind_embedded_listener(addr.parse().unwrap()).unwrap();
        println!("embedded port held");
        std::io::stdout().flush().unwrap();
        let _ = std::io::stdin().read(&mut [0u8; 1]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn embedded_listener_is_close_on_exec_but_a_forked_child_holds_it_until_exec() {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        unsafe extern "C" {
            fn getpid() -> i32;
            fn read(fd: i32, buffer: *mut u8, count: usize) -> isize;
            fn write(fd: i32, buffer: *const u8, count: usize) -> isize;
        }

        let listener = bind_test_embedded_listener();
        let addr = listener.local_addr().unwrap();
        let fdinfo =
            std::fs::read_to_string(format!("/proc/self/fdinfo/{}", listener.as_raw_fd())).unwrap();
        let flags = fdinfo
            .lines()
            .find_map(|line| line.strip_prefix("flags:\t"))
            .map(|flags| u32::from_str_radix(flags.trim(), 8).unwrap())
            .unwrap();
        assert_ne!(
            flags & 0o2000000,
            0,
            "listener must have FD_CLOEXEC at creation"
        );

        let (mut notice_parent, notice_child) = UnixStream::pair().unwrap();
        let (mut release_parent, release_child) = UnixStream::pair().unwrap();
        notice_parent
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut command = Command::new("true");
            let notice_fd = notice_child.as_raw_fd();
            let release_fd = release_child.as_raw_fd();
            // Only raw syscalls are used between fork and exec.
            unsafe {
                command.pre_exec(move || {
                    let pid = getpid();
                    let bytes = pid.to_ne_bytes();
                    if write(notice_fd, bytes.as_ptr(), bytes.len()) != bytes.len() as isize {
                        return Err(std::io::Error::last_os_error());
                    }
                    let mut byte = 0u8;
                    if read(release_fd, &mut byte, 1) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let result = command.spawn().and_then(|mut child| child.wait());
            let _ = done_tx.send(result);
        });
        let mut pid_bytes = [0u8; 4];
        notice_parent.read_exact(&mut pid_bytes).unwrap();
        let child_pid = i32::from_ne_bytes(pid_bytes);
        let inherited = std::fs::read_dir(format!("/proc/{child_pid}/fd"))
            .unwrap()
            .flatten()
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .any(|target| {
                target
                    == std::fs::read_link(format!("/proc/self/fd/{}", listener.as_raw_fd()))
                        .unwrap()
            });
        assert!(
            inherited,
            "the child must hold the listening socket before exec"
        );
        drop(listener);
        assert_eq!(
            bind_embedded_listener(addr).unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse
        );
        release_parent.write_all(&[1]).unwrap();
        assert!(done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap()
            .success());
        bind_test_port_with_retry(addr).unwrap();
    }

    #[tokio::test]
    async fn another_process_taking_the_rebind_port_reports_error_then_recovers() {
        use std::io::{BufRead, Read};
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().unwrap();
        let server = EmbeddedServer::for_tests_listening_serial(
            chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
        )
        .await;
        let addr = server.addr();
        server.stop_listener_for_test().await;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "embedded::tests::external_port_holder",
                "--nocapture",
            ])
            .env("CHAN_EMBEDDED_TEST_HOLDER_ADDR", addr.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            assert!(
                output.read_line(&mut line).unwrap() > 0,
                "holder process failed to bind"
            );
            if line.contains("embedded port held") {
                break;
            }
            line.clear();
        }
        let error = server.restart_listener().await.unwrap_err();
        assert!(error.contains("cannot be rebound"), "{error}");
        drop(child.stdin.take());
        let mut rest = String::new();
        output.read_to_string(&mut rest).unwrap();
        assert!(child.wait().unwrap().success());
        server.restart_listener().await.unwrap();
        assert_eq!(server.addr(), addr);
    }

    #[tokio::test]
    async fn accepted_websocket_slow_response_and_idle_keepalive_survive_fresh_listener_restart() {
        use axum::extract::ws::WebSocketUpgrade;
        use futures::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message;

        async fn idle_get(socket: &mut tokio::net::TcpStream) {
            socket
                .write_all(
                    b"GET /idle HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n",
                )
                .await
                .unwrap();
            let mut response = Vec::new();
            while !response
                .windows(b"idle response".len())
                .any(|part| part == b"idle response")
            {
                let mut buf = [0u8; 512];
                let read =
                    tokio::time::timeout(std::time::Duration::from_secs(2), socket.read(&mut buf))
                        .await
                        .unwrap()
                        .unwrap();
                assert!(read > 0, "idle HTTP connection closed before its response");
                response.extend_from_slice(&buf[..read]);
            }
            assert!(response.starts_with(b"HTTP/1.1 200"));
        }

        let dir = tempfile::tempdir().unwrap();
        let mut server = EmbeddedServer::for_tests_listening_serial(
            chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
        )
        .await;
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let router = Router::new()
            .route("/idle", axum::routing::get(|| async { "idle response" }))
            .route(
                "/slow",
                axum::routing::get({
                    let started = Arc::clone(&started);
                    let release = Arc::clone(&release);
                    move || {
                        let started = Arc::clone(&started);
                        let release = Arc::clone(&release);
                        async move {
                            started.notify_one();
                            release.notified().await;
                            "slow response survived"
                        }
                    }
                }),
            )
            .route(
                "/ws",
                axum::routing::get(|ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(|mut socket| async move {
                        while let Some(Ok(message)) = socket.recv().await {
                            if socket.send(message).await.is_err() {
                                break;
                            }
                        }
                    })
                }),
            );
        server.router = Some(router);
        server.restart_listener().await.unwrap();
        let addr = server.addr();
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
            .await
            .unwrap();
        let mut idle = tokio::net::TcpStream::connect(addr).await.unwrap();
        idle_get(&mut idle).await;
        ws.send(Message::Text("before".into())).await.unwrap();
        assert_eq!(
            ws.next().await.unwrap().unwrap().into_text().unwrap(),
            "before"
        );
        let slow = tokio::spawn(async move {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://{addr}/slow"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        server.restart_listener_on_fresh_port().await.unwrap();
        assert_ne!(server.addr(), addr);
        idle_get(&mut idle).await;
        ws.send(Message::Text("after".into())).await.unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap(),
            "after"
        );
        release.notify_one();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), slow)
                .await
                .unwrap()
                .unwrap(),
            "slow response survived"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn phone_start_omits_local_runtime_state() {
        if !in_own_chan_home("embedded::tests::phone_start_omits_local_runtime_state") {
            return;
        }
        let extensions = chan_workspace::paths::config_dir().join("extensions");
        std::fs::create_dir_all(&extensions).unwrap();
        std::fs::write(
            extensions.join("example.toml"),
            "name = \"Example\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"printf started > marker\"]\n",
        )
        .unwrap();
        let deps = RegistryDeps {
            config_store: Arc::new(Mutex::new(ConfigStore::new().unwrap())),
            devserver_remove_hook: Arc::new(OnceLock::new()),
            gateway_remove_hook: Arc::new(OnceLock::new()),
            gateway_manager: Arc::new(crate::gateway::GatewayManager::default()),
            devserver_conns: Arc::new(DevserverConns::default()),
            devserver_connecting: Arc::new(Mutex::new(HashSet::new())),
            devserver_feed: Arc::new(crate::DevserverFeed::default()),
            server_config_hook: Arc::new(|_| {}),
        };
        let server = EmbeddedServer::start(deps).await.unwrap();
        assert!(server.extension_runtime.is_none());
        assert!(!chan_library::HostControl::hosts_tunnels(
            server.host.as_ref()
        ));
        assert!(!extensions.join("marker").exists());
        assert!(server.host.window_registry().is_none());
        assert!(server.host.workspace_overlay().is_none());
        let mut receiver = server.take_window_ops_rx().unwrap();
        let request = server
            .host
            .desktop_bridge()
            .dispatch(|reply| DesktopWindowOp::New {
                kind: chan_server::NewWindowKind::Terminal,
                focus: false,
                reply,
            });
        let consume = async move {
            let op = receiver.recv().await.unwrap();
            assert!(crate::window_ops::refuse_local_new(op).is_none());
        };
        let (refusal, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(request, consume)
        })
        .await
        .unwrap();
        let refusal = refusal.unwrap_err();
        assert!(refusal.contains("local windows are unavailable on mobile"));
        server.shutdown_all().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_port_a_tunnel_held_is_not_the_next_launcher_origin() {
        if !in_own_chan_home(
            "embedded::tests::a_port_a_tunnel_held_is_not_the_next_launcher_origin",
        ) {
            return;
        }
        let store = Arc::new(Mutex::new(ConfigStore::new().unwrap()));
        let deps = || RegistryDeps {
            config_store: Arc::clone(&store),
            devserver_remove_hook: Arc::new(OnceLock::new()),
            gateway_remove_hook: Arc::new(OnceLock::new()),
            gateway_manager: Arc::new(crate::gateway::GatewayManager::default()),
            devserver_conns: Arc::new(DevserverConns::default()),
            devserver_connecting: Arc::new(Mutex::new(HashSet::new())),
            devserver_feed: Arc::new(crate::DevserverFeed::default()),
            server_config_hook: Arc::new(|_| {}),
        };
        let free_port = free_launcher_port;
        // Control: a free saved launcher port is the next origin.
        let saved = free_port();
        store
            .lock()
            .unwrap()
            .save_embedded_port_if_absent(saved)
            .unwrap();
        let first = EmbeddedServer::start(deps()).await.unwrap();
        assert_eq!(first.addr().port(), saved, "a free saved port is reused");
        first.shutdown_all().await.unwrap();
        drop(first);
        // A free saved port that a tunnel listened on while the launcher was
        // elsewhere is not.
        let port = free_port();
        {
            let mut store = store.lock().unwrap();
            store.retire_embedded_port(saved).unwrap();
            store.save_embedded_port_if_absent(port).unwrap();
            store.record_tunnel_port(port).unwrap();
        }
        let second = EmbeddedServer::start(deps()).await.unwrap();
        assert_ne!(second.addr().port(), port);
        second.shutdown_all().await.unwrap();
    }

    /// A free port the launcher could draw.
    fn free_launcher_port() -> u16 {
        loop {
            let port = crate::config::draw_port(&crate::config::LAUNCHER_PORTS).unwrap();
            if std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
                return port;
            }
        }
    }

    #[test]
    fn a_launcher_draw_skips_excluded_and_busy_ports_and_never_returns_one() {
        let excluded = free_launcher_port();
        let fresh = loop {
            let port = free_launcher_port();
            if port != excluded {
                break port;
            }
        };
        let busy = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut draws = vec![excluded, busy.local_addr().unwrap().port(), fresh].into_iter();
        let (listener, _) =
            bind_embedded_port_drawing(None, &[excluded], || Ok(draws.next().unwrap())).unwrap();
        assert_eq!(listener.local_addr().unwrap().port(), fresh);
        drop(listener);
        let err = bind_embedded_port_drawing(None, &[excluded], || Ok(excluded))
            .expect_err("an excluded port is never the launcher's");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fresh_launcher_port_skips_the_tunnel_ports() {
        if !in_own_chan_home("embedded::tests::a_fresh_launcher_port_skips_the_tunnel_ports") {
            return;
        }
        let store = Arc::new(Mutex::new(ConfigStore::new().unwrap()));
        let server = EmbeddedServer::start(RegistryDeps {
            config_store: Arc::clone(&store),
            devserver_remove_hook: Arc::new(OnceLock::new()),
            gateway_remove_hook: Arc::new(OnceLock::new()),
            gateway_manager: Arc::new(crate::gateway::GatewayManager::default()),
            devserver_conns: Arc::new(DevserverConns::default()),
            devserver_connecting: Arc::new(Mutex::new(HashSet::new())),
            devserver_feed: Arc::new(crate::DevserverFeed::default()),
            server_config_hook: Arc::new(|_| {}),
        })
        .await
        .unwrap();
        let held = server.addr().port();
        let tunnel = loop {
            let port = free_launcher_port();
            if port != held {
                break port;
            }
        };
        let fresh = loop {
            let port = free_launcher_port();
            if port != held && port != tunnel {
                break port;
            }
        };
        store.lock().unwrap().record_tunnel_port(tunnel).unwrap();
        test_launcher_draws()
            .lock()
            .unwrap()
            .extend([tunnel, fresh]);
        server.restart_listener_on_fresh_port().await.unwrap();
        assert_eq!(
            server.addr().port(),
            fresh,
            "the rebind skipped the tunnel's port"
        );
        server.shutdown_all().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_proved_port_a_tunnel_held_is_not_saved() {
        if !in_own_chan_home("embedded::tests::a_proved_port_a_tunnel_held_is_not_saved") {
            return;
        }
        let store = Arc::new(Mutex::new(ConfigStore::new().unwrap()));
        let server = EmbeddedServer::start(RegistryDeps {
            config_store: Arc::clone(&store),
            devserver_remove_hook: Arc::new(OnceLock::new()),
            gateway_remove_hook: Arc::new(OnceLock::new()),
            gateway_manager: Arc::new(crate::gateway::GatewayManager::default()),
            devserver_conns: Arc::new(DevserverConns::default()),
            devserver_connecting: Arc::new(Mutex::new(HashSet::new())),
            devserver_feed: Arc::new(crate::DevserverFeed::default()),
            server_config_hook: Arc::new(|_| {}),
        })
        .await
        .unwrap();
        let port = server.addr().port();
        {
            let mut store = store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            assert_eq!(cfg.embedded_port, Some(port));
            cfg.embedded_port = None;
            store.save(&cfg).unwrap();
            // As if a tunnel had held the port before the launcher took it.
            store.record_tunnel_port(port).unwrap();
        }
        assert!(server.probe_listener().await.unwrap());
        server.save_proved_port();
        assert_eq!(store.lock().unwrap().get().unwrap().embedded_port, None);
        server.shutdown_all().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retired_launcher_origin_is_not_reused_after_a_second_start() {
        if !in_own_chan_home(
            "embedded::tests::retired_launcher_origin_is_not_reused_after_a_second_start",
        ) {
            return;
        }
        let store = Arc::new(Mutex::new(ConfigStore::new().unwrap()));
        let deps = || RegistryDeps {
            config_store: Arc::clone(&store),
            devserver_remove_hook: Arc::new(OnceLock::new()),
            gateway_remove_hook: Arc::new(OnceLock::new()),
            gateway_manager: Arc::new(crate::gateway::GatewayManager::default()),
            devserver_conns: Arc::new(DevserverConns::default()),
            devserver_connecting: Arc::new(Mutex::new(HashSet::new())),
            devserver_feed: Arc::new(crate::DevserverFeed::default()),
            server_config_hook: Arc::new(|_| {}),
        };
        let first = EmbeddedServer::start(deps()).await.unwrap();
        let old_port = first.addr().port();
        assert_eq!(
            store.lock().unwrap().get().unwrap().embedded_port,
            Some(old_port)
        );
        first.shutdown_all().await.unwrap();
        drop(first);
        store
            .lock()
            .unwrap()
            .retire_embedded_port(old_port)
            .unwrap();
        let second = EmbeddedServer::start(deps()).await.unwrap();
        assert_ne!(second.addr().port(), old_port);
        let cfg = store.lock().unwrap().get().unwrap();
        assert!(cfg.embedded_retired_ports.contains(&old_port));
        assert_eq!(cfg.embedded_port, Some(second.addr().port()));
        let blocked_port = second.addr().port();
        drop(cfg);
        // The live second server holds its saved port while the third starts.
        let third = EmbeddedServer::start(deps()).await.unwrap();
        assert_ne!(third.addr().port(), blocked_port);
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.embedded_port, None);
        assert!(cfg.embedded_retired_ports.contains(&blocked_port));
        drop(cfg);
        assert!(third.probe_listener().await.unwrap());
        third.save_proved_port();
        assert_eq!(
            store.lock().unwrap().get().unwrap().embedded_port,
            Some(third.addr().port())
        );
        third.shutdown_all().await.unwrap();
        second.shutdown_all().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn phone_start_wires_refusal_proof_and_shared_rotating_bearer() {
        if !in_own_chan_home(
            "embedded::tests::phone_start_wires_refusal_proof_and_shared_rotating_bearer",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        chan_workspace::Library::open()
            .unwrap()
            .register_workspace(&root)
            .unwrap();
        let deps = RegistryDeps {
            config_store: Arc::new(Mutex::new(ConfigStore::new().unwrap())),
            devserver_remove_hook: Arc::new(OnceLock::new()),
            gateway_remove_hook: Arc::new(OnceLock::new()),
            gateway_manager: Arc::new(crate::gateway::GatewayManager::default()),
            devserver_conns: Arc::new(DevserverConns::default()),
            devserver_connecting: Arc::new(Mutex::new(HashSet::new())),
            devserver_feed: Arc::new(crate::DevserverFeed::default()),
            server_config_hook: Arc::new(|_| {}),
        };
        let server = EmbeddedServer::start(deps).await.unwrap();
        let addr = server.addr();
        let prefix = chan_library::allocate_workspace_prefix(&root).unwrap();
        let direct_open = server
            .host
            .open_registered_workspace(&root, serve_config(addr, &prefix))
            .await;
        assert!(
            direct_open.is_err_and(|error| error
                .to_string()
                .contains("local workspaces are unavailable on mobile")),
            "the production host must refuse a tenant before the launcher policy"
        );
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let old_bearer = server.launcher_token();
        assert_eq!(
            client
                .post(format!("http://{addr}/api/library/workspaces"))
                .bearer_auth(&old_bearer)
                .json(&serde_json::json!({"path": root}))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .post(format!("http://{addr}/api/library/windows"))
                .bearer_auth(&old_bearer)
                .json(&serde_json::json!({"kind":"terminal"}))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::FORBIDDEN
        );
        assert!(server.host.mounted_prefixes().unwrap().is_empty());
        assert!(server.probe_listener().await.unwrap());
        server.rotate_launcher_bearer();
        let new_bearer = server.launcher_token();
        assert_ne!(old_bearer, new_bearer);
        for (bearer, expected) in [
            (&old_bearer, reqwest::StatusCode::UNAUTHORIZED),
            (&new_bearer, reqwest::StatusCode::OK),
        ] {
            assert_eq!(
                client
                    .get(format!("http://{addr}/api/library/devservers"))
                    .bearer_auth(bearer)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                expected
            );
        }
        // The production server answers its own pages only: the same call
        // from another page's origin is refused before the bearer is read.
        assert_eq!(
            client
                .get(format!("http://{addr}/api/library/devservers"))
                .bearer_auth(&new_bearer)
                .header(reqwest::header::ORIGIN, "http://127.0.0.1:1")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::FORBIDDEN
        );
        server.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn phone_host_refuses_local_workspace_routes() {
        use tower::ServiceExt;

        if !in_own_chan_home("embedded::tests::phone_host_refuses_local_workspace_routes") {
            return;
        }

        async fn request(
            router: &Router,
            bearer: &str,
            method: axum::http::Method,
            path: &str,
            body: Option<serde_json::Value>,
        ) -> (axum::http::StatusCode, serde_json::Value) {
            let mut builder = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("Authorization", format!("Bearer {bearer}"));
            let body = if let Some(body) = body {
                builder = builder.header("Content-Type", "application/json");
                axum::body::Body::from(body.to_string())
            } else {
                axum::body::Body::empty()
            };
            let response = router
                .clone()
                .oneshot(builder.body(body).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
            )
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let home = chan_workspace::paths::config_dir();
        std::fs::create_dir_all(&home).unwrap();
        let windows_path = home.join("windows.json");
        let windows = serde_json::json!([{"window_id":"w-old","kind":"workspace","title":"old","ordinal":1,"workspace_path":root}]).to_string();
        std::fs::write(&windows_path, &windows).unwrap();
        let overlay_path = home.join("workspaces.json");
        chan_server::WorkspaceOverlay::open(overlay_path.clone()).set(root.to_str().unwrap(), true);
        let overlay = std::fs::read(&overlay_path).unwrap();
        let library = chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap();
        library.register_workspace(&root).unwrap();
        let server = EmbeddedServer::for_tests_listening(library).await;
        let router = server.host.clone().router();
        let bearer = server.launcher_token();
        for (method, path, body) in [
            (
                axum::http::Method::POST,
                "/api/library/workspaces",
                Some(serde_json::json!({"path": root})),
            ),
            (
                axum::http::Method::POST,
                "/api/library/workspaces/workspace-a/on",
                None,
            ),
            (
                axum::http::Method::POST,
                "/api/library/workspaces/workspace-a/off",
                None,
            ),
            (
                axum::http::Method::DELETE,
                "/api/library/workspaces/workspace-a",
                None,
            ),
            (
                axum::http::Method::POST,
                "/api/library/windows",
                Some(serde_json::json!({"kind":"terminal"})),
            ),
            (
                axum::http::Method::POST,
                "/api/library/windows",
                Some(serde_json::json!({"kind":"workspace","workspace_path":root})),
            ),
        ] {
            let (status, answer) = request(&router, &bearer, method, path, body).await;
            assert_eq!(
                status,
                axum::http::StatusCode::FORBIDDEN,
                "{path}: {answer}"
            );
        }
        let (status, answer) = request(
            &router,
            &bearer,
            axum::http::Method::GET,
            "/api/library/workspaces",
            None,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(answer, serde_json::json!([]));
        let (status, answer) = request(
            &router,
            &bearer,
            axum::http::Method::GET,
            "/api/library/windows",
            None,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(answer, serde_json::json!([]));
        assert!(server.host.window_registry().is_none());
        assert!(server.host.workspace_overlay().is_none());
        let (status, _) = request(
            &router,
            &bearer,
            axum::http::Method::POST,
            "/api/library/command-capabilities",
            Some(serde_json::json!({"tenant_prefix":"terminal","window_id":"w-old"})),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        let (status, _) = request(
            &router,
            &bearer,
            axum::http::Method::GET,
            "/api/library/command-capabilities/missing/windows/w-old/launch",
            None,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        for path in ["/api/library/local-color", "/api/library/local-theme"] {
            let (status, _) = request(
                &router,
                "retired-tenant",
                axum::http::Method::GET,
                path,
                None,
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED, "{path}");
        }
        assert_eq!(std::fs::read_to_string(windows_path).unwrap(), windows);
        assert_eq!(std::fs::read(overlay_path).unwrap(), overlay);
        assert!(server
            .open_terminal()
            .await
            .unwrap_err()
            .contains(LOCAL_TENANT_REFUSAL));
        assert!(server
            .mint_window(chan_server::WindowKind::Terminal, None)
            .unwrap_err()
            .contains(LOCAL_TENANT_REFUSAL));
        assert!(server
            .mint_workspace_window(&root)
            .unwrap_err()
            .contains(LOCAL_TENANT_REFUSAL));
        assert!(server
            .open_workspace(root.to_str().unwrap())
            .await
            .unwrap_err()
            .contains(LOCAL_TENANT_REFUSAL));
        assert!(server
            .host
            .open_terminal_session(serve_config(server.addr(), "/terminal"), None, None)
            .await
            .is_err());
        let prefix = chan_server::registered_workspace_prefix(&root).unwrap();
        assert!(server
            .host
            .open_or_get_registered_workspace(&root, serve_config(server.addr(), &prefix))
            .await
            .is_err());
        assert!(server.host.mounted_prefixes().unwrap().is_empty());
        for (method, path) in [
            (axum::http::Method::GET, "/terminal/api/fs/file"),
            (axum::http::Method::GET, "/workspace-a/api/fs/file"),
            (axum::http::Method::POST, "/workspace-a/api/terminals"),
            (axum::http::Method::GET, "/api/fs/file"),
            (axum::http::Method::GET, "/api/search"),
            (
                axum::http::Method::GET,
                "/api/library/tunnel/control?tunnel=missing",
            ),
        ] {
            let (status, answer) = request(&router, &bearer, method, path, None).await;
            assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{path}");
            if path.starts_with("/terminal/") || path.starts_with("/workspace-") {
                assert!(answer["error"].is_string(), "{path}: {answer}");
            }
        }
    }

    mod embedded_port {
        use super::*;
        use std::sync::mpsc;

        /// Any binder in the process or on the machine can take a freed port
        /// before the rebind, and the product answers with its fallback. A
        /// product that never reuses a free port falls back on every attempt,
        /// so a bounded retry on a fresh port keeps that failure red.
        const REUSE_ATTEMPTS: usize = 8;

        /// Binds and drops ephemeral loopback ports in a tight loop on its
        /// own thread for its lifetime, as other tests and processes do. A
        /// random collision with one freed port is too rare to reach on a
        /// test run, so [`PortBinder::take`] takes that port on purpose.
        struct PortBinder {
            requests: Option<mpsc::Sender<(u16, mpsc::Sender<bool>)>>,
            thread: Option<std::thread::JoinHandle<()>>,
        }

        impl PortBinder {
            fn start() -> Self {
                let (requests, inbox) = mpsc::channel::<(u16, mpsc::Sender<bool>)>();
                let thread = std::thread::spawn(move || {
                    let mut held = Vec::new();
                    loop {
                        match inbox.try_recv() {
                            Ok((port, taken)) => {
                                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port));
                                let _ = taken.send(listener.is_ok());
                                held.extend(listener.ok());
                            }
                            Err(mpsc::TryRecvError::Empty) => {
                                drop(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)));
                            }
                            Err(mpsc::TryRecvError::Disconnected) => return,
                        }
                    }
                });
                Self {
                    requests: Some(requests),
                    thread: Some(thread),
                }
            }

            /// Holds `port` until the binder stops; false when another
            /// binder holds it already.
            fn take(&self, port: u16) -> bool {
                let (taken, answer) = mpsc::channel();
                let requests = self.requests.as_ref().expect("a running binder");
                requests
                    .send((port, taken))
                    .expect("the binder thread runs");
                answer.recv().expect("the binder answers")
            }
        }

        impl Drop for PortBinder {
            fn drop(&mut self) {
                drop(self.requests.take());
                if let Some(thread) = self.thread.take() {
                    let _ = thread.join();
                }
            }
        }

        /// Frees an ephemeral port and asks `take` whether to have the
        /// product reuse it, on a fresh port per attempt until one is reused;
        /// returns how many attempts the product sent to its fallback first.
        /// A take that misses because another binder holds the port can meet
        /// the port free again by the rebind, so that attempt starts over
        /// before the product is asked.
        fn reuse_a_freed_port(mut take: impl FnMut(u16) -> bool) -> usize {
            let mut lost = 0;
            for _ in 0..REUSE_ATTEMPTS {
                let (first, _) = bind_embedded_port(None, &[]).unwrap();
                let port = first.local_addr().unwrap().port();
                drop(first);
                if !take(port) {
                    continue;
                }

                let (second, fell_back) = bind_embedded_port(Some(port), &[]).unwrap();
                if !fell_back {
                    assert_eq!(second.local_addr().unwrap().port(), port);
                    return lost;
                }
                lost += 1;
            }
            panic!("no attempt of {REUSE_ATTEMPTS} reused its freed port");
        }

        #[test]
        fn saved_port_is_reused_when_free() {
            let binder = PortBinder::start();
            let mut taken = false;
            let lost = reuse_a_freed_port(|port| {
                if !taken {
                    taken = binder.take(port);
                }
                taken
            });
            assert!(lost >= 1, "the taken port sent its attempt to the fallback");
        }

        /// Another binder holding the freed port at the take and letting it
        /// go before the rebind makes the take miss on a port the product
        /// can still reuse.
        #[test]
        fn a_missed_take_starts_the_attempt_over() {
            let binder = PortBinder::start();
            let mut missed = false;
            let mut taken = false;
            let lost = reuse_a_freed_port(|port| {
                if !missed {
                    let ambient = TcpListener::bind((Ipv4Addr::LOCALHOST, port));
                    missed = ambient.is_ok() && !binder.take(port);
                    return false;
                }
                if !taken {
                    taken = binder.take(port);
                }
                taken
            });
            assert!(missed, "a take missed a port another binder held");
            assert!(lost >= 1, "the taken port sent its attempt to the fallback");
        }

        #[test]
        fn occupied_port_falls_back() {
            let occupying = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = occupying.local_addr().unwrap().port();
            let (listener, fell_back) = bind_embedded_port(Some(port), &[]).unwrap();
            assert!(fell_back);
            assert_ne!(listener.local_addr().unwrap().port(), port);
        }

        #[test]
        fn retired_saved_port_is_not_reused_on_the_next_start() {
            let (first, _) = bind_embedded_port(None, &[]).unwrap();
            let retired = first.local_addr().unwrap().port();
            drop(first);
            let (second, fell_back) = bind_embedded_port(Some(retired), &[retired]).unwrap();
            assert!(fell_back);
            assert_ne!(second.local_addr().unwrap().port(), retired);
        }
    }

    mod home_workspace {
        use super::*;

        fn isolated(test: &str) -> bool {
            in_own_chan_home(&format!("embedded::tests::home_workspace::{test}"))
        }

        async fn with_terminal() -> (EmbeddedServer, std::path::PathBuf, String) {
            let config = chan_workspace::paths::config_dir();
            let library = chan_workspace::Library::open_at(config.join("config.toml")).unwrap();
            let embedded = EmbeddedServer::for_tests(library).await;
            embedded.install_local_window_registry_for_tests();
            embedded.install_workspace_overlay_for_tests(config.join("workspaces.json"));
            embedded.open_terminal_in(config).await.unwrap();
            let row = embedded
                .library()
                .register_workspace(&dirs::home_dir().unwrap())
                .unwrap();
            let terminal = embedded
                .mint_window(chan_server::WindowKind::Terminal, None)
                .unwrap();
            assert_eq!(terminal.prefix, "/terminal");
            assert!(!terminal.token.is_empty());
            (embedded, row.root_path, terminal.window_id)
        }

        fn assert_terminal_resolves(embedded: &EmbeddedServer, window_id: &str) {
            assert_eq!(
                embedded.host.mounted_prefixes().unwrap(),
                ["/terminal"],
                "the home operation closed the shared terminal tenant"
            );
            let records = embedded.assemble_window_records();
            let terminal = records
                .iter()
                .find(|record| record.window_id == window_id)
                .unwrap();
            assert_eq!(terminal.prefix, "/terminal");
            assert!(
                !terminal.token.is_empty(),
                "the terminal window lost its tenant token"
            );
        }

        #[tokio::test]
        async fn an_unmounted_home_reads_stopped_and_off() {
            if !isolated("an_unmounted_home_reads_stopped_and_off") {
                return;
            }
            let (embedded, root, window_id) = with_terminal().await;
            let key = root.to_string_lossy().into_owned();
            let overlay = embedded.workspace_overlay().unwrap();
            overlay.set(&key, true);
            assert_eq!(overlay.on_paths(), [key]);
            assert_eq!(
                embedded.host.workspace_status(&root),
                (chan_server::WorkspaceStatus::Stopped, None),
                "the terminal tenant made the home row running"
            );
            let state = crate::AppState::with_store(Arc::new(Mutex::new(ConfigStore::at_path(
                chan_workspace::paths::config_dir().join("desktop.json"),
            ))));
            assert!(state.embedded.set(embedded).is_ok());
            let embedded = state.embedded().unwrap();
            assert_terminal_resolves(embedded, &window_id);
            embedded.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn closing_an_unmounted_home_keeps_terminal_windows() {
            if !isolated("closing_an_unmounted_home_keeps_terminal_windows") {
                return;
            }
            let (embedded, root, window_id) = with_terminal().await;
            let outcome = embedded.close_workspace_root(&root, false).await.unwrap();
            assert!(
                outcome.not_found(),
                "an unmounted home close found the terminal tenant: {outcome:?}"
            );
            assert_terminal_resolves(&embedded, &window_id);
            assert_eq!(embedded.library().list_workspaces().len(), 1);
            embedded.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn forgetting_an_unmounted_home_keeps_terminal_windows() {
            if !isolated("forgetting_an_unmounted_home_keeps_terminal_windows") {
                return;
            }
            let (embedded, root, window_id) = with_terminal().await;
            assert!(embedded
                .remove_workspace_root(&root, false)
                .await
                .unwrap()
                .completed());
            assert_terminal_resolves(&embedded, &window_id);
            assert!(embedded.library().list_workspaces().is_empty());
            embedded.shutdown_all().await.unwrap();
        }
    }

    /// One probe period, written out rather than read from the cadence
    /// constant. A bound that takes its limit from the thing under test moves
    /// with it, so a slower cadence would pass; this one has to fail.
    #[cfg(unix)]
    const ONE_PROBE_PERIOD: std::time::Duration = std::time::Duration::from_secs(15);

    /// Wait for the probe's next root health transition and return how much
    /// virtual time it took to arrive.
    ///
    /// Completion is observed, not inferred: the wait is on the host's own
    /// change notification, which `reconcile_root_health` fires when it
    /// publishes or clears a degraded row. Nothing advances the clock by hand.
    /// It is paused, so tokio moves it to the next pending timer, which is the
    /// probe's own tick, and the elapsed time returned is when that tick
    /// actually published.
    ///
    /// The timeout is a safety guard only, and it is deliberately ten periods
    /// long. It has to outlast any late probe a regression could introduce, so
    /// that such a probe still arrives and is rejected by the caller's elapsed
    /// bound, where the failure names how late it was, rather than being cut
    /// off here, where it could only report that nothing arrived.
    #[cfg(unix)]
    async fn next_transition(embedded: &EmbeddedServer) -> std::time::Duration {
        let notify = embedded.host.library_change_notify();
        let changed = notify.notified();
        let start = tokio::time::Instant::now();
        tokio::time::timeout(ONE_PROBE_PERIOD * 10, changed)
            .await
            .expect("the probe published no root health transition at all");
        start.elapsed()
    }

    /// The desktop's own library reports a replaced root as `unavailable`
    /// without an add or an on, and clears it when the original directory is
    /// back. Nothing here calls the probe: the embedded server drives it.
    ///
    /// Unix-only for the two reasons the library's own probe tests record.
    /// Windows refuses to delete a tree while the tenant holds handles inside
    /// it, so the scenario cannot be built, and `RootedFs::revalidate`'s
    /// non-unix arm has no inode check, so a directory swapped in at the same
    /// path is not a condition it can report.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn the_embedded_host_reports_a_replaced_root_without_an_operator_verb() {
        let cfg = tempfile::tempdir().expect("config dir");
        let parent = tempfile::tempdir().expect("workspace parent");
        let root = parent.path().join("workspace");
        std::fs::create_dir(&root).expect("workspace");
        let library =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        library.register_workspace(&root).expect("register");
        let embedded = EmbeddedServer::for_tests(library).await;
        embedded
            .open_workspace(root.to_str().expect("utf-8 root"))
            .await
            .expect("mount");
        assert_eq!(
            embedded.host.workspace_status(&root).0,
            chan_server::WorkspaceStatus::Running,
            "the fixture did not publish a running tenant"
        );

        // Move the original aside rather than deleting it: `revalidate` adopts
        // a root only when its inode matches the handle's, so a freshly created
        // directory at this path can never clear the degraded row, and only the
        // original coming back can.
        let aside = parent.path().join("workspace-aside");
        std::fs::rename(&root, &aside).expect("move the original root aside");
        std::fs::create_dir(&root).expect("a different directory takes the path");

        let elapsed = next_transition(&embedded).await;
        assert!(
            elapsed <= ONE_PROBE_PERIOD,
            "the replaced root was reported after {elapsed:?}, later than one probe period"
        );
        let (status, reason) = embedded.host.workspace_status(&root);
        assert_eq!(status, chan_server::WorkspaceStatus::Unavailable);
        // A status alone pins nothing: more than one writer can publish this
        // row, so the assertion names the reason the probe writes.
        let reason = reason.expect("a degraded row carries a reason");
        // The reason names the registry's canonical root, and the impostor now
        // at this path canonicalizes to that same spelling (on macOS `/var` is
        // a symlink to `/private/var`, so the raw temp path would not).
        let registered = chan_workspace::paths::canonicalize_normalized(&root);
        assert!(
            reason.contains(&registered.display().to_string()),
            "the reason must name the root as the registry spells it ({}): {reason}",
            registered.display()
        );

        std::fs::remove_dir(&root).expect("remove the impostor");
        std::fs::rename(&aside, &root).expect("put the original root back");
        let elapsed = next_transition(&embedded).await;
        assert!(
            elapsed <= ONE_PROBE_PERIOD,
            "the restored root was reported after {elapsed:?}, later than one probe period"
        );
        assert_eq!(
            embedded.host.workspace_status(&root).0,
            chan_server::WorkspaceStatus::Running,
            "the original directory is back and the row is still degraded"
        );
        assert!(
            embedded.host.is_root_mounted(&root),
            "the probe unmounted the tenant"
        );
    }

    #[test]
    fn prefix_for_key_uses_workspace_window_prefix() {
        let key = "/tmp/chan notes";
        let prefix = prefix_for_key(key);
        assert!(prefix.starts_with("/workspace-"));
        assert_eq!(
            prefix,
            format!("/{}", crate::serve::workspace_window_prefix(key))
        );
    }

    fn rec(window_id: &str, prefix: &str) -> WindowRecord {
        WindowRecord {
            window_id: window_id.into(),
            library_id: "local".into(),
            kind: chan_server::WindowKind::Workspace,
            title: String::new(),
            ordinal: 1,
            label: String::new(),
            workspace_path: Some("/tmp/notes".into()),
            prefix: prefix.into(),
            token: "tok".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        }
    }

    #[test]
    fn tenant_prefix_for_window_resolves_by_session_id_not_label() {
        // The active-transfer guard keys on the `?w=` window id, which diverges
        // from the native `local::w-2` label -- resolution is by window_id.
        let records = vec![rec("w-1", "/workspace-aaa"), rec("w-2", "/workspace-bbb")];
        assert_eq!(
            tenant_prefix_for_window(&records, "w-2").as_deref(),
            Some("/workspace-bbb")
        );
        // A native label (not a bare window id) must NOT match.
        assert_eq!(tenant_prefix_for_window(&records, "local::w-2"), None);
        // An unknown / already-gone window resolves to no tenant.
        assert_eq!(tenant_prefix_for_window(&records, "missing"), None);
    }

    /// A lock another chan process holds keeps its own sentence, apart from a
    /// root this process is still releasing.
    #[test]
    fn a_lock_another_process_holds_keeps_its_own_sentence() {
        assert_eq!(
            map_open_error(
                "/w",
                chan_server::Error::Core(chan_workspace::ChanError::WorkspaceLocked)
            ),
            "This workspace is open in another chan process. Quit it and try again."
        );
    }

    /// The embedded open shares the devserver mount's bound over all its
    /// attempts. The bound's pin runs on [`paused_clock`]'s clock, so the
    /// bound expires when the test says and at no other time.
    #[cfg(unix)]
    mod open_bound {
        use std::time::Duration;

        use chan_workspace::paths::root_stall;

        use super::*;
        use crate::embedded::paused_clock::{held, on_a_paused_clock, settle, HANG_GUARD};

        /// The bound, written out so that moving it is a deliberate edit here.
        const MOUNT_BOUND: Duration = Duration::from_secs(60);
        const JUST_SHORT: Duration = Duration::from_millis(1);
        const STILL_RELEASING: &str = "workspace is still releasing; retry";

        /// A registered root and a desktop over its library: the root as the
        /// registry stores it, the key the desktop opens it by, and the dirs.
        fn registered_root() -> (
            chan_workspace::Library,
            std::path::PathBuf,
            String,
            [tempfile::TempDir; 2],
        ) {
            let cfg = tempfile::tempdir().expect("config dir");
            let root = tempfile::tempdir().expect("root");
            let library =
                chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
            let stored = library
                .register_workspace(root.path())
                .expect("register")
                .root_path;
            let key = stored.to_str().expect("utf-8 root").to_string();
            (library, stored, key, [cfg, root])
        }

        /// An open whose root answers its key and then hangs in its open is
        /// refused at the bound with the root's name, and gives the root's
        /// lock back: a close and a removal of that root answer after it.
        #[test]
        fn an_open_whose_root_hangs_answers_at_the_mount_bound() {
            let (library, stored, key, _dirs) = registered_root();
            let stall = Arc::new(root_stall::stall_matching(
                &stored,
                &[root_stall::OPEN_WORKSPACE],
            ));
            let open = Arc::clone(&stall);
            on_a_paused_clock(stall, "an open whose root hangs", async move {
                let embedded = Arc::new(EmbeddedServer::for_tests(library).await);
                let opening = Arc::clone(&embedded);
                let opened_key = key.clone();
                let opened = tokio::spawn(async move { opening.open_workspace(&opened_key).await });
                held(&open, "the open").await;
                tokio::time::advance(MOUNT_BOUND - JUST_SHORT).await;
                settle().await;
                assert!(
                    !opened.is_finished(),
                    "the open answered before the mount bound"
                );
                tokio::time::advance(JUST_SHORT).await;
                let refused = opened
                    .await
                    .expect("open task")
                    .expect_err("the open of a root that hangs mounted it");
                assert_eq!(
                    refused,
                    format!("mount timed out after 60 seconds: {key} did not answer")
                );
                assert_eq!(
                    embedded.host.workspace_status(&stored).1.as_deref(),
                    Some(STILL_RELEASING),
                    "the row after the bound"
                );
                assert_eq!(
                    embedded.close_workspace_root(&stored, false).await,
                    Ok(WorkspaceLifecycleOutcome::NotFound)
                );
                assert_eq!(
                    embedded.remove_workspace_root(&stored, false).await,
                    Ok(WorkspaceLifecycleOutcome::Completed)
                );
            });
        }

        /// An open beside an earlier open whose caller left, and which still
        /// holds the root, answers the words the root's row reads.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_open_beside_an_abandoned_open_answers_the_rows_words() {
            let (library, stored, key, _dirs) = registered_root();
            let embedded = Arc::new(EmbeddedServer::for_tests(library).await);
            let stall = root_stall::stall_matching(&stored, &[root_stall::OPEN_WORKSPACE]);
            let first = {
                let embedded = Arc::clone(&embedded);
                let key = key.clone();
                tokio::spawn(async move { embedded.open_workspace(&key).await })
            };
            assert!(
                stall.wait_entered(Duration::from_secs(10)),
                "fixture: the first open never reached its root"
            );
            first.abort();
            assert!(
                first.await.unwrap_err().is_cancelled(),
                "fixture: the first open answered"
            );
            let refused = tokio::time::timeout(HANG_GUARD, embedded.open_workspace(&key))
                .await
                .expect("an open beside an abandoned open did not answer")
                .expect_err("an open beside an abandoned open mounted the root");
            assert_eq!(refused, STILL_RELEASING);
            assert_eq!(
                embedded.host.workspace_status(&stored).1.as_deref(),
                Some(refused.as_str()),
                "the answer is not the row's words"
            );
        }

        #[tokio::test]
        async fn a_removal_of_a_workspace_still_open_here_answers_releasing() {
            let (library, stored, _key, _dirs) = registered_root();
            let held = library.open_workspace(&stored).expect("hold the workspace");
            let embedded = EmbeddedServer::for_tests(library).await;
            let answer = embedded
                .remove_workspace_root(&stored, false)
                .await
                .expect_err("a held workspace was removed");
            assert!(answer.ends_with(STILL_RELEASING), "{answer}");
            drop(held);
        }

        #[test]
        fn a_close_refusal_keeps_the_release_words() {
            let root = Path::new("/workspace");
            let answer = close_root_error(
                root,
                chan_server::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen),
            );
            assert_eq!(
                answer,
                format!("closing /workspace: {STILL_RELEASING}"),
                "close used the wrong words"
            );
        }

        #[test]
        fn another_close_error_keeps_its_embedded_context() {
            let root = Path::new("/workspace");
            let error = chan_server::Error::Core(chan_workspace::ChanError::WorkspaceLocked);
            let expected = format!("closing embedded workspace /workspace: {error}");
            assert_eq!(
                close_root_error(root, error),
                expected,
                "another close error lost its embedded context"
            );
        }
    }

    /// The embedded server answers only requests addressed to it as itself.
    mod own_origin {
        use super::*;
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        type Headers<'a> = &'a [(&'a str, &'a str)];

        fn gated(own: Arc<std::sync::RwLock<Option<SocketAddr>>>) -> Router {
            own_origin_only(Router::new().fallback(|| async { "routed" }), own)
        }

        async fn status(router: &Router, headers: Headers<'_>) -> StatusCode {
            let mut request = Request::get("/api/library/devservers");
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let request = request.body(Body::empty()).unwrap();
            router.clone().oneshot(request).await.unwrap().status()
        }

        #[tokio::test]
        async fn only_its_own_host_and_origin_reach_the_routes() {
            let own: SocketAddr = "127.0.0.1:41000".parse().unwrap();
            let router = gated(Arc::new(std::sync::RwLock::new(Some(own))));
            let own_host = ("host", "127.0.0.1:41000");
            let admitted: &[Headers] = &[
                &[own_host],
                &[own_host, ("origin", "http://127.0.0.1:41000")],
            ];
            for headers in admitted {
                assert_eq!(
                    status(&router, headers).await,
                    StatusCode::OK,
                    "{headers:?}"
                );
            }
            let refused: &[Headers] = &[
                // A page on another loopback port, another host or none.
                &[own_host, ("origin", "http://127.0.0.1:41001")],
                &[own_host, ("origin", "http://localhost:41000")],
                &[own_host, ("origin", "https://127.0.0.1:41000")],
                &[own_host, ("origin", "https://evil.example")],
                &[own_host, ("origin", "null")],
                &[
                    own_host,
                    ("origin", "http://127.0.0.1:41000"),
                    ("origin", "https://evil.example"),
                ],
                // A rebinding page names its own host, with or without Origin.
                &[("host", "evil.example:41000")],
                &[
                    ("host", "evil.example:41000"),
                    ("origin", "http://evil.example:41000"),
                ],
                &[("host", "localhost:41000")],
                &[("host", "127.0.0.1:41001")],
                &[("host", "127.0.0.1")],
                &[own_host, ("host", "evil.example:41000")],
                &[],
            ];
            for headers in refused {
                assert_eq!(
                    status(&router, headers).await,
                    StatusCode::FORBIDDEN,
                    "{headers:?}"
                );
            }
        }

        #[tokio::test]
        async fn the_check_follows_a_rebind_and_admits_nothing_before_an_address() {
            let cell = Arc::new(std::sync::RwLock::new(None));
            let router = gated(Arc::clone(&cell));
            let first: Headers = &[("host", "127.0.0.1:41000")];
            assert_eq!(status(&router, first).await, StatusCode::FORBIDDEN);
            *cell.write().unwrap() = Some("127.0.0.1:41000".parse().unwrap());
            assert_eq!(status(&router, first).await, StatusCode::OK);
            *cell.write().unwrap() = Some("127.0.0.1:42000".parse().unwrap());
            assert_eq!(status(&router, first).await, StatusCode::FORBIDDEN);
            let second: Headers = &[
                ("host", "127.0.0.1:42000"),
                ("origin", "http://127.0.0.1:42000"),
            ];
            assert_eq!(status(&router, second).await, StatusCode::OK);
        }

        /// The first line of the server's answer to `request`, sent raw so
        /// the test writes `Host` itself.
        async fn status_line(addr: SocketAddr, request: String) -> String {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).await.unwrap();
            line.trim_end().to_string()
        }

        #[tokio::test]
        async fn the_running_server_refuses_a_foreign_page_on_its_api_and_its_sockets() {
            let dir = tempfile::tempdir().unwrap();
            let server = EmbeddedServer::for_tests_listening_serial(
                chan_workspace::Library::open_at(dir.path().join("config.toml")).unwrap(),
            )
            .await;
            let addr = server.addr();
            let token = server.launcher_token();
            let own_host = addr.to_string();
            let own_origin = format!("http://{addr}");
            let api = |host: &str, origin: Option<&str>| {
                let origin = origin
                    .map(|o| format!("Origin: {o}\r\n"))
                    .unwrap_or_default();
                format!(
                    "GET /api/library/windows HTTP/1.1\r\nHost: {host}\r\n\
                     Authorization: Bearer {token}\r\n{origin}Connection: close\r\n\r\n"
                )
            };
            let socket = |origin: &str| {
                format!(
                    "GET /api/library/windows/watch?t={token} HTTP/1.1\r\nHost: {addr}\r\n\
                     Connection: Upgrade\r\nUpgrade: websocket\r\n\
                     Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                     Origin: {origin}\r\n\r\n"
                )
            };
            let ok = "HTTP/1.1 200 OK";
            let forbidden = "HTTP/1.1 403 Forbidden";
            assert_eq!(status_line(addr, api(&own_host, None)).await, ok);
            assert_eq!(
                status_line(addr, api(&own_host, Some(&own_origin))).await,
                ok
            );
            let foreign = api(&own_host, Some("http://127.0.0.1:1"));
            assert_eq!(status_line(addr, foreign).await, forbidden);
            let rebound = api(&format!("rebound.example:{}", addr.port()), None);
            assert_eq!(status_line(addr, rebound).await, forbidden);
            let upgraded = "HTTP/1.1 101 Switching Protocols";
            assert_eq!(status_line(addr, socket(&own_origin)).await, upgraded);
            assert_eq!(
                status_line(addr, socket("http://127.0.0.1:1")).await,
                forbidden
            );
        }
    }
}
