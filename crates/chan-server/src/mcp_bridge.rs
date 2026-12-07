//! In-process MCP server exposed over a local IPC transport.
//!
//! External agents connect through `chan __mcp-proxy`, which pipes stdio
//! through the bridge endpoint. The in-process MCP service borrows the
//! tenant's workspace through its cell resolver. Each tool reads the cell
//! as it runs, waiting in async code for any reset or import to install its
//! replacement, and only then takes a thread of the blocking pool for its
//! body: no thread of the pool waits for the cell. Requests waiting for the
//! cell, idle sessions and stalled response writes do not retain the
//! workspace; a request queued for a thread of the pool holds the workspace
//! it resolved, as a running body does; a cleared cell answers "workspace is
//! closed".
//!
//! Transport: the bridge reuses the control socket's cross-platform
//! [`transport`](crate::control_socket::transport) module -- a Unix-domain
//! socket on unix, a named pipe on Windows -- so MCP is reachable on both.
//! `chan_llm::mcp::Server::serve_io` is generic over `AsyncRead + AsyncWrite`,
//! so the platform-specific stream halves plug straight in with no chan-llm
//! change.
//!
//! Lifetime: `build_app` starts the bridge and keeps its `BridgeHandle` in
//! the tenant keepalive. Unmount gives tenant tasks up to five seconds of
//! shutdown grace, then drops the keepalive, aborting the accept loop and its
//! owned sessions before the host waits for workspace release. Dropping a
//! session cancels its requests. A peer transport close without a cancel
//! notification first gives rmcp up to five seconds to drain responses.
//! JSON tool bodies stop at their next walked entry, report file or search
//! seed after their flag is set; dropping the request future also sets it.
//! A seed includes all its hops. Work between checks, individual blocking
//! calls and lock waits can retain the workspace; chan-llm's design document
//! describes those cancellation boundaries.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rand::RngCore;
use tokio::task::{JoinHandle, JoinSet};

use crate::control_socket::transport;

/// Pick a unique IPC endpoint path in a validated Unix runtime directory or `/tmp/chan-control-<uid>`, or a named pipe on Windows.
pub fn pick_socket_path() -> PathBuf {
    pick_named_socket_path("mcp")
}

fn random_suffix() -> String {
    let mut bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// macOS caps `sun_path` at 104 bytes, so the suffix and the fixed private `/tmp/chan-control-<uid>` fallback keep the full path short. On Windows a named pipe is `\\.\pipe\chan-<name>-<pid>-<8 hex>`.
#[cfg(unix)]
pub(crate) fn pick_named_socket_path(name: &str) -> PathBuf {
    unix_socket_dir().join(format!(
        "chan-{name}-{}-{}.sock",
        std::process::id(),
        random_suffix()
    ))
}

#[cfg(unix)]
fn xdg_runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

#[cfg(unix)]
pub(crate) fn unix_socket_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = TEST_SOCKET_DIR.get() {
        return dir.clone();
    }
    let xdg = xdg_runtime_dir();
    unix_socket_dir_from(xdg.as_deref(), Path::new("/tmp"))
}

// Only isolated diagnostic children set this; the real bind still validates it.
#[cfg(all(test, unix))]
pub(crate) static TEST_SOCKET_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

#[cfg(unix)]
fn unix_socket_dir_from(xdg: Option<&Path>, fallback_root: &Path) -> PathBuf {
    let fallback = chan_shell::control_socket_fallback_dir_at(fallback_root);
    if let Some(dir) = xdg {
        match chan_shell::validate_control_socket_dir(dir) {
            Ok(()) => return dir.to_path_buf(),
            Err(err) => tracing::warn!(
                "local socket directory {} rejected: {err}; using {}",
                dir.display(),
                fallback.display()
            ),
        }
    }
    if let Err(err) = chan_shell::ensure_control_socket_dir(&fallback) {
        tracing::warn!(
            "local socket fallback directory {} rejected: {err}",
            fallback.display()
        );
    }
    fallback
}

#[cfg(windows)]
pub(crate) fn pick_named_socket_path(name: &str) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\chan-{name}-{}-{}",
        std::process::id(),
        random_suffix()
    ))
}

/// Connect stdio to a running chan-server MCP endpoint. Used by the
/// `chan __mcp-proxy` and `chan-desktop __mcp-proxy` hidden commands.
pub async fn run_stdio_proxy(socket: PathBuf) -> std::io::Result<()> {
    use tokio::io::{stdin, stdout};

    let client = connect_mcp(&socket).await?;
    let (mut read_sock, mut write_sock) = client.into_split();
    let mut stdin = stdin();
    let mut stdout = stdout();
    let to_socket = tokio::io::copy(&mut stdin, &mut write_sock);
    let from_socket = tokio::io::copy(&mut read_sock, &mut stdout);
    tokio::select! {
        r = to_socket => {
            r?;
        }
        r = from_socket => {
            r?;
        }
    }
    Ok(())
}

/// Connect to the MCP endpoint. On unix a stale configured socket falls back
/// to a live `chan-mcp-*.sock` sibling (a server that re-minted its path);
/// named pipes are not filesystem nodes, so Windows just connects.
#[cfg(unix)]
async fn connect_mcp(socket: &Path) -> std::io::Result<transport::Client> {
    connect_mcp_in(socket, mcp_socket_fallback_dirs(socket)).await
}

#[cfg(not(unix))]
async fn connect_mcp(socket: &Path) -> std::io::Result<transport::Client> {
    transport::connect(socket).await
}

#[cfg(unix)]
async fn connect_mcp_in<I, P>(socket: &Path, fallback_dirs: I) -> std::io::Result<transport::Client>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    match connect_owner_socket(socket).await {
        Ok(client) => Ok(client),
        Err(primary) if should_try_mcp_socket_fallback(&primary) => {
            for candidate in mcp_socket_fallback_candidates_in(fallback_dirs, socket) {
                if let Ok(client) = connect_owner_socket(&candidate).await {
                    tracing::warn!(
                        configured = %socket.display(),
                        fallback = %candidate.display(),
                        "configured MCP socket is stale; using live fallback"
                    );
                    return Ok(client);
                }
            }
            Err(primary)
        }
        Err(primary) => Err(primary),
    }
}

#[cfg(unix)]
async fn connect_owner_socket(socket: &Path) -> std::io::Result<transport::Client> {
    let dir = socket
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("MCP socket {} has no directory", socket.display()),
            )
        })?;
    chan_shell::validate_control_socket_dir(dir)?;
    crate::local_socket::owner_socket_metadata(socket, crate::local_socket::effective_uid())?;
    transport::connect(socket).await
}

#[cfg(unix)]
fn mcp_socket_fallback_dirs(socket: &Path) -> Vec<PathBuf> {
    let xdg = xdg_runtime_dir();
    mcp_socket_fallback_dirs_from(socket, xdg.as_deref(), Path::new("/tmp"))
}

/// Every directory a server may have bound its MCP socket in: the configured
/// socket's own, the runtime directory, and the private fallback a server
/// started without a usable runtime directory binds in. The list only names
/// them and creates nothing; the candidate search validates each directory
/// and skips one that is missing or unsafe.
#[cfg(unix)]
fn mcp_socket_fallback_dirs_from(
    socket: &Path,
    xdg: Option<&Path>,
    fallback_root: &Path,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(parent) = socket.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        push_unique_path(&mut dirs, parent.to_path_buf());
    }
    if let Some(dir) = xdg {
        push_unique_path(&mut dirs, dir.to_path_buf());
    }
    push_unique_path(
        &mut dirs,
        chan_shell::control_socket_fallback_dir_at(fallback_root),
    );
    dirs
}

#[cfg(unix)]
fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

#[cfg(unix)]
fn should_try_mcp_socket_fallback(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(unix)]
fn mcp_socket_fallback_candidates_in<I, P>(dirs: I, preferred: &Path) -> Vec<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    mcp_socket_fallback_candidates_for_uid(dirs, preferred, crate::local_socket::effective_uid())
}

#[cfg(unix)]
fn mcp_socket_fallback_candidates_for_uid<I, P>(
    dirs: I,
    preferred: &Path,
    euid: u32,
) -> Vec<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut out = Vec::new();
    let mut seen_dirs = Vec::new();
    for dir in dirs {
        let dir = dir.as_ref();
        if seen_dirs.iter().any(|seen| seen == dir) {
            continue;
        }
        seen_dirs.push(dir.to_path_buf());
        if chan_shell::validate_control_socket_dir(dir).is_err() {
            continue;
        }
        let read_dir = match std::fs::read_dir(dir) {
            Ok(read_dir) => read_dir,
            Err(_) => continue,
        };
        let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = read_dir
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let path = entry.path();
                if path == preferred {
                    return None;
                }
                let name = path.file_name()?.to_str()?;
                if !name.starts_with("chan-mcp-") || !name.ends_with(".sock") {
                    return None;
                }
                let metadata = crate::local_socket::owner_socket_metadata(&path, euid).ok()?;
                let modified = metadata
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                Some((modified, path))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        out.extend(candidates.into_iter().map(|(_, path)| path));
    }
    out
}

/// Bridge handle returned from `start`. Drop = abort the accept loop and sessions
/// and (on unix) unlink the socket file; a Windows named pipe is reclaimed
/// by the OS once the last handle drops. The tenant keepalive owns this handle
/// and drops it during unmount, before the workspace-release wait.
pub struct BridgeHandle {
    socket_path: PathBuf,
    accept_loop: Option<JoinHandle<()>>,
    #[cfg(all(test, unix))]
    accepted: Arc<tokio::sync::Semaphore>,
}

impl BridgeHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        if let Some(h) = self.accept_loop.take() {
            h.abort();
        }
        // Unix sockets are filesystem nodes that must be unlinked; a Windows
        // named pipe has no path node and is reclaimed by the OS.
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Bind the endpoint and spawn an accept loop. Each accepted connection
/// gets a fresh `chan_llm::mcp::Server` with the tenant workspace resolver.
/// Only a running tool invokes the resolver, so session admission does not
/// wait on a workspace swap or retain a workspace snapshot.
pub fn start<DF, Resolved>(socket_path: PathBuf, workspace_for: DF) -> std::io::Result<BridgeHandle>
where
    DF: Fn() -> Resolved + Send + Sync + 'static,
    Resolved: std::future::Future<Output = Option<Arc<chan_workspace::Workspace>>> + Send + 'static,
{
    #[cfg(unix)]
    {
        let dir = socket_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("MCP socket {} has no directory", socket_path.display()),
                )
            })?;
        chan_shell::validate_control_socket_dir(dir)?;
    }
    let mut listener = transport::bind(&socket_path)?;
    let workspace_for = Arc::new(workspace_for);
    #[cfg(all(test, unix))]
    let accepted = Arc::new(tokio::sync::Semaphore::new(0));
    #[cfg(all(test, unix))]
    let acceptance = accepted.clone();

    let accept_loop = tokio::spawn(async move {
        let mut sessions = JoinSet::new();
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = sessions.join_next(), if !sessions.is_empty() => continue,
            };
            let conn = match accepted {
                Ok(conn) => conn,
                Err(e) => {
                    tracing::warn!("mcp bridge accept: {e}");
                    // Brief pause so a transient error doesn't spin
                    // a tight CPU loop; the listener stays alive.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            let resolver = workspace_for.clone();
            let server = chan_llm::mcp::Server::from_async_resolver(move || resolver());
            sessions.spawn(async move {
                let (read, write) = conn.into_split();
                if let Err(e) = server.serve_io(read, write).await {
                    tracing::debug!("mcp bridge session: {e}");
                }
            });
            #[cfg(all(test, unix))]
            acceptance.add_permits(1);
        }
    });

    Ok(BridgeHandle {
        socket_path,
        accept_loop: Some(accept_loop),
        #[cfg(all(test, unix))]
        accepted,
    })
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// The bound on a test body and on each wait in it for a release the
    /// test does not cause itself. A green run ends every such wait by the
    /// order of its events, long before this; the client that could hold
    /// the workspace stays connected throughout, so a session that keeps
    /// the workspace keeps it until this runs out, red and not hung. How
    /// long the release takes on a loaded host is not measured.
    const HANG_GUARD: Duration = Duration::from_secs(60);

    /// Wait, at most half the hang guard, for the workspace behind `weak` to
    /// be let go: no owner left and its writer lock free. How long after
    /// `from` that was, or `None` when it never was.
    async fn let_go_since(
        weak: &std::sync::Weak<chan_workspace::Workspace>,
        lock_dir: &Path,
        from: std::time::Instant,
    ) -> Option<Duration> {
        tokio::time::timeout(HANG_GUARD / 2, async {
            while weak.strong_count() != 0 || !chan_workspace::lock::is_free(lock_dir) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .ok()
        .map(|()| from.elapsed())
    }

    fn private_tempdir() -> std::io::Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    #[test]
    fn absent_xdg_creates_and_uses_an_owner_only_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let root = private_tempdir().unwrap();
        let dir = unix_socket_dir_from(None, root.path());
        assert_eq!(
            dir,
            root.path().join(format!(
                "chan-control-{}",
                rustix::process::geteuid().as_raw()
            ))
        );
        assert_eq!(
            std::fs::symlink_metadata(&dir)
                .expect("fallback directory was not created")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[test]
    fn invalid_xdg_uses_the_owner_only_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let root = private_tempdir().unwrap();
        let xdg = root.path().join("unsafe-xdg");
        std::fs::create_dir(&xdg).unwrap();
        std::fs::set_permissions(&xdg, std::fs::Permissions::from_mode(0o777)).unwrap();
        let dir = unix_socket_dir_from(Some(&xdg), root.path());
        assert_ne!(dir, xdg, "selected a writable XDG directory");
        assert!(dir.starts_with(root.path()));
        assert_eq!(
            std::fs::symlink_metadata(&dir)
                .expect("fallback directory was not created")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[tokio::test]
    async fn rejected_fallback_does_not_bind_an_endpoint() {
        use std::os::unix::fs::PermissionsExt;

        let root = private_tempdir().unwrap();
        let fallback = chan_shell::control_socket_fallback_dir_at(root.path());
        std::fs::create_dir(&fallback).unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o777)).unwrap();
        let selected = unix_socket_dir_from(None, root.path());
        assert_eq!(selected, fallback);
        let socket = selected.join("chan-mcp-refused.sock");
        let error = match start(socket.clone(), || async { None }) {
            Ok(_) => panic!("bound an MCP endpoint in an unsafe fallback"),
            Err(error) => error,
        };
        assert!(error.to_string().contains(&fallback.display().to_string()));
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn systemd_style_xdg_directory_is_used_without_fallback() {
        let xdg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        assert_eq!(
            unix_socket_dir_from(Some(xdg.path()), root.path()),
            xdg.path()
        );
        let path = xdg.path().join("chan-control-systemd.sock");
        let _listener = start(path.clone(), || async { None }).unwrap();
        assert!(path.exists());
    }

    async fn read_rpc<R: tokio::io::AsyncBufRead + Unpin>(read: &mut R) -> serde_json::Value {
        let mut line = String::new();
        assert_ne!(read.read_line(&mut line).await.unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    }

    async fn bridge_call_during_workspace_swap(import: bool) {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        tokio::time::timeout(HANG_GUARD, async {
            let config = private_tempdir().unwrap();
            let root = private_tempdir().unwrap();
            let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.write_text("live.md", "original").unwrap();
            workspace.stop_open_recovery();
            let weak = Arc::downgrade(&workspace);
            let serve = chan_library::ServeConfig {
                addr: ([127, 0, 0, 1], 0).into(), prefix: "/workspace".into(),
                no_token: true, idle_timeout: None, open_browser: false,
                search_aggression: None, verbose: false, settings_disabled: false,
            };
            let mut artifacts = crate::build_app(library, workspace, &serve,
                Default::default(), chan_library::UnserveMode::Unsupported, None).await.unwrap();
            artifacts.tasks.shutdown().await;
            drop(artifacts.mcp_bridge.take());
            let state = artifacts.state.clone();
            let workspace = state.try_workspace().unwrap();
            let archive_dir = private_tempdir().unwrap();
            let archive = if import {
                let path = archive_dir.path().join("metadata.tar.zst");
                state.library.export_metadata_archive(&state.workspace_root, &path,
                    chan_workspace::MetadataExportOptions { chan_version: "test".into() }).unwrap();
                Some(std::fs::read(path).unwrap())
            } else {
                None
            };
            let doc = state.doc_sessions.attach(&workspace, "live.md", "window", None).await.unwrap();
            doc.session().apply_replace("writer", "flushed content").unwrap();
            drop(workspace);
            let resolver_cell = state.workspace_cell.clone();
            let probe = Arc::new(std::sync::Mutex::new(None));
            let resolver_probe = probe.clone();
            let bridge = start(pick_socket_path(), move || {
                if let Some(entered) = resolver_probe.lock().unwrap().take() {
                    let entered: tokio::sync::oneshot::Sender<()> = entered;
                    entered.send(()).unwrap();
                }
                let cell = Arc::clone(&resolver_cell);
                async move { cell.read().await.as_ref().map(|cell| cell.workspace.clone()) }
            }).unwrap();
            let client = tokio::net::UnixStream::connect(bridge.socket_path()).await.unwrap();
            let (read, mut write) = client.into_split();
            let mut read = BufReader::new(read);
            let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                    "clientInfo": {"name": "swap-test", "version": "0"}}});
            write.write_all(format!("{initialize}\n").as_bytes()).await.unwrap();
            assert_eq!(read_rpc(&mut read).await["result"]["serverInfo"]["name"], "chan");
            write.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n").await.unwrap();
            assert_eq!(read_rpc(&mut read).await["id"], 2);
            let (entered, entry) = tokio::sync::oneshot::channel();
            *probe.lock().unwrap() = Some(entered);
            let (flushing, mut flush_started) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            crate::routes::install_test_session_close_gate(&state.workspace_root, flushing, released);
            let app = axum::Router::new()
                .route("/reset", axum::routing::post(crate::routes::api_storage_reset))
                .route("/import", axum::routing::post(crate::routes::api_metadata_import))
                .with_state(state.clone());
            let request = || if let Some(archive) = &archive {
                let mut body = b"--import\r\nContent-Disposition: form-data; name=\"rescan\"\r\n\r\nfalse\r\n--import\r\nContent-Disposition: form-data; name=\"file\"; filename=\"metadata.tar.zst\"\r\n\r\n".to_vec();
                body.extend_from_slice(archive);
                body.extend_from_slice(b"\r\n--import--\r\n");
                Request::post("/import").header("content-type", "multipart/form-data; boundary=import")
                    .body(Body::from(body)).unwrap()
            } else {
                Request::post("/reset").header("content-type", "application/json")
                    .body(Body::from(r#"{"mode":"workspace"}"#)).unwrap()
            };
            // The swap answers busy before its session close while another
            // owner holds the workspace (the tasks `build_app` started wind
            // down on this runtime, and one can take a reference after the
            // route's count), and a client retries that answer. The gate
            // stays installed until an attempt reaches the close. How many
            // busy answers come first is how long those tasks take to wind
            // down, which a loaded host stretches; only a swap that never
            // reaches its close, busy for half the hang guard, is red.
            let retrying_until = tokio::time::Instant::now() + HANG_GUARD / 2;
            let mut retries = 0;
            let swapping = loop {
                let mut swapping = tokio::spawn(app.clone().oneshot(request()));
                tokio::select! {
                    biased;
                    started = &mut flush_started => {
                        started.unwrap();
                        break swapping;
                    }
                    answer = &mut swapping => {
                        let status = answer.unwrap().unwrap().status();
                        assert!(
                            status == StatusCode::CONFLICT
                                && tokio::time::Instant::now() < retrying_until,
                            "the swap answered {status} before its session close after {retries} retries"
                        );
                        retries += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            };
            assert!(state.workspace_cell.try_read().is_err());
            assert_eq!(weak.strong_count(), 1);
            let request = serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "read_file", "arguments": {"path": "live.md"}}});
            write.write_all(format!("{request}\n").as_bytes()).await.unwrap();
            let early_reply = tokio::select! {
                entered = entry => { entered.unwrap(); None },
                reply = read_rpc(&mut read) => Some(reply),
            };
            assert_eq!(weak.strong_count(), 1);
            release.send(()).unwrap();
            let response = swapping.await.unwrap().unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(state.try_workspace().is_ok(), "swap left the tenant without a workspace");
            let first_reply = match early_reply {
                Some(reply) => reply,
                None => read_rpc(&mut read).await,
            };
            let request = serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {"name": "read_file", "arguments": {"path": "live.md"}}});
            write.write_all(format!("{request}\n").as_bytes()).await.unwrap();
            let second_reply = read_rpc(&mut read).await;
            for reply in [&first_reply, &second_reply] {
                let text = reply["result"]["content"][0]["text"].as_str()
                    .unwrap_or_else(|| panic!("bridge lost the replacement workspace: {reply}"));
                let value: serde_json::Value = serde_json::from_str(text).unwrap();
                assert_eq!(value["content"], "flushed content", "tool bypassed the flush window: {reply}");
            }
            assert_eq!(weak.strong_count(), 0);
            drop(bridge);
            if let Some(cell) = artifacts.workspace_cell.write().await.take() {
                cell.indexer.cancel();
                cell.workspace.stop_open_recovery();
            };
        })
        .await
        .expect("the test body did not end within its hang guard");
    }

    #[tokio::test]
    async fn mcp_reset_flush_waits_for_the_replacement_workspace() {
        bridge_call_during_workspace_swap(false).await;
    }

    #[tokio::test]
    async fn mcp_import_flush_waits_for_the_replacement_workspace() {
        bridge_call_during_workspace_swap(true).await;
    }

    /// How many times an MCP release pin times its release beside the
    /// client, each in turn with the same release where no session can
    /// reach the workspace; it compares the fastest release with the median
    /// control.
    const RELEASE_PAIRS: usize = 5;

    /// An initialized MCP session that stays connected and idle keeps no
    /// owner of the workspace cell: the workspace is let go as soon as the
    /// cell drops it, at the pace of the same workspace let go where no
    /// session can reach it. Each turn connects a session of its own while
    /// the cell holds the workspace, so a session that pins what it found
    /// pins it in every turn.
    #[tokio::test]
    async fn mcp_idle_initialized_session_does_not_pin_the_workspace_cell() {
        use crate::doc_sessions::held_cell;
        tokio::time::timeout(HANG_GUARD, async {
            let config = private_tempdir().unwrap();
            let root = private_tempdir().unwrap();
            let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let cell = Arc::new(std::sync::Mutex::new(None::<Arc<chan_workspace::Workspace>>));
            let bridge_cell = cell.clone();
            let handle = start(pick_socket_path(), move || {
                std::future::ready(bridge_cell.lock().unwrap().clone())
            })
            .unwrap();
            let mut released = Vec::new();
            let mut controls = Vec::new();
            for _ in 0..RELEASE_PAIRS {
                let unreached = library.open_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&unreached);
                let lock_dir = unreached.paths().lock.clone();
                let dropped = std::time::Instant::now();
                drop(unreached);
                controls.push(
                    let_go_since(&weak, &lock_dir, dropped)
                        .await
                        .expect("fixture: a workspace no session reaches was not let go"),
                );

                let workspace = library.open_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&workspace);
                let lock_dir = workspace.paths().lock.clone();
                *cell.lock().unwrap() = Some(workspace);
                let client = tokio::net::UnixStream::connect(handle.socket_path()).await.unwrap();
                let (read, mut write) = client.into_split();
                let mut read = BufReader::new(read);
                let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                        "clientInfo": {"name": "cell-lifetime-test", "version": "0"}}});
                write.write_all(format!("{initialize}\n").as_bytes()).await.unwrap();
                let mut reply = String::new();
                read.read_line(&mut reply).await.unwrap();
                let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
                assert_eq!(reply["result"]["serverInfo"]["name"], "chan");
                write.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n").await.unwrap();
                let mut reply = String::new();
                read.read_line(&mut reply).await.unwrap();
                assert_eq!(serde_json::from_str::<serde_json::Value>(&reply).unwrap()["id"], 2);
                // The client stays connected and idle until after this wait,
                // so a session that pins the workspace pins it past the guard.
                let dropped = std::time::Instant::now();
                drop(cell.lock().unwrap().take());
                released.push(
                    let_go_since(&weak, &lock_dir, dropped)
                        .await
                        .expect("idle MCP session retains the workspace cell's owner"),
                );
                drop((read, write));
            }
            let (released, control) = (held_cell::fastest(released), held_cell::median(controls));
            assert!(
                held_cell::at_the_controls_pace(released, control),
                "an idle MCP session kept the workspace cell's owner: it was let go \
                 {released:?} after the cell at the fastest, against {control:?} with no session"
            );
            let _reopened = library.open_workspace(root.path()).unwrap();
            drop(handle);
        })
        .await
        .expect("the test body did not end within its hang guard");
    }

    /// Dropping the bridge's handle, as unmount does, lets go of a silent
    /// client's workspace: the client stays connected and says nothing, and
    /// the workspace is let go at the pace of the same unmount with no
    /// client, timed in turn with it.
    #[tokio::test]
    async fn mcp_unmount_releases_a_silent_clients_workspace() {
        use crate::doc_sessions::held_cell;
        let config = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let mut released = Vec::new();
        let mut controls = Vec::new();
        for _ in 0..RELEASE_PAIRS {
            // Each pair has its own hang guard; setup and release work from
            // earlier pairs must not consume a later pair's guard.
            let (release, control) = tokio::time::timeout(HANG_GUARD, async {
                let unreached = library.open_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&unreached);
                let lock_dir = unreached.paths().lock.clone();
                let handle = start(pick_socket_path(), move || {
                    std::future::ready(Some(unreached.clone()))
                })
                .unwrap();
                let unmounted = std::time::Instant::now();
                drop(handle);
                let control = let_go_since(&weak, &lock_dir, unmounted)
                    .await
                    .expect("fixture: an unmount with no client kept its workspace");

                let workspace = library.open_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&workspace);
                let lock_dir = workspace.paths().lock.clone();
                let handle = start(pick_socket_path(), move || {
                    std::future::ready(Some(workspace.clone()))
                })
                .unwrap();
                let client = tokio::net::UnixStream::connect(handle.socket_path())
                    .await
                    .unwrap();
                handle.accepted.acquire().await.unwrap().forget();
                // The silent client stays connected until after this wait, so
                // a session the unmount does not stop keeps the workspace
                // past the guard.
                let unmounted = std::time::Instant::now();
                drop(handle);
                let Some(release) = let_go_since(&weak, &lock_dir, unmounted).await else {
                    panic!(
                        "MCP client retains {} workspace handles",
                        weak.strong_count()
                    );
                };
                drop(client);
                (release, control)
            })
            .await
            .expect("the unmount probe pair did not end within its hang guard");
            released.push(release);
            controls.push(control);
        }
        let (released, control) = (held_cell::fastest(released), held_cell::median(controls));
        assert!(
            held_cell::at_the_controls_pace(released, control),
            "the unmount let a silent client's workspace go {released:?} after it at \
             the fastest, against {control:?} with no client"
        );
        let _reopened = library.open_workspace(root.path()).unwrap();
    }

    // Dropping the bridge's handle, as unmount does, cancels the requests of
    // its sessions: a tool body already running stops at its next walked
    // entry and drops its workspace.
    #[tokio::test]
    async fn mcp_unmount_stops_a_running_tool_body_inside_its_walk() {
        tokio::time::timeout(HANG_GUARD, async {
            let config = private_tempdir().unwrap();
            let root = private_tempdir().unwrap();
            let library =
                chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.stop_open_recovery();
            workspace.create_dir("notes").unwrap();
            workspace.write_text("notes/a.md", "a").unwrap();
            let weak = Arc::downgrade(&workspace);
            let lock_dir = workspace.paths().lock.clone();
            let mut hold = chan_llm::mcp::test_hooks::arm_tool_hold(workspace.root().to_path_buf());
            let resolver = weak.clone();
            let handle = start(pick_socket_path(), move || {
                std::future::ready(resolver.upgrade())
            })
            .unwrap();
            let client = tokio::net::UnixStream::connect(handle.socket_path())
                .await
                .unwrap();
            let (read, mut write) = client.into_split();
            let mut read = BufReader::new(read);
            let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                    "clientInfo": {"name": "unmount-cancel-test", "version": "0"}}});
            write
                .write_all(format!("{initialize}\n").as_bytes())
                .await
                .unwrap();
            assert_eq!(
                read_rpc(&mut read).await["result"]["serverInfo"]["name"],
                "chan"
            );
            let call = serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "list_files", "arguments": {"prefix": "notes"}}});
            write
                .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
                .await
                .unwrap();
            write
                .write_all(format!("{call}\n").as_bytes())
                .await
                .unwrap();
            let cancel = hold.entered().await;
            drop(handle);
            // The body stays held inside its walk until the token is seen,
            // so the cancel has to reach it while it runs.
            tokio::time::timeout(HANG_GUARD / 3, async {
                while !cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("unmount did not reach the running request's token");
            hold.release();
            assert_eq!(hold.answered().await, Err("request cancelled".to_string()));
            assert_eq!(
                weak.strong_count(),
                1,
                "the stopped body kept its workspace"
            );
            drop(workspace);
            tokio::time::timeout(HANG_GUARD / 3, async {
                while weak.strong_count() != 0 || !chan_workspace::lock::is_free(&lock_dir) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the workspace was not released after the body stopped");
        })
        .await
        .expect("the test body did not end within its hang guard");
    }

    struct SocketObservingBuilder(tokio::sync::mpsc::UnboundedSender<PathBuf>);

    #[async_trait::async_trait]
    impl chan_library::TenantBuilder for SocketObservingBuilder {
        async fn build_workspace(
            &self,
            library: chan_workspace::Library,
            workspace: Arc<chan_workspace::Workspace>,
            config: &chan_library::ServeConfig,
            desktop: chan_library::desktop_window_ops::DesktopBridge,
            unserve: chan_library::UnserveMode,
            control_identity: Option<String>,
        ) -> Result<chan_library::TenantArtifacts, chan_library::Error> {
            let artifacts = crate::build_app(
                library,
                workspace,
                config,
                desktop,
                unserve,
                control_identity,
            )
            .await?;
            self.0
                .send(
                    artifacts
                        .mcp_bridge
                        .as_ref()
                        .unwrap()
                        .socket_path()
                        .to_path_buf(),
                )
                .unwrap();
            Ok(crate::into_tenant_artifacts(artifacts))
        }

        async fn build_terminal(
            &self,
            _library: chan_workspace::Library,
            _config: &chan_library::ServeConfig,
            _desktop: chan_library::desktop_window_ops::DesktopBridge,
            _unserve: chan_library::UnserveMode,
            _options: chan_library::TerminalTenantOptions,
            _control_identity: Option<String>,
        ) -> Result<chan_library::TenantArtifacts, chan_library::Error> {
            unreachable!("workspace-only test")
        }
    }

    #[tokio::test]
    async fn mcp_unmount_closes_hosted_sessions_before_waiting_for_the_flock() {
        tokio::time::timeout(HANG_GUARD, async {
            let config = private_tempdir().unwrap();
            let root = private_tempdir().unwrap();
            let library =
                chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let (sockets, mut socket_rx) = tokio::sync::mpsc::unbounded_channel();
            let host = Arc::new(chan_library::WorkspaceHost::new(
                library,
                Arc::new(SocketObservingBuilder(sockets)),
            ));
            // A close whose teardown is still held at its budget answers
            // that the workspace is still releasing, which is how a close
            // that waits on the MCP client's flock reads here: that client
            // stays connected through the close. The budget is set past any
            // teardown's cost on a loaded host, so only that wait reaches it.
            // The ordering in the name is read as "completes inside the
            // release budget with the client connected".
            host.test_set_shutdown_release_budget(HANG_GUARD / 4);
            let serve = chan_library::ServeConfig {
                addr: ([127, 0, 0, 1], 0).into(),
                prefix: "/workspace".into(),
                no_token: true,
                idle_timeout: None,
                open_browser: false,
                search_aggression: None,
                verbose: false,
                settings_disabled: false,
            };
            host.open_registered_workspace(root.path(), serve.clone())
                .await
                .unwrap();
            for initialized in [false, true] {
                let socket = socket_rx.recv().await.unwrap();
                let workspace = host.live_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&workspace);
                let lock_dir = workspace.paths().lock.clone();
                let mut client = tokio::net::UnixStream::connect(socket).await.unwrap();
                let initialize = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": {"name": "close-test", "version": "0"}
                    }
                });
                client.write_all(format!("{initialize}\n").as_bytes()).await.unwrap();
                let mut reply = String::new();
                BufReader::new(&mut client).read_line(&mut reply).await.unwrap();
                let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
                assert_eq!(reply["result"]["serverInfo"]["name"], "chan");
                if initialized {
                    client.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n").await.unwrap();
                    let mut reply = String::new();
                    BufReader::new(&mut client).read_line(&mut reply).await.unwrap();
                    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
                    assert_eq!(reply["id"], 2);
                    assert!(reply.get("result").is_some(), "{reply}");
                }
                drop(workspace);
                let close_started = std::time::Instant::now();
                let closed = host.close_workspace_for_root(root.path(), false).await;
                eprintln!(
                    "mcp_hosted_close initialized={initialized} elapsed_us={}",
                    close_started.elapsed().as_micros()
                );
                assert!(
                    matches!(&closed, Ok(outcome) if outcome.completed()),
                    "close waited for an MCP client's flock past its release budget: {closed:?}"
                );
                assert_eq!(weak.strong_count(), 0);
                assert!(chan_workspace::lock::is_free(&lock_dir));
                host.open_registered_workspace(root.path(), serve.clone())
                    .await
                    .unwrap();
                drop(client);
            }
            assert!(host
                .close_workspace_for_root(root.path(), false)
                .await
                .unwrap()
                .completed());
        })
        .await
        .expect("the test body did not end within its hang guard");
    }

    #[tokio::test]
    async fn proxy_connect_falls_back_to_live_socket_when_configured_socket_is_stale() {
        let dir = private_tempdir().unwrap();
        let preferred = dir.path().join("chan-mcp-stale.sock");
        let live = dir
            .path()
            .join(format!("chan-mcp-{}-fallback.sock", std::process::id()));
        let listener = tokio::net::UnixListener::bind(&live).unwrap();
        let accept = tokio::spawn(async move {
            let _ = listener.accept().await.unwrap();
        });

        let client = connect_mcp_in(&preferred, [dir.path()]).await.unwrap();
        drop(client);
        accept.await.unwrap();
    }

    #[test]
    fn fallback_candidates_require_owned_socket_nodes() {
        let dir = private_tempdir().unwrap();
        let preferred = dir.path().join("chan-mcp-stale.sock");
        let real = dir.path().join("chan-mcp-real.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real).unwrap();
        let file = dir.path().join("chan-mcp-file.sock");
        std::fs::write(&file, "not a socket").unwrap();
        let link = dir.path().join("chan-mcp-link.sock");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            mcp_socket_fallback_candidates_in([dir.path()], &preferred),
            vec![real]
        );
    }

    #[test]
    fn fallback_candidates_reject_a_different_owner_without_chown() {
        let dir = private_tempdir().unwrap();
        let preferred = dir.path().join("chan-mcp-stale.sock");
        let real = dir.path().join("chan-mcp-real.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        assert_eq!(
            mcp_socket_fallback_candidates_for_uid([dir.path()], &preferred, uid),
            vec![real.clone()]
        );
        assert_eq!(
            mcp_socket_fallback_candidates_for_uid([dir.path()], &preferred, uid ^ 1),
            Vec::<PathBuf>::new()
        );
    }

    #[tokio::test]
    async fn proxy_primary_requires_an_owned_socket_node() {
        let dir = private_tempdir().unwrap();
        let real = dir.path().join("chan-mcp-real.sock");
        let listener = tokio::net::UnixListener::bind(&real).unwrap();
        let link = dir.path().join("chan-mcp-link.sock");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let client = connect_mcp_in(&real, [dir.path()]).await.unwrap();
        let _ = listener.accept().await.unwrap();
        drop(client);
        let result = connect_mcp_in(&link, [dir.path()]).await;
        assert!(result.is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn proxy_connect_finds_a_fallback_server_from_a_valid_runtime_directory() {
        let xdg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let fallback = chan_shell::control_socket_fallback_dir_at(root.path());
        chan_shell::ensure_control_socket_dir(&fallback).unwrap();
        let live = fallback.join("chan-mcp-live.sock");
        let listener = tokio::net::UnixListener::bind(&live).unwrap();
        let accept = tokio::spawn(async move {
            let _ = listener.accept().await.unwrap();
        });

        let stale = xdg.path().join("chan-mcp-stale.sock");
        let dirs = mcp_socket_fallback_dirs_from(&stale, Some(xdg.path()), root.path());
        let client = connect_mcp_in(&stale, dirs).await.unwrap();
        drop(client);
        accept.await.unwrap();
    }

    #[test]
    fn fallback_dirs_name_the_configured_runtime_and_private_directories_once() {
        let root = private_tempdir().unwrap();
        let xdg = root.path().join("runtime");
        let fallback = chan_shell::control_socket_fallback_dir_at(root.path());
        let (configured, xdg, fallback) =
            (Path::new("/configured"), xdg.as_path(), fallback.as_path());
        let dirs = |socket_dir: &Path, xdg: Option<&Path>| {
            mcp_socket_fallback_dirs_from(&socket_dir.join("chan-mcp-old.sock"), xdg, root.path())
        };
        assert_eq!(dirs(configured, Some(xdg)), [configured, xdg, fallback]);
        assert_eq!(dirs(configured, None), [configured, fallback]);
        assert_eq!(dirs(xdg, Some(xdg)), [xdg, fallback]);
        assert_eq!(dirs(fallback, None), [fallback]);
        assert!(
            !fallback.exists(),
            "naming the directories created {}",
            fallback.display()
        );
    }
}
