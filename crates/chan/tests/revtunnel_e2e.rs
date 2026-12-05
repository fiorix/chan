//! End-to-end reverse tunnel (`cs tunnel`): spawn the real `chan devserver`
//! binary and drive every leg of the contract at its real boundary.
//!
//! One scenario walks the same four parties the feature has in production:
//!
//!   1. The DEVSERVER is the spawned binary, with a workspace mounted over the
//!      management API and a library window minted over `/api/library/windows`.
//!   2. The SPA is a plain WebSocket held on the tenant's `/ws?w=<window-id>`;
//!      the `tunnel_open` window_command is read off it, because that push is
//!      the real trigger path and skipping it would leave the fire-and-forget
//!      leg untested.
//!   3. The DESKTOP is `chan_revtunnel::client::open` called in-process with
//!      the devserver's base URL and bearer -- the same Tauri-free module
//!      chan-desktop calls, usable here because this host has no display
//!      server to run the GUI on.
//!   4. `cs tunnel` is a raw control-socket connection carrying one
//!      `ControlRequest::Tunnel` line (one spec, or a group of them) WITHOUT a
//!      half-close: the connection's lifetime is the tunnels', so dropping it
//!      is Ctrl-C.
//!
//! The sandbox/process plumbing mirrors tests/devserver_resilience.rs (fresh
//! `CHAN_HOME`/`HOME`/`XDG_RUNTIME_DIR` per test); helpers are copied, not
//! shared, so neither suite can destabilize the other.

#![cfg(unix)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chan_revtunnel::client::{ClientConfig, ControlError, TunnelHandle};
use chan_revtunnel::wire::{
    ControlFrame, StateAnswer, TunnelState, CONN_PATH, CONTROL_PATH, HALF_CLOSE_MARKER,
    MAX_DATA_FRAME_BYTES, STATE_PATH, TUNNEL_PARAM,
};
use chan_revtunnel::{parse_spec, Proto, SpecError, TunnelSpec};
use chan_shell::{ControlRequest, ControlResponse, TunnelSpecRequest};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

// The library compiles its test harness for its own tests alone, so the
// file of it that scrubs a child's environment is mounted here by path.
#[path = "../src/test_env/child_env.rs"]
mod child_env;

/// The built `chan` binary under test (Cargo points this at the target dir).
const CHAN: &str = env!("CARGO_BIN_EXE_chan");

/// Upper bound for every await in this suite. Generous enough for a loaded CI
/// box; a wait that outlives it panics with the step's name, because a hanging
/// tunnel test is worse than a failing one.
const WAIT: Duration = Duration::from_secs(12);

/// Await `fut` or panic naming the step that hung.
async fn within<T>(what: &str, fut: impl std::future::Future<Output = T>) -> T {
    match tokio::time::timeout(WAIT, fut).await {
        Ok(value) => value,
        Err(_) => panic!("timed out after {WAIT:?} waiting for {what}"),
    }
}

// ---------------------------------------------------------------------------
// Sandbox + process plumbing (mirrors devserver_resilience.rs).
// ---------------------------------------------------------------------------

/// Per-test sandbox: a redirected `HOME` and `XDG_RUNTIME_DIR`, plus a scratch
/// area for workspace roots. Dropping it removes everything.
struct Sandbox {
    chan_home: TempDir,
    home: TempDir,
    runtime: TempDir,
    scratch: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let runtime = tempfile::tempdir().expect("runtime tempdir");
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700))
            .expect("private runtime dir");
        Self {
            chan_home: tempfile::tempdir().expect("chan home tempdir"),
            home: tempfile::tempdir().expect("home tempdir"),
            runtime,
            scratch: tempfile::tempdir().expect("scratch tempdir"),
        }
    }

    /// Turn program status on in this sandbox's server config, so the case
    /// holds whatever the default is. A devserver reads the file when it
    /// builds a tenant, so this comes before the first mount.
    /// The sandbox's server config: program status on, so the status cases
    /// hold whatever the default is, and the host's live tunnel cap when a
    /// case needs one lower than the default. A devserver reads the file when
    /// it builds a tenant, so this comes before the first mount.
    fn write_server_config(&self, max_live: Option<usize>) {
        let mut config = String::from("[terminal]\nprogram_status = true\n");
        if let Some(max_live) = max_live {
            config.push_str(&format!("[tunnel]\nmax_live = {max_live}\n"));
        }
        std::fs::write(self.chan_home.path().join("server.toml"), config)
            .expect("write the sandbox's server config");
    }

    /// A fresh, empty workspace root under the scratch area, canonicalized
    /// because the devserver keys its registry (and its control-socket
    /// Identify answer) on the canonical path.
    fn workspace(&self, name: &str) -> PathBuf {
        let root = self.scratch.path().join(name);
        std::fs::create_dir_all(&root).expect("create workspace root");
        std::fs::canonicalize(&root).expect("canonicalize workspace root")
    }

    /// A `chan` command with ambient chan settings removed before applying
    /// the sandbox environment, including its isolated homes and handoff policy.
    fn command(&self) -> Command {
        let mut cmd = Command::new(CHAN);
        cmd.env_clear()
            .envs(child_env::scrubbed_process_env())
            .env("CHAN_HOME", self.chan_home.path())
            .env("HOME", self.home.path())
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("TMPDIR", self.runtime.path())
            .env("CHAN_NO_DESKTOP_HANDOFF", "1")
            .env("CHAN_NO_DEVSERVER_HANDOFF", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }
}

/// Drains a child's stdout+stderr in background threads into one transcript,
/// so the pipe buffers never fill (which would wedge the child).
#[derive(Clone)]
struct Transcript {
    lines: Arc<Mutex<Vec<String>>>,
    /// The drain threads, joined once the child has exited so a read after
    /// the exit sees every line the child wrote.
    readers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
}

/// How long the drain threads may take to reach EOF after the child has
/// exited. The child's pipes close with it, so they finish at once unless a
/// process it started still holds a pipe, which fails the test rather than
/// letting it read a partial transcript.
const READERS_AFTER_EXIT: Duration = Duration::from_secs(10);

impl Transcript {
    fn capture(child: &mut Child) -> Self {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(drain(out, lines.clone()));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(drain(err, lines.clone()));
        }
        Self {
            lines,
            readers: Arc::new(Mutex::new(readers)),
        }
    }

    /// Join the drain threads. Call only once the child has exited: until
    /// then its pipes stay open and the readers never finish.
    async fn join_readers(&self) {
        let deadline = Instant::now() + READERS_AFTER_EXIT;
        while !self
            .readers
            .lock()
            .unwrap()
            .iter()
            .all(std::thread::JoinHandle::is_finished)
        {
            assert!(
                Instant::now() < deadline,
                "the child exited but its output pipes stayed open for {READERS_AFTER_EXIT:?}: \
                 a process it started still holds them"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for reader in self.readers.lock().unwrap().drain(..) {
            reader.join().expect("a transcript reader panicked");
        }
    }

    fn find(&self, needle: &str) -> Option<String> {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .find(|line| line.contains(needle))
            .cloned()
    }

    fn dump(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }
}

fn drain<R: std::io::Read + Send + 'static>(
    reader: R,
    lines: Arc<Mutex<Vec<String>>>,
) -> std::thread::JoinHandle<()> {
    use std::io::BufRead;
    std::thread::spawn(move || {
        let buf = std::io::BufReader::new(reader);
        for line in buf.lines().map_while(Result::ok) {
            lines.lock().unwrap().push(line);
        }
    })
}

/// A spawned server process plus its captured output. Dropping it always
/// kills and reaps the child, so a panicking test never strands a server.
struct Server {
    child: Child,
    out: Transcript,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The devserver's own AddrInUse wording: the only startup failure worth
/// retrying on another port.
const PORT_IN_USE: &str = "the port is already in use";

/// How many ports a helper draws before giving up on the bind race.
const PORT_ATTEMPTS: usize = 5;

enum Startup {
    Listening(Server, SocketAddr),
    PortInUse,
    Failed(String),
}

/// Spawn `chan devserver` on `port` and wait for it to serve. A child that
/// dies is classified the moment it exits rather than at the ready deadline.
async fn start_devserver(sandbox: &Sandbox, port: u16) -> Startup {
    let mut child = sandbox
        .command()
        .arg("devserver")
        .arg("run")
        .args(["--bind", "127.0.0.1"])
        .args(["--port", &port.to_string()])
        .spawn()
        .expect("spawn chan devserver");
    let out = Transcript::capture(&mut child);
    let mut server = Server { child, out };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if server.out.find("listening on http://").is_some() {
            let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            wait_devserver_up(&http(), addr).await;
            return Startup::Listening(server, addr);
        }
        if server
            .child
            .try_wait()
            .expect("try_wait devserver")
            .is_some()
        {
            server.out.join_readers().await;
            let port_taken = server.out.find(PORT_IN_USE).is_some();
            return if port_taken {
                Startup::PortInUse
            } else {
                Startup::Failed(server.out.dump())
            };
        }
        if Instant::now() >= deadline {
            return Startup::Failed(server.out.dump());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Spawn `chan devserver` on a port the test has no opinion about, redrawing
/// the port when another process wins the bind race.
async fn spawn_devserver_on_free_port(sandbox: &Sandbox) -> (Server, SocketAddr) {
    let mut lost = Vec::new();
    for _ in 0..PORT_ATTEMPTS {
        let port = free_port();
        match start_devserver(sandbox, port).await {
            Startup::Listening(server, addr) => return (server, addr),
            Startup::PortInUse => lost.push(port),
            Startup::Failed(dump) => panic!("chan devserver never listened on {port}:\n{dump}"),
        }
    }
    panic!(
        "lost the bind race on {PORT_ATTEMPTS} ports ({lost:?}); the devserver \
         started every time, another process just got there first"
    );
}

fn devserver_token(server: &Server) -> String {
    let line = server
        .out
        .find("CHAN_DEVSERVER_TOKEN=")
        .unwrap_or_else(|| panic!("no devserver token marker:\n{}", server.out.dump()));
    line.rsplit("CHAN_DEVSERVER_TOKEN=")
        .next()
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

/// A loopback port that was free a moment ago, found by binding `:0` and
/// releasing it. Callers that must have exactly this port tolerate (or
/// legibly report) the rebind race.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind :0")
        .local_addr()
        .unwrap()
        .port()
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client")
}

/// Poll the unauthenticated info probe until the devserver answers.
async fn wait_devserver_up(client: &reqwest::Client, addr: SocketAddr) {
    let url = format!("http://{addr}/api/devserver/info");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().is_success() {
                return;
            }
        }
        if Instant::now() >= deadline {
            panic!("devserver /info never came up at {addr}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `POST /api/devserver/workspaces` -- mount `root`, returning its prefix.
async fn mount_workspace(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
    root: &Path,
) -> String {
    let url = format!("http://{addr}/api/devserver/workspaces");
    let body = serde_json::json!({ "path": root.to_string_lossy() }).to_string();
    let resp = client
        .post(&url)
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .expect("POST workspaces");
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    assert!(status.is_success(), "POST workspaces -> {status}: {text}");
    let value: serde_json::Value = serde_json::from_str(&text).expect("prefix json");
    value["prefix"].as_str().expect("prefix field").to_string()
}

// ---------------------------------------------------------------------------
// The tunnel rig: devserver + mounted workspace + minted window + the
// tenant's control socket, i.e. everything a `cs tunnel` needs around it.
// ---------------------------------------------------------------------------

/// The window record fields the harness attaches with.
struct MintedWindow {
    window_id: String,
    prefix: String,
    token: String,
}

/// `POST /api/library/windows` -- mint a workspace window the way the SPA
/// launcher does, returning the attach coordinates from the record.
async fn mint_workspace_window(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
    root: &Path,
) -> MintedWindow {
    let url = format!("http://{addr}/api/library/windows");
    let body = serde_json::json!({
        "kind": "workspace",
        "workspace_path": root.to_string_lossy(),
    })
    .to_string();
    let resp = client
        .post(&url)
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .expect("POST library window");
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "POST library window -> {status}: {text}"
    );
    let record: serde_json::Value = serde_json::from_str(&text).expect("window record json");
    let field = |name: &str| {
        record[name]
            .as_str()
            .unwrap_or_else(|| panic!("window record missing {name}: {record}"))
            .to_string()
    };
    let minted = MintedWindow {
        window_id: field("window_id"),
        prefix: field("prefix"),
        token: field("token"),
    };
    assert!(
        !minted.token.is_empty(),
        "a running workspace's window must carry a tenant token: {record}"
    );
    minted
}

/// The devserver's stable per-tenant control sockets in the sandbox runtime
/// dir (`chan-control-s<hash>.sock`), as full paths.
fn stable_control_sockets(runtime: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(runtime)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.starts_with("chan-control-s") && name.ends_with(".sock")
                        })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Find the mounted workspace tenant's control socket the way a shell cannot
/// (no `$CHAN_CONTROL_SOCKET` was exported into this test): Identify every
/// stable socket and match the canonical workspace root. The terminal
/// tenant's socket reports no root and is skipped.
async fn workspace_control_socket(runtime: &Path, root: &Path) -> PathBuf {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        for path in stable_control_sockets(runtime) {
            let reply = tokio::time::timeout(
                Duration::from_secs(5),
                chan_shell::send_control_request(&path, ControlRequest::Identify),
            )
            .await;
            let Ok(Ok(reply)) = reply else { continue };
            let Ok(identity) = serde_json::from_str::<chan_shell::Identity>(&reply) else {
                continue;
            };
            if identity.workspace_root.as_deref() == Some(root) {
                return path;
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "no stable control socket identified as workspace {} in {}",
                root.display(),
                runtime.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The fake SPA's event socket.
type SpaSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Everything one tunnel scenario runs against. The sandbox is held (never
/// read) so its tempdirs -- including the runtime dir carrying the control
/// socket -- outlive the scenario.
struct TunnelRig {
    _sandbox: Sandbox,
    server: Server,
    addr: SocketAddr,
    /// The devserver bearer: gates the management API, the launcher API, and
    /// (as the launcher bearer) the tunnel WebSocket legs the desktop dials.
    token: String,
    window: MintedWindow,
    control_socket: PathBuf,
}

impl TunnelRig {
    async fn new() -> Self {
        Self::start(None).await
    }

    /// A rig whose devserver admits at most `max_live` live tunnels.
    async fn with_max_live(max_live: usize) -> Self {
        Self::start(Some(max_live)).await
    }

    async fn start(max_live: Option<usize>) -> Self {
        let sandbox = Sandbox::new();
        sandbox.write_server_config(max_live);
        let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
        let token = devserver_token(&server);
        let client = http();
        let root = sandbox.workspace("tunnel-root");
        let _prefix = mount_workspace(&client, addr, &token, &root).await;
        let window = mint_workspace_window(&client, addr, &token, &root).await;
        let control_socket = workspace_control_socket(sandbox.runtime.path(), &root).await;
        Self {
            _sandbox: sandbox,
            server,
            addr,
            token,
            window,
            control_socket,
        }
    }

    /// Hold the tenant `/ws` tagged with the minted window id -- the SPA whose
    /// presence makes the window "connected" and whose frames carry the
    /// trigger. The per-tenant token rides `?t=` exactly as the browser's does.
    async fn connect_window_ws(&self) -> SpaSocket {
        let url = format!(
            "ws://{}{}/ws?w={}&t={}",
            self.addr, self.window.prefix, self.window.window_id, self.window.token
        );
        let (socket, _) = within("tenant /ws connect", tokio_tungstenite::connect_async(url))
            .await
            .unwrap_or_else(|e| panic!("tenant /ws refused: {e}\n{}", self.server.out.dump()));
        socket
    }

    /// Dial one launcher-level tunnel leg with the devserver bearer.
    async fn connect_tunnel_ws(&self, path_and_query: &str) -> SpaSocket {
        let url = format!("ws://{}{}", self.addr, path_and_query);
        let mut request = url
            .as_str()
            .into_client_request()
            .unwrap_or_else(|error| panic!("build tunnel WebSocket request {url}: {error}"));
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {}", self.token)
                .parse()
                .expect("devserver bearer header"),
        );
        let (socket, _) = within(
            "tunnel WebSocket connect",
            tokio_tungstenite::connect_async(request),
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "tunnel WebSocket {path_and_query} refused: {error}\n{}",
                self.server.out.dump()
            )
        });
        socket
    }

    /// Open a `cs tunnel` the way the CLI does on the wire: one request line,
    /// no half-close. Dropping the returned connection is Ctrl-C.
    async fn open_cs_tunnel(
        &self,
        proto: Proto,
        bind_addr: &str,
        desktop_port: u16,
        devserver_port: u16,
    ) -> CsTunnel {
        self.open_session_tunnel(None, proto, bind_addr, desktop_port, devserver_port)
            .await
    }

    async fn open_session_tunnel(
        &self,
        session_id: Option<&str>,
        proto: Proto,
        bind_addr: &str,
        desktop_port: u16,
        devserver_port: u16,
    ) -> CsTunnel {
        self.open_session_tunnels(
            session_id,
            proto,
            &[(bind_addr, desktop_port, devserver_port)],
        )
        .await
    }

    /// One `cs tunnel` of several specs, each `(bind_addr, desktop, devserver)`.
    async fn open_cs_tunnels(&self, specs: &[(&str, u16, u16)]) -> CsTunnel {
        self.open_session_tunnels(None, Proto::Tcp, specs).await
    }

    async fn open_session_tunnels(
        &self,
        session_id: Option<&str>,
        proto: Proto,
        specs: &[(&str, u16, u16)],
    ) -> CsTunnel {
        let stream = within(
            "control socket connect",
            UnixStream::connect(&self.control_socket),
        )
        .await
        .expect("connect tenant control socket");
        let (read, mut write) = stream.into_split();
        let request = ControlRequest::Tunnel {
            session_id: session_id.map(str::to_owned),
            window_id: self.window.window_id.clone(),
            proto,
            specs: specs
                .iter()
                .map(
                    |(bind_addr, desktop_port, devserver_port)| TunnelSpecRequest {
                        bind_addr: bind_addr.to_string(),
                        desktop_port: *desktop_port,
                        devserver_port: *devserver_port,
                    },
                )
                .collect(),
        };
        let mut line = serde_json::to_vec(&request).expect("encode tunnel request");
        line.push(b'\n');
        within("tunnel request write", write.write_all(&line))
            .await
            .expect("write tunnel request");
        CsTunnel {
            reader: BufReader::new(read),
            _write: write,
        }
    }

    async fn status_terminal(&self) -> StatusTerminal {
        let reply: Value = within(
            "create tunnel caller",
            http()
                .post(format!(
                    "http://{}{}/api/terminals",
                    self.addr, self.window.prefix
                ))
                .bearer_auth(&self.window.token)
                .json(
                    &json!({"name":"tunnel-caller", "window_id":self.window.window_id,
                    "command":"stty -echo; exec cat"}),
                )
                .send(),
        )
        .await
        .expect("create caller response")
        .error_for_status()
        .expect("create caller status")
        .json()
        .await
        .expect("create caller JSON");
        let id = reply["session"]
            .as_str()
            .expect("caller session id")
            .to_owned();
        let (socket, status) = self.attach_status(&id).await;
        assert_eq!(status["records"], json!([]), "new caller has no marks");
        StatusTerminal { id, socket, status }
    }

    async fn attach_status(&self, id: &str) -> (SpaSocket, Value) {
        let url = format!(
            "ws://{}{}/api/terminal/ws?session={id}&window_id={}&cols=80&rows=24&since=0&t={}",
            self.addr, self.window.prefix, self.window.window_id, self.window.token,
        );
        let (mut socket, _) = within(
            "caller terminal attach",
            tokio_tungstenite::connect_async(url),
        )
        .await
        .expect("caller terminal socket");
        let status = within("caller terminal prelude", async {
            let mut status = None;
            while let Some(frame) = socket.next().await {
                if let Message::Text(text) = frame.expect("terminal prelude frame") {
                    let frame: Value = serde_json::from_str(&text).expect("terminal JSON");
                    if frame["type"] == "session" {
                        assert_eq!(frame["id"], id, "attach must keep the real caller");
                        status = Some(frame["program_status"].clone());
                    }
                    if frame["type"] == "ready" {
                        return status.expect("status in authoritative session prelude");
                    }
                }
            }
            panic!("caller socket closed before ready");
        })
        .await;
        (socket, status)
    }

    async fn listed_status(&self, id: &str) -> Value {
        let reply = within(
            "list caller status",
            chan_shell::send_control_request(&self.control_socket, ControlRequest::TermList),
        )
        .await
        .expect("terminal list response");
        let payload: Value = serde_json::from_str(&reply).expect("terminal list JSON");
        payload["groups"]
            .as_object()
            .expect("list groups")
            .values()
            .flat_map(|rows| rows.as_array().expect("group rows"))
            .find(|row| row["session_id"] == id)
            .expect("real caller in list")["program_status"]
            .clone()
    }

    /// Play the desktop: read the trigger's fields and open the real client
    /// against the devserver, authenticated with the same bearer the desktop's
    /// connection record carries for a raw attach.
    async fn open_desktop(&self, trigger: &TriggerFrame) -> TunnelHandle {
        self.open_desktop_with_half_close(trigger, trigger.half_close)
            .await
    }

    async fn open_desktop_with_half_close(
        &self,
        trigger: &TriggerFrame,
        half_close: bool,
    ) -> TunnelHandle {
        self.try_open_desktop(trigger, half_close)
            .await
            .unwrap_or_else(|e| panic!("desktop client open failed: {e}"))
    }

    /// The desktop's answer to a trigger as the real client gives it: a bound
    /// listener, or the bind failure it reported to the devserver.
    async fn try_open_desktop(
        &self,
        trigger: &TriggerFrame,
        half_close: bool,
    ) -> Result<TunnelHandle, String> {
        let spec = TunnelSpec {
            proto: Proto::Tcp,
            bind_addr: trigger
                .bind_addr
                .parse()
                .unwrap_or_else(|e| panic!("trigger bind_addr {:?}: {e}", trigger.bind_addr)),
            desktop_port: trigger.desktop_port,
            devserver_port: trigger.devserver_port,
        };
        within(
            "desktop tunnel client open",
            chan_revtunnel::client::open(ClientConfig {
                base_ws_url: format!("ws://{}", self.addr),
                bearer: Some(self.token.clone()),
                cookie: None,
                origin: None,
                tunnel_id: trigger.tunnel_id.clone(),
                spec,
                half_close,
                connector: None,
                transport: None,
            }),
        )
        .await
    }

    /// The tunnel's state, as the phone apps ask it with a plain request.
    async fn tunnel_state(&self, tunnel_id: &str) -> TunnelState {
        let response = within(
            "tunnel state request",
            http()
                .get(format!(
                    "http://{}{STATE_PATH}?{TUNNEL_PARAM}={tunnel_id}",
                    self.addr
                ))
                .bearer_auth(&self.token)
                .send(),
        )
        .await
        .expect("tunnel state request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(reqwest::header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let body = response.bytes().await.expect("tunnel state body");
        serde_json::from_slice::<StateAnswer>(&body)
            .expect("a state answer")
            .state
    }

    /// A second app's refusal of the tunnel, as the phone apps send one.
    async fn refuse_as_a_second_app(&self, trigger: &TriggerFrame) -> Result<(), ControlError> {
        let spec = TunnelSpec {
            proto: Proto::Tcp,
            bind_addr: trigger.bind_addr.parse().unwrap(),
            desktop_port: trigger.desktop_port,
            devserver_port: trigger.devserver_port,
        };
        within(
            "second app refusal",
            chan_revtunnel::client::refuse(
                ClientConfig {
                    base_ws_url: format!("ws://{}", self.addr),
                    bearer: Some(self.token.clone()),
                    cookie: None,
                    origin: None,
                    tunnel_id: trigger.tunnel_id.clone(),
                    spec,
                    half_close: false,
                    connector: None,
                    transport: None,
                },
                "a second app's refusal",
            ),
        )
        .await
    }

    async fn open_raw_desktop(
        &self,
        trigger: &TriggerFrame,
        cs: &mut CsTunnel,
        conn_id: &str,
    ) -> (SpaSocket, SpaSocket) {
        let mut control = self
            .connect_tunnel_ws(&format!("{CONTROL_PATH}?tunnel={}", trigger.tunnel_id))
            .await;
        let ready = serde_json::to_string(&ControlFrame::Ready {
            bound: "127.0.0.1:1".to_string(),
        })
        .expect("encode ready frame");
        within(
            "raw desktop ready frame",
            control.send(Message::text(ready)),
        )
        .await
        .expect("send ready frame");
        cs.expect_ok("tunnel ready ack").await;

        let data = self
            .connect_tunnel_ws(&format!(
                "{CONN_PATH}?tunnel={}&conn={conn_id}&half_close=true",
                trigger.tunnel_id
            ))
            .await;
        (control, data)
    }
}

struct StatusTerminal {
    id: String,
    socket: SpaSocket,
    status: Value,
}

impl StatusTerminal {
    async fn checkpoint(&self, rig: &TunnelRig, label: &str) {
        let listed = rig.listed_status(&self.id).await;
        let (mut fresh, attached) = rig.attach_status(&self.id).await;
        assert_eq!(listed, self.status, "{label}: list matches live status");
        assert_eq!(attached, listed, "{label}: fresh attach matches list");
        for record in listed["records"].as_array().expect("status records") {
            assert_eq!(record["source"], "chan", "{label}: request source");
            assert_eq!(record["app"], "cs", "{label}: request app");
            assert!(record["id"].as_str().unwrap().starts_with("tunnel/"));
        }
        within("close fresh caller attach", fresh.close(None))
            .await
            .unwrap();
    }

    async fn expect_records(&mut self, rig: &TunnelRig, label: &str, expected: &[(&str, &str)]) {
        let expected: Vec<Value> = expected
            .iter()
            .map(|(state, msg)| json!([state, msg]))
            .collect();
        let project = |status: &Value| -> Vec<Value> {
            status["records"]
                .as_array()
                .expect("status records")
                .iter()
                .map(|row| json!([row["state"], row["msg"]]))
                .collect()
        };
        let deadline = tokio::time::Instant::now() + WAIT;
        while project(&self.status) != expected {
            let Ok(frame) = tokio::time::timeout_at(deadline, self.socket.next()).await else {
                break;
            };
            let frame = frame
                .expect("caller socket stays live")
                .expect("caller status frame");
            if let Message::Text(text) = frame {
                let frame: Value = serde_json::from_str(&text).expect("caller JSON");
                if frame["type"] == "program-status" {
                    self.status = frame["program_status"].clone();
                }
            }
        }
        assert_eq!(
            project(&self.status),
            expected,
            "{label}: caller status records"
        );
        self.checkpoint(rig, label).await;
    }

    async fn see_error(&mut self, rig: &TunnelRig) {
        within(
            "focus caller",
            self.socket.send(Message::text(
                json!({"type":"focus", "focused":true}).to_string(),
            )),
        )
        .await
        .unwrap();
        self.expect_records(rig, "seen tunnel error removed", &[])
            .await;
    }
}

/// The still-open `cs tunnel` control connection. Dropping it closes both
/// halves, which the server reads as the foreground command exiting.
struct CsTunnel {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    _write: tokio::net::unix::OwnedWriteHalf,
}

impl CsTunnel {
    /// Read one response line, bounded, naming the step on failure.
    async fn response(&mut self, what: &str) -> ControlResponse {
        let mut line = String::new();
        let n = within(what, self.reader.read_line(&mut line))
            .await
            .unwrap_or_else(|e| panic!("reading {what}: {e}"));
        assert!(n > 0, "control socket closed instead of answering {what}");
        serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("undecodable response for {what}: {e}: {line:?}"))
    }

    async fn expect_ok(&mut self, what: &str) -> String {
        match self.response(what).await {
            ControlResponse::Ok { message } => message,
            other => panic!("{what}: expected Ok, got {other:?}"),
        }
    }

    async fn expect_error(&mut self, what: &str) -> String {
        match self.response(what).await {
            ControlResponse::Error { message } => message,
            other => panic!("{what}: expected Error, got {other:?}"),
        }
    }

    /// The bounded wait's own line, which `cs` maps to exit 124.
    async fn expect_timeout(&mut self, what: &str) -> String {
        match self.response(what).await {
            ControlResponse::Timeout { message } => message,
            other => panic!("{what}: expected Timeout, got {other:?}"),
        }
    }

    /// The server hangs up after a terminal line; anything else is a hang or
    /// a stray extra response.
    async fn expect_eof(&mut self, what: &str) {
        let mut line = String::new();
        let n = within(what, self.reader.read_line(&mut line))
            .await
            .unwrap_or_else(|e| panic!("reading {what}: {e}"));
        assert_eq!(n, 0, "{what}: expected EOF, got line {line:?}");
    }

    /// Nothing may arrive for `quiet`: a line here would mean the tunnel died.
    async fn expect_silence(&mut self, quiet: Duration) {
        let mut line = String::new();
        match tokio::time::timeout(quiet, self.reader.read_line(&mut line)).await {
            Err(_) => {}
            Ok(Ok(0)) => panic!("control socket closed while the tunnel should be up"),
            Ok(Ok(_)) => {
                panic!("unexpected control response while the tunnel should be up: {line:?}")
            }
            Ok(Err(e)) => panic!("control socket read error while the tunnel should be up: {e}"),
        }
    }
}

/// The `tunnel_open` window_command as read off the tenant `/ws`.
struct TriggerFrame {
    window_id: String,
    tunnel_id: String,
    proto: String,
    bind_addr: String,
    desktop_port: u16,
    devserver_port: u16,
    half_close: bool,
}

/// Read frames until the `tunnel_open` window_command arrives, skipping the
/// roster and watch frames every `/ws` also carries.
async fn next_tunnel_open(socket: &mut SpaSocket) -> TriggerFrame {
    let deadline = Instant::now() + WAIT;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("no tunnel_open window_command arrived within {WAIT:?}"));
        let frame = tokio::time::timeout(remaining, socket.next())
            .await
            .unwrap_or_else(|_| panic!("no tunnel_open window_command arrived within {WAIT:?}"))
            .unwrap_or_else(|| panic!("tenant /ws closed before the tunnel_open arrived"))
            .expect("tenant /ws frame");
        let Message::Text(text) = frame else { continue };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text.as_str()) else {
            continue;
        };
        if value["type"] != "window_command" || value["command"] != "tunnel_open" {
            continue;
        }
        let text_field = |name: &str| {
            value[name]
                .as_str()
                .unwrap_or_else(|| panic!("tunnel_open missing {name}: {value}"))
                .to_string()
        };
        let port_field = |name: &str| {
            u16::try_from(
                value[name]
                    .as_u64()
                    .unwrap_or_else(|| panic!("tunnel_open missing {name}: {value}")),
            )
            .unwrap_or_else(|_| panic!("tunnel_open {name} out of range: {value}"))
        };
        return TriggerFrame {
            window_id: text_field("window_id"),
            tunnel_id: text_field("tunnel_id"),
            proto: text_field("proto"),
            bind_addr: text_field("bind_addr"),
            desktop_port: port_field("desktop_port"),
            devserver_port: port_field("devserver_port"),
            half_close: value["half_close"].as_bool().unwrap_or(false),
        };
    }
}

/// Nothing may trigger a listener for `quiet`: a `tunnel_open` here means a
/// refused command still reached the desktop.
async fn expect_no_tunnel_open(socket: &mut SpaSocket, quiet: Duration) {
    let deadline = Instant::now() + quiet;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return;
        };
        let Ok(frame) = tokio::time::timeout(remaining, socket.next()).await else {
            return;
        };
        let frame = frame
            .expect("tenant /ws stays open")
            .expect("tenant /ws frame");
        let Message::Text(text) = frame else { continue };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text.as_str()) else {
            continue;
        };
        assert!(
            !(value["type"] == "window_command" && value["command"] == "tunnel_open"),
            "a refused command must not trigger a listener: {value}"
        );
    }
}

// ---------------------------------------------------------------------------
// Loopback endpoints on the devserver host.
// ---------------------------------------------------------------------------

/// A loopback echo service standing in for the user's devserver-side server:
/// greets every connection with a banner (proving the devserver -> desktop
/// direction flows unprompted), then echoes.
struct EchoServer {
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

const BANNER: &[u8] = b"hi\n";

impl EchoServer {
    async fn bind(port: u16) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let port = listener.local_addr()?.port();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    if sock.write_all(BANNER).await.is_err() {
                        return;
                    }
                    let mut buf = [0u8; 4096];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        Ok(Self { port, task })
    }
}

impl Drop for EchoServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

const TRANSFER_ITERATIONS: usize = 10;
const TRANSFER_CASES: &[(usize, &str)] = &[
    (65_537, "64 KiB + 1"),
    (131_072, "128 KiB"),
    (524_287, "512 KiB - 1"),
    (524_288, "512 KiB"),
    (524_289, "512 KiB + 1"),
    (4_194_304, "4 MiB"),
];

fn patterned_payload(size: usize, salt: u64) -> Vec<u8> {
    (0..size)
        .map(|index| {
            let mixed = (index as u64)
                .wrapping_mul(31)
                .wrapping_add(salt.wrapping_mul(17));
            (mixed % 251) as u8
        })
        .collect()
}

#[derive(Default)]
struct TransferStats {
    attempts: usize,
    failures: usize,
    shortest_received: Option<usize>,
    errors: Vec<String>,
}

impl TransferStats {
    fn record(&mut self, expected: &[u8], received: Result<Vec<u8>, String>) {
        self.attempts += 1;
        match received {
            Ok(received) if received == expected => {}
            Ok(received) => {
                self.failures += 1;
                self.shortest_received = Some(
                    self.shortest_received
                        .map_or(received.len(), |old| old.min(received.len())),
                );
            }
            Err(error) => {
                self.failures += 1;
                self.errors.push(error);
            }
        }
    }

    fn summary(&self, direction: &str, label: &str, size: usize) -> String {
        format!(
            "{direction} {label} ({size} bytes): short_or_corrupt={}/{} \
             shortest_received={:?} errors={:?}",
            self.failures, self.attempts, self.shortest_received, self.errors
        )
    }
}

/// An origin that reads a 16-byte `(size, salt)` request, writes the requested
/// deterministic payload, and closes immediately after the write completes.
struct CloseAfterWriteServer {
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl CloseAfterWriteServer {
    async fn bind() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut request = [0u8; 16];
                    if sock.read_exact(&mut request).await.is_err() {
                        return;
                    }
                    let size = u64::from_be_bytes(request[..8].try_into().unwrap()) as usize;
                    let salt = u64::from_be_bytes(request[8..].try_into().unwrap());
                    let payload = patterned_payload(size, salt);
                    let _ = sock.write_all(&payload).await;
                });
            }
        });
        Ok(Self { port, task })
    }
}

impl Drop for CloseAfterWriteServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_close_after_write(
    bound: SocketAddr,
    size: usize,
    salt: u64,
) -> Result<Vec<u8>, String> {
    let mut sock = tokio::time::timeout(WAIT, TcpStream::connect(bound))
        .await
        .map_err(|_| format!("connect timed out after {WAIT:?}"))?
        .map_err(|error| format!("connect {bound}: {error}"))?;
    let mut request = [0u8; 16];
    request[..8].copy_from_slice(&(size as u64).to_be_bytes());
    request[8..].copy_from_slice(&salt.to_be_bytes());
    tokio::time::timeout(WAIT, sock.write_all(&request))
        .await
        .map_err(|_| format!("request write timed out after {WAIT:?}"))?
        .map_err(|error| format!("request write: {error}"))?;
    let mut received = Vec::with_capacity(size);
    tokio::time::timeout(WAIT, sock.read_to_end(&mut received))
        .await
        .map_err(|_| format!("response read timed out after {WAIT:?}"))?
        .map_err(|error| format!("response read: {error}"))?;
    Ok(received)
}

/// A devserver-side sink that reports every connection's bytes after EOF.
struct CloseAfterReadServer {
    port: u16,
    received: tokio::sync::mpsc::Receiver<Vec<u8>>,
    task: tokio::task::JoinHandle<()>,
}

impl CloseAfterReadServer {
    async fn bind() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (received_tx, received) = tokio::sync::mpsc::channel(16);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let received_tx = received_tx.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let _ = sock.read_to_end(&mut bytes).await;
                    let _ = received_tx.send(bytes).await;
                });
            }
        });
        Ok(Self {
            port,
            received,
            task,
        })
    }

    async fn next(&mut self) -> Result<Vec<u8>, String> {
        tokio::time::timeout(WAIT, self.received.recv())
            .await
            .map_err(|_| format!("devserver sink timed out after {WAIT:?}"))?
            .ok_or_else(|| "devserver sink closed before reporting bytes".to_string())
    }
}

impl Drop for CloseAfterReadServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A devserver-side service that answers only after its peer ends the request.
struct ReplyAfterEofServer {
    port: u16,
    received: tokio::sync::mpsc::Receiver<Vec<u8>>,
    task: tokio::task::JoinHandle<()>,
}

impl ReplyAfterEofServer {
    async fn bind(request: &'static [u8], response: &'static [u8]) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (received_tx, received) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut bytes = Vec::new();
            if sock.read_to_end(&mut bytes).await.is_ok() {
                let matches_request = bytes == request;
                let _ = received_tx.send(bytes).await;
                if matches_request {
                    let _ = sock.write_all(response).await;
                }
            }
        });
        Ok(Self {
            port,
            received,
            task,
        })
    }

    async fn received(&mut self) -> Vec<u8> {
        within("origin receives request EOF", self.received.recv())
            .await
            .expect("origin reports request")
    }
}

impl Drop for ReplyAfterEofServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn write_then_close(bound: SocketAddr, payload: &[u8]) -> Result<(), String> {
    let mut sock = tokio::time::timeout(WAIT, TcpStream::connect(bound))
        .await
        .map_err(|_| format!("connect timed out after {WAIT:?}"))?
        .map_err(|error| format!("connect {bound}: {error}"))?;
    tokio::time::timeout(WAIT, sock.write_all(payload))
        .await
        .map_err(|_| format!("payload write timed out after {WAIT:?}"))?
        .map_err(|error| format!("payload write: {error}"))?;
    drop(sock);
    Ok(())
}

/// Dial the DESKTOP-side listener and prove the full splice: banner first
/// (devserver -> desktop with no client byte sent), then a payload echo.
/// Returns the open connection so callers can interleave several.
async fn connect_and_echo(bound: SocketAddr, payload: &[u8]) -> TcpStream {
    let mut sock = within("desktop listener connect", TcpStream::connect(bound))
        .await
        .unwrap_or_else(|e| panic!("connect {bound}: {e}"));
    let mut banner = [0u8; BANNER.len()];
    within("echo banner", sock.read_exact(&mut banner))
        .await
        .expect("read echo banner");
    assert_eq!(&banner, BANNER, "banner must arrive before any client byte");
    echo_round(&mut sock, payload).await;
    sock
}

/// One request/response on an already-open tunnel connection.
async fn echo_round(sock: &mut TcpStream, payload: &[u8]) {
    within("echo write", sock.write_all(payload))
        .await
        .expect("write echo payload");
    let mut back = vec![0u8; payload.len()];
    within("echo read", sock.read_exact(&mut back))
        .await
        .expect("read echo payload");
    assert_eq!(back, payload, "echoed bytes must round-trip unchanged");
}

// ---------------------------------------------------------------------------
// Scenarios.
// ---------------------------------------------------------------------------

/// Happy path (scenarios 1 + 2): the trigger rides the tenant `/ws` to the
/// window, the desktop's listener comes up on an ephemeral port, the ack line
/// reports the REAL bound port, bytes round-trip both ways, and a second
/// concurrent connection shares the tunnel without disturbing the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tunnel_round_trips_tcp_both_ways_for_concurrent_connections() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let echo = EchoServer::bind(0).await.expect("bind echo server");

    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    assert_eq!(trigger.window_id, rig.window.window_id);
    assert_eq!(trigger.proto, "tcp");
    assert_eq!(trigger.bind_addr, "127.0.0.1");
    assert_eq!(trigger.desktop_port, 0);
    assert_eq!(trigger.devserver_port, echo.port);
    assert!(
        trigger.tunnel_id.len() >= 16,
        "the tunnel id is the capability; a short one is guessable: {:?}",
        trigger.tunnel_id
    );

    let handle = rig.open_desktop(&trigger).await;
    assert_ne!(
        handle.bound.port(),
        0,
        "a port-0 ask must resolve to a real ephemeral port"
    );

    let ack = cs.expect_ok("tunnel ready ack").await;
    assert!(
        ack.contains(&handle.bound.to_string()),
        "the ack must report the RESOLVED bound address {}, not the requested \
         port 0: {ack:?}",
        handle.bound
    );
    assert!(
        ack.contains(&format!("devserver 127.0.0.1:{}", echo.port)),
        "the ack must name the devserver end: {ack:?}"
    );

    // Two concurrent connections, interleaved: B must not steal A's stream.
    let mut conn_a = connect_and_echo(handle.bound, b"alpha").await;
    let mut conn_b = connect_and_echo(handle.bound, b"bravo").await;
    echo_round(&mut conn_a, b"alpha-again").await;
    echo_round(&mut conn_b, b"bravo-again").await;
    drop(conn_a);
    drop(conn_b);

    // Ctrl-C: the connection's end is the tunnel's end, and the desktop's
    // client task winds down without being told anything else.
    drop(cs);
    within("desktop client teardown on cs exit", handle.wait()).await;
}

/// The devserver's answers a phone app reads to leave a tunnel alone: a
/// second app's dial of a held tunnel is taken, and one after the tunnel
/// ended is ended. Neither reaches `cs`, which still reports the first app.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_apps_dial_reads_the_tunnel_as_taken_then_ended() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let echo = EchoServer::bind(0).await.expect("bind echo server");
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let handle = rig.open_desktop(&trigger).await;
    let ack = cs.expect_ok("tunnel ready ack").await;
    assert!(ack.contains(&handle.bound.to_string()), "{ack:?}");
    assert_eq!(
        rig.refuse_as_a_second_app(&trigger).await,
        Err(ControlError::Taken)
    );
    let mut conn = connect_and_echo(handle.bound, b"still served").await;
    echo_round(&mut conn, b"after the refusal").await;
    drop(conn);
    drop(cs);
    within("desktop client teardown on cs exit", handle.wait()).await;
    within("the tunnel's registration ends", async {
        loop {
            match rig.refuse_as_a_second_app(&trigger).await {
                Err(ControlError::Ended) => break,
                Err(ControlError::Taken) => tokio::time::sleep(Duration::from_millis(20)).await,
                other => panic!("after cs exits: {other:?}"),
            }
        }
    })
    .await;
}

/// The plain request the phone apps make before they answer a trigger, which
/// a gateway relays as it is: waiting until an app answers, held once one
/// has, and ended once `cs` exits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tunnels_state_reads_waiting_then_held_then_ended() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let echo = EchoServer::bind(0).await.expect("bind echo server");
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    assert_eq!(
        rig.tunnel_state(&trigger.tunnel_id).await,
        TunnelState::Waiting
    );
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("tunnel ready ack").await;
    assert_eq!(
        rig.tunnel_state(&trigger.tunnel_id).await,
        TunnelState::Held
    );
    drop(cs);
    within("desktop client teardown on cs exit", handle.wait()).await;
    assert_eq!(
        rig.tunnel_state(&trigger.tunnel_id).await,
        TunnelState::Ended
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_half_close_delivers_the_reply_that_follows_request_eof() {
    const REQUEST: &[u8] = b"request body";
    const RESPONSE: &[u8] = b"reply after eof";

    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let origin = ReplyAfterEofServer::bind(REQUEST, RESPONSE)
        .await
        .expect("bind reply-after-eof origin");
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    assert!(trigger.half_close, "devserver must advertise half-close");
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("tunnel ready ack").await;

    let mut caller = within("desktop listener connect", TcpStream::connect(handle.bound))
        .await
        .expect("connect desktop listener");
    within("request write", caller.write_all(REQUEST))
        .await
        .expect("write request");
    within("request half-close", caller.shutdown())
        .await
        .expect("half-close request");
    let mut response = Vec::new();
    within("reply after request EOF", caller.read_to_end(&mut response))
        .await
        .expect("read reply");
    assert_eq!(response, RESPONSE);

    drop(cs);
    within("desktop client teardown after half-close", handle.wait()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn half_close_data_leg_moves_large_full_duplex_streams_independently() {
    const TRANSFER_BYTES: usize = 8 * 1024 * 1024;

    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let origin = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind full-duplex origin");
    let origin_port = origin.local_addr().expect("origin address").port();
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin_port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    assert!(trigger.half_close, "devserver must advertise half-close");

    let mut control = rig
        .connect_tunnel_ws(&format!("{CONTROL_PATH}?tunnel={}", trigger.tunnel_id))
        .await;
    let ready = serde_json::to_string(&ControlFrame::Ready {
        bound: "127.0.0.1:1".to_string(),
    })
    .expect("encode ready frame");
    within(
        "raw desktop ready frame",
        control.send(Message::text(ready)),
    )
    .await
    .expect("send ready frame");
    cs.expect_ok("tunnel ready ack").await;

    let request = patterned_payload(TRANSFER_BYTES, 0x51);
    let response = patterned_payload(TRANSFER_BYTES, 0xa7);
    let peer_sent = Arc::new(AtomicUsize::new(0));
    let peer_received = Arc::new(AtomicUsize::new(0));
    let origin_sent = Arc::new(AtomicUsize::new(0));
    let origin_received = Arc::new(AtomicUsize::new(0));

    let origin_response = response.clone();
    let origin_sent_task = origin_sent.clone();
    let origin_received_task = origin_received.clone();
    let origin_task = tokio::spawn(async move {
        let (mut socket, _) = origin.accept().await.expect("accept data-leg dial");
        for chunk in origin_response.chunks(MAX_DATA_FRAME_BYTES) {
            socket
                .write_all(chunk)
                .await
                .expect("origin response write");
            origin_sent_task.fetch_add(chunk.len(), Ordering::Relaxed);
        }
        socket.shutdown().await.expect("origin response half-close");
        let mut received = Vec::with_capacity(TRANSFER_BYTES);
        let mut buf = vec![0u8; MAX_DATA_FRAME_BYTES];
        loop {
            let n = socket.read(&mut buf).await.expect("origin request read");
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            origin_received_task.fetch_add(n, Ordering::Relaxed);
        }
        received
    });

    let data_path = format!(
        "{CONN_PATH}?tunnel={}&conn=full-duplex&half_close=true",
        trigger.tunnel_id
    );
    let data = rig.connect_tunnel_ws(&data_path).await;
    let (mut data_tx, mut data_rx) = data.split();
    let peer_sent_task = peer_sent.clone();
    let send_request = async move {
        for chunk in request.chunks(MAX_DATA_FRAME_BYTES) {
            data_tx
                .send(Message::binary(chunk.to_vec()))
                .await
                .expect("raw desktop request frame");
            peer_sent_task.fetch_add(chunk.len(), Ordering::Relaxed);
        }
        data_tx
            .send(Message::text(HALF_CLOSE_MARKER))
            .await
            .expect("raw desktop request marker");
    };
    let peer_received_task = peer_received.clone();
    let receive_response = async move {
        let mut received = Vec::with_capacity(TRANSFER_BYTES);
        while let Some(frame) = data_rx.next().await {
            match frame.expect("raw desktop response frame") {
                Message::Binary(bytes) => {
                    received.extend_from_slice(&bytes);
                    peer_received_task.fetch_add(bytes.len(), Ordering::Relaxed);
                }
                Message::Text(text) if text == HALF_CLOSE_MARKER => break,
                Message::Close(frame) => panic!("data leg closed before its marker: {frame:?}"),
                _ => {}
            }
        }
        received
    };

    let completed = tokio::time::timeout(WAIT, async {
        let ((), received_response, received_request) =
            tokio::join!(send_request, receive_response, async {
                origin_task.await.expect("origin task")
            });
        (received_request, received_response)
    })
    .await;
    let (received_request, received_response) = completed.unwrap_or_else(|_| {
        panic!(
            "full-duplex transfer wedged: peer_sent={}/{TRANSFER_BYTES} \
             origin_received={}/{TRANSFER_BYTES} origin_sent={}/{TRANSFER_BYTES} \
             peer_received={}/{TRANSFER_BYTES}",
            peer_sent.load(Ordering::Relaxed),
            origin_received.load(Ordering::Relaxed),
            origin_sent.load(Ordering::Relaxed),
            peer_received.load(Ordering::Relaxed),
        )
    });
    eprintln!(
        "full-duplex bytes: peer_sent={} origin_received={} origin_sent={} peer_received={}",
        peer_sent.load(Ordering::Relaxed),
        origin_received.load(Ordering::Relaxed),
        origin_sent.load(Ordering::Relaxed),
        peer_received.load(Ordering::Relaxed),
    );
    assert_eq!(received_request, patterned_payload(TRANSFER_BYTES, 0x51));
    assert_eq!(received_response, response);

    drop(control);
    drop(cs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_data_leg_closes_after_local_tcp_failure() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let origin = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind resetting origin");
    let origin_port = origin.local_addr().expect("origin address").port();
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin_port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let (_control, mut data) = rig
        .open_raw_desktop(&trigger, &mut cs, "local-tcp-failure")
        .await;

    let origin_task = tokio::spawn(async move {
        let (mut socket, _) = origin.accept().await.expect("accept data-leg dial");
        let mut request = [0u8; 5];
        socket
            .read_exact(&mut request)
            .await
            .expect("read reset trigger");
        rustix::net::sockopt::set_socket_linger(&socket, Some(Duration::ZERO))
            .expect("set reset-on-close linger");
        request
    });
    within(
        "raw desktop reset trigger",
        data.send(Message::binary(b"reset".to_vec())),
    )
    .await
    .expect("send reset trigger");
    assert_eq!(
        within("origin resets its socket", origin_task)
            .await
            .expect("origin task"),
        *b"reset"
    );

    let frame = within("devserver Close after local TCP reset", data.next())
        .await
        .expect("data socket stays open through the Close frame")
        .expect("valid data-leg frame");
    assert!(
        matches!(frame, Message::Close(_)),
        "unexpected frame: {frame:?}"
    );
    drop(cs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_data_leg_enforces_frame_cap_before_peer_marker() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let origin = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind frame-cap origin");
    let origin_port = origin.local_addr().expect("origin address").port();
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin_port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let (_control, mut data) = rig
        .open_raw_desktop(&trigger, &mut cs, "pre-marker-frame-cap")
        .await;
    let (origin_socket, _) = within("origin accepts data-leg dial", origin.accept())
        .await
        .expect("accept data-leg dial");

    within(
        "oversized pre-marker frame",
        data.send(Message::binary(vec![0; MAX_DATA_FRAME_BYTES + 1])),
    )
    .await
    .expect("send oversized frame");
    let frame = within("devserver Close after oversized frame", data.next())
        .await
        .expect("data socket stays open through the Close frame")
        .expect("valid data-leg frame");
    assert!(
        matches!(frame, Message::Close(_)),
        "unexpected frame: {frame:?}"
    );
    drop(origin_socket);
    drop(cs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_data_leg_enforces_frame_cap_after_peer_marker() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let origin = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind frame-cap origin");
    let origin_port = origin.local_addr().expect("origin address").port();
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin_port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let (_control, mut data) = rig
        .open_raw_desktop(&trigger, &mut cs, "post-marker-frame-cap")
        .await;

    let origin_task = tokio::spawn(async move {
        let (mut socket, _) = origin.accept().await.expect("accept data-leg dial");
        let mut request = Vec::new();
        socket
            .read_to_end(&mut request)
            .await
            .expect("read request through peer marker");
        (socket, request)
    });
    within(
        "raw desktop request marker",
        data.send(Message::text(HALF_CLOSE_MARKER)),
    )
    .await
    .expect("send request marker");
    let (origin_socket, request) = within("origin observes peer marker", origin_task)
        .await
        .expect("origin task");
    assert!(request.is_empty());

    within(
        "oversized post-marker frame",
        data.send(Message::binary(vec![0; MAX_DATA_FRAME_BYTES + 1])),
    )
    .await
    .expect("send oversized frame");
    let frame = within("devserver Close after oversized frame", data.next())
        .await
        .expect("data socket stays open through the Close frame")
        .expect("valid data-leg frame");
    assert!(
        matches!(frame, Message::Close(_)),
        "unexpected frame: {frame:?}"
    );
    drop(origin_socket);
    drop(cs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_data_leg_notices_peer_close_after_peer_marker() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let origin = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind peer-close origin");
    let origin_port = origin.local_addr().expect("origin address").port();
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin_port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let (_control, mut data) = rig
        .open_raw_desktop(&trigger, &mut cs, "peer-close-after-marker")
        .await;

    let origin_task = tokio::spawn(async move {
        let (mut socket, _) = origin.accept().await.expect("accept data-leg dial");
        let mut request = Vec::new();
        socket
            .read_to_end(&mut request)
            .await
            .expect("read request through peer marker");
        (socket, request)
    });
    within(
        "raw desktop request marker",
        data.send(Message::text(HALF_CLOSE_MARKER)),
    )
    .await
    .expect("send request marker");
    let (origin_socket, request) = within("origin observes peer marker", origin_task)
        .await
        .expect("origin task");
    assert!(request.is_empty());

    within("raw desktop close", data.close(None))
        .await
        .expect("send peer Close");
    let frame = within("devserver answers peer Close after marker", data.next())
        .await
        .expect("data socket stays open through the Close reply")
        .expect("valid data-leg frame");
    assert!(
        matches!(frame, Message::Close(_)),
        "unexpected frame: {frame:?}"
    );
    drop(origin_socket);
    drop(cs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn desktop_client_moves_large_full_duplex_streams_independently() {
    const TRANSFER_BYTES: usize = 8 * 1024 * 1024;

    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let origin = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind full-duplex origin");
    let origin_port = origin.local_addr().expect("origin address").port();
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin_port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    assert!(trigger.half_close, "devserver must advertise half-close");
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("tunnel ready ack").await;

    let request = patterned_payload(TRANSFER_BYTES, 0x35);
    let response = patterned_payload(TRANSFER_BYTES, 0xc1);
    let caller_sent = Arc::new(AtomicUsize::new(0));
    let caller_received = Arc::new(AtomicUsize::new(0));
    let origin_sent = Arc::new(AtomicUsize::new(0));
    let origin_received = Arc::new(AtomicUsize::new(0));

    let origin_response = response.clone();
    let origin_sent_task = origin_sent.clone();
    let origin_received_task = origin_received.clone();
    let origin_task = tokio::spawn(async move {
        let (socket, _) = origin.accept().await.expect("accept data-leg dial");
        let (mut read, mut write) = socket.into_split();
        let send_response = async move {
            for chunk in origin_response.chunks(MAX_DATA_FRAME_BYTES) {
                write.write_all(chunk).await.expect("origin response write");
                origin_sent_task.fetch_add(chunk.len(), Ordering::Relaxed);
            }
            write.shutdown().await.expect("origin response half-close");
        };
        let receive_request = async move {
            let mut received = Vec::with_capacity(TRANSFER_BYTES);
            let mut buf = vec![0u8; MAX_DATA_FRAME_BYTES];
            loop {
                let n = read.read(&mut buf).await.expect("origin request read");
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
                origin_received_task.fetch_add(n, Ordering::Relaxed);
            }
            received
        };
        let ((), received) = tokio::join!(send_response, receive_request);
        received
    });

    let caller_sent_task = caller_sent.clone();
    let caller_received_task = caller_received.clone();
    let caller_request = request.clone();
    let bound = handle.bound;
    let caller = async move {
        let mut socket = TcpStream::connect(bound)
            .await
            .expect("connect desktop listener");
        for chunk in caller_request.chunks(MAX_DATA_FRAME_BYTES) {
            socket.write_all(chunk).await.expect("caller request write");
            caller_sent_task.fetch_add(chunk.len(), Ordering::Relaxed);
        }
        socket.shutdown().await.expect("caller request half-close");
        let mut received = Vec::with_capacity(TRANSFER_BYTES);
        let mut buf = vec![0u8; MAX_DATA_FRAME_BYTES];
        loop {
            let n = socket.read(&mut buf).await.expect("caller response read");
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            caller_received_task.fetch_add(n, Ordering::Relaxed);
        }
        received
    };

    let completed = tokio::time::timeout(WAIT, async {
        let (received_response, received_request) =
            tokio::join!(caller, async { origin_task.await.expect("origin task") });
        (received_request, received_response)
    })
    .await;
    let (received_request, received_response) = completed.unwrap_or_else(|_| {
        panic!(
            "desktop full-duplex transfer wedged: caller_sent={}/{TRANSFER_BYTES} \
             origin_received={}/{TRANSFER_BYTES} origin_sent={}/{TRANSFER_BYTES} \
             caller_received={}/{TRANSFER_BYTES}",
            caller_sent.load(Ordering::Relaxed),
            origin_received.load(Ordering::Relaxed),
            origin_sent.load(Ordering::Relaxed),
            caller_received.load(Ordering::Relaxed),
        )
    });
    eprintln!(
        "desktop full-duplex bytes: caller_sent={} origin_received={} origin_sent={} caller_received={}",
        caller_sent.load(Ordering::Relaxed),
        origin_received.load(Ordering::Relaxed),
        origin_sent.load(Ordering::Relaxed),
        caller_received.load(Ordering::Relaxed),
    );
    assert_eq!(received_request, request);
    assert_eq!(received_response, response);

    drop(cs);
    within("desktop client teardown after full-duplex", handle.wait()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_desktop_advertisement_keeps_the_full_close_contract() {
    const REQUEST: &[u8] = b"legacy request";
    const RESPONSE: &[u8] = b"reply after eof";

    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let mut origin = ReplyAfterEofServer::bind(REQUEST, RESPONSE)
        .await
        .expect("bind reply-after-eof origin");
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    assert!(trigger.half_close, "devserver must advertise half-close");
    let handle = rig.open_desktop_with_half_close(&trigger, false).await;
    cs.expect_ok("tunnel ready ack").await;

    let mut caller = within("desktop listener connect", TcpStream::connect(handle.bound))
        .await
        .expect("connect desktop listener");
    within("legacy request write", caller.write_all(REQUEST))
        .await
        .expect("write request");
    within("legacy request half-close", caller.shutdown())
        .await
        .expect("half-close request");
    assert_eq!(origin.received().await, REQUEST);
    let mut response = Vec::new();
    within("legacy full close", caller.read_to_end(&mut response))
        .await
        .expect("read connection close");
    assert!(
        response.is_empty(),
        "an unnegotiated data leg must not relay a post-EOF reply"
    );

    drop(cs);
    within("desktop client teardown after full close", handle.wait()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_close_after_write_drains_every_boundary_payload() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let origin = CloseAfterWriteServer::bind()
        .await
        .expect("bind close-after-write origin");
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("tunnel ready ack").await;

    let mut failures = Vec::new();
    for &(size, label) in TRANSFER_CASES {
        let mut stats = TransferStats::default();
        for iteration in 0..TRANSFER_ITERATIONS {
            let salt = ((size as u64) << 8) ^ iteration as u64;
            let expected = patterned_payload(size, salt);
            let received = read_close_after_write(handle.bound, size, salt).await;
            stats.record(&expected, received);
        }
        let summary = stats.summary("devserver->desktop", label, size);
        eprintln!("{summary}");
        if stats.failures > 0 {
            failures.push(summary);
        }
    }

    drop(cs);
    within(
        "desktop client teardown after boundary reads",
        handle.wait(),
    )
    .await;
    assert!(
        failures.is_empty(),
        "close-after-write responses lost bytes:\n{}",
        failures.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn desktop_close_after_write_drains_every_boundary_payload() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let mut sink = CloseAfterReadServer::bind()
        .await
        .expect("bind close-after-read sink");
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, sink.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("tunnel ready ack").await;

    let mut failures = Vec::new();
    for &(size, label) in TRANSFER_CASES {
        let mut stats = TransferStats::default();
        for iteration in 0..TRANSFER_ITERATIONS {
            let salt = ((size as u64) << 8) ^ iteration as u64;
            let expected = patterned_payload(size, salt);
            let received = match write_then_close(handle.bound, &expected).await {
                Ok(()) => sink.next().await,
                Err(error) => Err(error),
            };
            stats.record(&expected, received);
        }
        let summary = stats.summary("desktop->devserver", label, size);
        eprintln!("{summary}");
        if stats.failures > 0 {
            failures.push(summary);
        }
    }

    drop(cs);
    within(
        "desktop client teardown after boundary writes",
        handle.wait(),
    )
    .await;
    assert!(
        failures.is_empty(),
        "close-after-write requests lost bytes:\n{}",
        failures.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_close_after_write_responses_drain_independently() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let origin = CloseAfterWriteServer::bind()
        .await
        .expect("bind close-after-write origin");
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, origin.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("tunnel ready ack").await;

    let mut stats: Vec<_> = TRANSFER_CASES
        .iter()
        .map(|_| TransferStats::default())
        .collect();
    for iteration in 0..TRANSFER_ITERATIONS {
        let mut transfers = tokio::task::JoinSet::new();
        for (case_index, &(size, _)) in TRANSFER_CASES.iter().enumerate() {
            let bound = handle.bound;
            let salt = 0xc0_0000 ^ ((iteration as u64) << 16) ^ case_index as u64;
            transfers.spawn(async move {
                let expected = patterned_payload(size, salt);
                let received = read_close_after_write(bound, size, salt).await;
                (case_index, expected, received)
            });
        }
        while let Some(result) = transfers.join_next().await {
            let (case_index, expected, received) = result.expect("concurrent transfer task");
            stats[case_index].record(&expected, received);
        }
    }

    let mut failures = Vec::new();
    for ((size, label), stats) in TRANSFER_CASES.iter().copied().zip(&stats) {
        let summary = stats.summary("concurrent devserver->desktop", label, size);
        eprintln!("{summary}");
        if stats.failures > 0 {
            failures.push(summary);
        }
    }

    drop(cs);
    within(
        "desktop client teardown after concurrent reads",
        handle.wait(),
    )
    .await;
    assert!(
        failures.is_empty(),
        "concurrent close-after-write responses lost bytes:\n{}",
        failures.join("\n")
    );
}

fn sha256sum(path: &Path) -> Result<String, String> {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|error| format!("run sha256sum for {}: {error}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "sha256sum {} exited {:?}: {}",
            path.display(),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| format!("sha256sum output is not UTF-8: {error}"))?
        .split_whitespace()
        .next()
        .map(str::to_string)
        .ok_or_else(|| format!("sha256sum {} returned no digest", path.display()))
}

/// Owner-run multi-GiB proof. The wrapper creates and serves the fixture,
/// records the commit and logs, and supplies these environment variables.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "owner-run via scripts/e2e/revtunnel-large-transfer.sh"]
async fn tunnel_preserves_two_gib_close_after_write() {
    const DESKTOP_PORT: u16 = 18_500;
    const ORIGIN_PORT: u16 = 18_501;
    const EXPECTED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
    const CURL_TIMEOUT_SECS: &str = "180";

    let fixture = PathBuf::from(
        std::env::var_os("CHAN_REVTUNNEL_LARGE_FIXTURE")
            .expect("wrapper must set CHAN_REVTUNNEL_LARGE_FIXTURE"),
    );
    let output_dir = PathBuf::from(
        std::env::var_os("CHAN_REVTUNNEL_LARGE_OUTPUT")
            .expect("wrapper must set CHAN_REVTUNNEL_LARGE_OUTPUT"),
    );
    let iterations = std::env::var("CHAN_REVTUNNEL_LARGE_ITERATIONS")
        .unwrap_or_else(|_| "3".to_string())
        .parse::<usize>()
        .expect("CHAN_REVTUNNEL_LARGE_ITERATIONS must be a positive integer");
    assert!(iterations > 0, "large transfer iterations must be positive");
    assert_eq!(
        fixture.file_name().and_then(|name| name.to_str()),
        Some("payload.bin"),
        "the wrapper serves the stable /payload.bin URL"
    );
    assert_eq!(
        std::fs::metadata(&fixture)
            .expect("2 GiB fixture metadata")
            .len(),
        EXPECTED_BYTES,
        "large-transfer fixture must be exactly 2 GiB"
    );
    std::fs::create_dir_all(&output_dir).expect("create large-transfer output directory");
    let source_hash = sha256sum(&fixture).expect("hash large-transfer source");

    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", DESKTOP_PORT, ORIGIN_PORT)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let handle = rig.open_desktop(&trigger).await;
    assert_eq!(handle.bound, "127.0.0.1:18500".parse().unwrap());
    cs.expect_ok("large-transfer tunnel ready ack").await;

    let output_path = output_dir.join("download.bin");
    let mut failures = Vec::new();
    for iteration in 1..=iterations {
        let started = Instant::now();
        let output = Command::new("timeout")
            .args(["--signal=TERM", "--kill-after=5s", CURL_TIMEOUT_SECS])
            .arg("curl")
            .args(["--fail", "--silent", "--show-error"])
            .args(["--output", output_path.to_str().expect("UTF-8 output path")])
            .arg("http://127.0.0.1:18500/payload.bin")
            .output()
            .expect("run bounded curl");
        let elapsed = started.elapsed();
        let received_bytes = std::fs::metadata(&output_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let received_hash = sha256sum(&output_path).unwrap_or_else(|error| error);
        let valid = output.status.success()
            && received_bytes == EXPECTED_BYTES
            && received_hash == source_hash;
        eprintln!(
            "large transfer iteration={iteration}/{iterations} curl_status={:?} \
             bytes={received_bytes}/{EXPECTED_BYTES} sha256={received_hash} \
             source_sha256={source_hash} elapsed_ms={} stderr={:?}",
            output.status.code(),
            elapsed.as_millis(),
            String::from_utf8_lossy(&output.stderr)
        );
        if !valid {
            failures.push(format!(
                "iteration {iteration}: curl_status={:?}, bytes={received_bytes}, \
                 sha256={received_hash}, elapsed={elapsed:?}",
                output.status.code()
            ));
        }
    }

    drop(cs);
    within(
        "desktop client teardown after large transfer",
        handle.wait(),
    )
    .await;
    assert!(
        failures.is_empty(),
        "2 GiB tunnel transfer failed:\n{}",
        failures.join("\n")
    );
}

/// Scenario 3: nothing listening on the devserver port. Each connection is
/// accepted and then closed with no data (the dead `ssh -R` shape), and the
/// tunnel survives: once something DOES listen, the next connection works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreachable_devserver_port_ends_the_connection_but_not_the_tunnel() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    // A port that was just free: nothing serves it until the test binds it.
    let dead_port = free_port();

    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, dead_port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("tunnel ready ack").await;

    // The desktop listener accepts (it cannot know the far end is dead), then
    // the connection dies with zero bytes when the devserver's dial refuses.
    let mut sock = within("desktop listener connect", TcpStream::connect(handle.bound))
        .await
        .expect("connect desktop listener");
    let mut buf = [0u8; 8];
    match within("dead-port connection close", sock.read(&mut buf)).await {
        Ok(0) | Err(_) => {}
        Ok(n) => panic!(
            "received {n} bytes through a port nothing listens on: {:?}",
            &buf[..n]
        ),
    }
    drop(sock);

    // The refused dial must not have torn the tunnel down.
    cs.expect_silence(Duration::from_millis(300)).await;
    let echo = EchoServer::bind(dead_port).await.unwrap_or_else(|e| {
        panic!(
            "rebinding {dead_port} failed ({e}); if this repeats, another \
             process won the port race"
        )
    });
    let conn = connect_and_echo(handle.bound, b"revived").await;
    drop(conn);
    drop(echo);

    drop(cs);
    within("desktop client teardown on cs exit", handle.wait()).await;
}

/// Scenario 4: Ctrl-C (the cs connection closing) is the one teardown path.
/// The desktop's client ends and its listener stops serving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_the_cs_connection_stops_the_desktop_listener() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let echo = EchoServer::bind(0).await.expect("bind echo server");

    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("tunnel ready ack").await;
    let bound = handle.bound;
    drop(connect_and_echo(bound, b"pre-close").await);

    drop(cs);
    within("desktop client teardown on cs exit", handle.wait()).await;

    // The listener is gone with the client task, so a fresh dial is refused
    // (or, at worst on a raced accept, closed with no data).
    let deadline = Instant::now() + WAIT;
    loop {
        match TcpStream::connect(bound).await {
            Err(_) => break,
            Ok(mut sock) => {
                let mut buf = [0u8; 8];
                match tokio::time::timeout(Duration::from_secs(1), sock.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) => break,
                    _ => {}
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "the desktop listener at {bound} kept serving after cs exited"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Scenario 5: the desktop dies mid-tunnel. The blocked `cs tunnel` receives
/// a SECOND response line naming the desktop's disconnect, then EOF.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_desktop_that_disconnects_writes_a_second_error_line() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let echo = EchoServer::bind(0).await.expect("bind echo server");

    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("tunnel ready ack").await;
    drop(connect_and_echo(handle.bound, b"pre-stop").await);

    handle.stop();
    let second = cs.expect_error("desktop-gone second line").await;
    assert!(
        second.contains("desktop or phone app disconnected"),
        "the second line must name the desktop's death: {second:?}"
    );
    cs.expect_eof("connection close after desktop-gone").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tunnel_status_waits_for_ack_and_clears_on_client_end() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let mut caller = rig.status_terminal().await;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let bound = listener.local_addr().unwrap();
    let mut cs = rig
        .open_session_tunnel(
            Some(&caller.id),
            Proto::Tcp,
            "127.0.0.1",
            bound.port(),
            3000,
        )
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let mut desktop = rig
        .connect_tunnel_ws(&format!("{CONTROL_PATH}?tunnel={}", trigger.tunnel_id))
        .await;
    // The desktop owns Ready, so reaching this checkpoint cannot acknowledge it.
    caller
        .checkpoint(&rig, "before listener acknowledgement")
        .await;
    assert_eq!(
        caller.status["records"],
        json!([]),
        "pending tunnel is invisible"
    );
    desktop
        .send(Message::text(
            serde_json::to_string(&ControlFrame::Ready {
                bound: bound.to_string(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    cs.expect_ok("held tunnel ready ack").await;
    let message = format!("app {bound} -> devserver 127.0.0.1:3000");
    caller
        .expect_records(&rig, "acknowledged tunnel", &[("working", &message)])
        .await;
    drop(cs);
    caller
        .expect_records(&rig, "client end removes tunnel", &[])
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tunnel_status_uses_assigned_ports_and_keeps_two_requests_independent() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let mut caller = rig.status_terminal().await;
    let echo = EchoServer::bind(0).await.unwrap();
    let mut first = rig
        .open_session_tunnel(Some(&caller.id), Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let first_desktop = rig.open_desktop(&trigger).await;
    first.expect_ok("first ready").await;
    assert_ne!(first_desktop.bound.port(), 0);
    let first_msg = format!(
        "app {} -> devserver 127.0.0.1:{}",
        first_desktop.bound, echo.port
    );
    caller
        .expect_records(
            &rig,
            "assigned port replaces zero",
            &[("working", &first_msg)],
        )
        .await;
    drop(connect_and_echo(first_desktop.bound, b"first status tunnel").await);
    let first_id = caller.status["records"][0]["id"].clone();

    let mut second = rig
        .open_session_tunnel(Some(&caller.id), Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let second_desktop = rig.open_desktop(&trigger).await;
    second.expect_ok("second ready").await;
    assert_ne!(second_desktop.bound.port(), 0);
    let second_msg = format!(
        "app {} -> devserver 127.0.0.1:{}",
        second_desktop.bound, echo.port
    );
    caller
        .expect_records(
            &rig,
            "two tunnels coexist",
            &[("working", &first_msg), ("working", &second_msg)],
        )
        .await;
    let second_id = caller.status["records"][1]["id"].clone();
    assert_ne!(first_id, second_id, "two tunnels have distinct request ids");
    drop(first);
    caller
        .expect_records(
            &rig,
            "ending first preserves second",
            &[("working", &second_msg)],
        )
        .await;
    assert_eq!(
        caller.status["records"][0]["id"], second_id,
        "surviving request identity"
    );
    within("first desktop ends", first_desktop.wait()).await;
    drop(connect_and_echo(second_desktop.bound, b"second still forwards").await);
    drop(second);
    caller
        .expect_records(&rig, "last client end removes tunnel", &[])
        .await;
    within("second desktop ends", second_desktop.wait()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tunnel_status_retains_desktop_loss_until_seen() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let mut caller = rig.status_terminal().await;
    let echo = EchoServer::bind(0).await.unwrap();
    let mut cs = rig
        .open_session_tunnel(Some(&caller.id), Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let trigger = next_tunnel_open(&mut spa).await;
    let handle = rig.open_desktop(&trigger).await;
    cs.expect_ok("ready before desktop loss").await;
    let message = format!("app {} -> devserver 127.0.0.1:{}", handle.bound, echo.port);
    caller
        .expect_records(
            &rig,
            "working before desktop loss",
            &[("working", &message)],
        )
        .await;
    handle.stop();
    cs.expect_error("desktop loss").await;
    cs.expect_eof("desktop loss ends request").await;
    caller
        .expect_records(
            &rig,
            "desktop loss retains error",
            &[("error", "Tunnel closed by the app")],
        )
        .await;
    caller.see_error(&rig).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tunnel_status_retains_refusal_and_no_ack_timeout_until_seen() {
    for refused in [true, false] {
        let rig = TunnelRig::new().await;
        let mut spa = rig.connect_window_ws().await;
        let mut caller = rig.status_terminal().await;
        let mut cs = rig
            .open_session_tunnel(Some(&caller.id), Proto::Tcp, "127.0.0.1", 0, 3000)
            .await;
        let trigger = next_tunnel_open(&mut spa).await;
        caller.checkpoint(&rig, "pending unsuccessful tunnel").await;
        let mut desktop = if refused {
            Some(
                rig.connect_tunnel_ws(&format!("{CONTROL_PATH}?tunnel={}", trigger.tunnel_id))
                    .await,
            )
        } else {
            None
        };
        if let Some(desktop) = &mut desktop {
            desktop
                .send(Message::text(
                    serde_json::to_string(&ControlFrame::Failed {
                        message: "listener refused".into(),
                    })
                    .unwrap(),
                ))
                .await
                .unwrap();
        }
        // A refusal is the generic error; the elapsed ready window is the
        // timeout line, so the CLI exits 124 for it and 1 for the refusal.
        let error = if refused {
            cs.expect_error("the app refused the tunnel").await
        } else {
            cs.expect_timeout("no app answered").await
        };
        assert!(
            error.contains(if refused {
                "the app refused"
            } else {
                "no chan app answered"
            }),
            "readiness failure: {error}"
        );
        cs.expect_eof("failed readiness ends request").await;
        caller
            .expect_records(
                &rig,
                if refused {
                    "refusal retains error"
                } else {
                    "timeout retains error"
                },
                &[("error", "Tunnel could not be opened")],
            )
            .await;
        caller.see_error(&rig).await;
    }
}

/// Scenarios 6 + 7 (and the server-side spec re-validation): every refusal is
/// one immediate error line followed by the connection closing -- never a
/// hang, and never a udp request silently forwarded as tcp. No `/ws` is held,
/// so the windowless case is exactly "nothing can receive the trigger".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn udp_bad_specs_and_a_windowless_tunnel_are_refused_with_one_line() {
    let rig = TunnelRig::new().await;

    // UDP parses on the wire but no end relays datagrams yet.
    let mut cs = rig
        .open_cs_tunnel(Proto::Udp, "127.0.0.1", 8080, 3000)
        .await;
    let message = cs.expect_error("udp refusal").await;
    assert!(
        message.contains("not implemented yet"),
        "udp must be refused as unimplemented: {message:?}"
    );
    cs.expect_eof("connection close after udp refusal").await;

    // The server re-validates what the CLI already validated: a raw client
    // can hand it garbage the clap edge would have caught.
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "not-an-address", 8080, 3000)
        .await;
    let message = cs.expect_error("bad bind address refusal").await;
    assert!(
        message.contains("invalid tunnel bind address"),
        "a malformed bind address must be named: {message:?}"
    );

    let mut cs = rig.open_cs_tunnel(Proto::Tcp, "127.0.0.1", 8080, 0).await;
    let message = cs.expect_error("devserver port 0 refusal").await;
    assert!(
        message.contains("nothing to dial"),
        "devserver port 0 must be refused: {message:?}"
    );

    // A valid ask with no window connected anywhere: the trigger has no
    // subscriber, and the user is told so instead of waiting out the ready
    // timeout.
    let mut cs = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 8080, 3000)
        .await;
    let message = cs.expect_error("windowless refusal").await;
    assert!(
        message.contains("no chan window is connected"),
        "a windowless tunnel must fail on the trigger, not the timeout: {message:?}"
    );
    cs.expect_eof("connection close after windowless refusal")
        .await;
}

/// A group: two specs in one command open two listeners, the one ack names
/// both in spec order, both forward, and Ctrl-C ends both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_of_two_specs_opens_two_listeners_and_ends_together() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let first_echo = EchoServer::bind(0).await.expect("bind first echo server");
    let second_echo = EchoServer::bind(0).await.expect("bind second echo server");

    let mut cs = rig
        .open_cs_tunnels(&[
            ("127.0.0.1", 0, first_echo.port),
            ("127.0.0.1", 0, second_echo.port),
        ])
        .await;
    let first_trigger = next_tunnel_open(&mut spa).await;
    let second_trigger = next_tunnel_open(&mut spa).await;
    assert_eq!(first_trigger.devserver_port, first_echo.port);
    assert_eq!(second_trigger.devserver_port, second_echo.port);
    assert_ne!(first_trigger.tunnel_id, second_trigger.tunnel_id);

    // The desktop answers the second listener first; the ack keeps spec order.
    let second = rig.open_desktop(&second_trigger).await;
    let first = rig.open_desktop(&first_trigger).await;
    let ack = cs.expect_ok("group ready ack").await;
    let lines: Vec<&str> = ack.lines().collect();
    assert_eq!(lines.len(), 2, "one ack line per tunnel: {ack:?}");
    assert_eq!(
        lines[0],
        format!(
            "tunnel open: app {} -> devserver 127.0.0.1:{} (tcp)",
            first.bound, first_echo.port
        )
    );
    assert_eq!(
        lines[1],
        format!(
            "tunnel open: app {} -> devserver 127.0.0.1:{} (tcp)",
            second.bound, second_echo.port
        )
    );

    drop(connect_and_echo(first.bound, b"through the first").await);
    drop(connect_and_echo(second.bound, b"through the second").await);
    cs.expect_silence(Duration::from_millis(300)).await;

    drop(cs);
    within("first desktop ends with cs", first.wait()).await;
    within("second desktop ends with cs", second.wait()).await;
}

/// All or nothing: a listener the desktop cannot bind fails the command with
/// that spec named, and the listener that did bind is closed with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listener_the_desktop_cannot_bind_fails_the_group_and_closes_the_other() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let echo = EchoServer::bind(0).await.expect("bind echo server");
    // Something already listens where the second spec wants the desktop to.
    let taken = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("occupy a port");
    let taken_port = taken.local_addr().expect("occupied port").port();

    let mut cs = rig
        .open_cs_tunnels(&[
            ("127.0.0.1", 0, echo.port),
            ("127.0.0.1", taken_port, echo.port),
        ])
        .await;
    let first_trigger = next_tunnel_open(&mut spa).await;
    let second_trigger = next_tunnel_open(&mut spa).await;
    assert_eq!(second_trigger.desktop_port, taken_port);

    let first = rig.open_desktop(&first_trigger).await;
    drop(connect_and_echo(first.bound, b"bound before the failure").await);
    let failure = rig
        .try_open_desktop(&second_trigger, second_trigger.half_close)
        .await
        .expect_err("the occupied port cannot be bound");
    assert!(failure.contains("cannot listen on"), "{failure}");

    let error = cs.expect_error("group refusal").await;
    assert!(error.starts_with("the app refused the tunnel"), "{error}");
    assert!(
        error.contains(&format!("app 127.0.0.1:{taken_port}")),
        "the refused spec is named: {error}"
    );
    assert!(error.contains("cannot listen on"), "{error}");
    cs.expect_eof("connection close after the group refusal")
        .await;
    within("the bound listener is closed with the group", first.wait()).await;
    drop(taken);
}

/// The host's live cap admits a command whole or refuses it whole, counts
/// every tenant's tunnels, and frees slots when a command ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_past_the_live_cap_is_refused_before_any_trigger() {
    let rig = TunnelRig::with_max_live(2).await;
    let mut spa = rig.connect_window_ws().await;
    let echo = EchoServer::bind(0).await.expect("bind echo server");

    // Three at once against a cap of two: refused whole, no trigger sent.
    let mut cs = rig
        .open_cs_tunnels(&[
            ("127.0.0.1", 0, echo.port),
            ("127.0.0.1", 0, echo.port),
            ("127.0.0.1", 0, echo.port),
        ])
        .await;
    let error = cs.expect_error("cap refusal of a group").await;
    assert!(
        error.starts_with("tunnel limit reached: 3 requested, 0 live, 2 allowed"),
        "{error}"
    );
    assert!(error.contains("server.tunnel.max_live"), "{error}");
    cs.expect_eof("connection close after the cap refusal")
        .await;
    expect_no_tunnel_open(&mut spa, Duration::from_millis(500)).await;

    // Two single commands fill the cap; a third is refused naming the counts.
    let mut first = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let first_desktop = rig.open_desktop(&next_tunnel_open(&mut spa).await).await;
    first.expect_ok("first ready").await;
    let mut second = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let second_desktop = rig.open_desktop(&next_tunnel_open(&mut spa).await).await;
    second.expect_ok("second ready").await;
    let mut third = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let error = third.expect_error("cap refusal at the cap").await;
    assert!(
        error.starts_with("tunnel limit reached: 1 requested, 2 live, 2 allowed"),
        "{error}"
    );
    third
        .expect_eof("connection close after the cap refusal")
        .await;
    expect_no_tunnel_open(&mut spa, Duration::from_millis(500)).await;
    drop(connect_and_echo(second_desktop.bound, b"the live ones still forward").await);

    // Ending one command frees its slot.
    drop(first);
    within("first desktop ends", first_desktop.wait()).await;
    let mut fourth = rig
        .open_cs_tunnel(Proto::Tcp, "127.0.0.1", 0, echo.port)
        .await;
    let fourth_desktop = rig.open_desktop(&next_tunnel_open(&mut spa).await).await;
    fourth
        .expect_ok("fourth admitted after the first ended")
        .await;
    drop(connect_and_echo(fourth_desktop.bound, b"admitted").await);
    drop(second);
    drop(fourth);
    within("second desktop ends", second_desktop.wait()).await;
    within("fourth desktop ends", fourth_desktop.wait()).await;
}

/// The calling terminal's one status record names every tunnel of a group.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tunnel_status_names_every_tunnel_of_a_group() {
    let rig = TunnelRig::new().await;
    let mut spa = rig.connect_window_ws().await;
    let mut caller = rig.status_terminal().await;
    let echo = EchoServer::bind(0).await.unwrap();
    let mut cs = rig
        .open_session_tunnels(
            Some(&caller.id),
            Proto::Tcp,
            &[("127.0.0.1", 0, echo.port), ("127.0.0.1", 0, echo.port)],
        )
        .await;
    let first = rig.open_desktop(&next_tunnel_open(&mut spa).await).await;
    let second = rig.open_desktop(&next_tunnel_open(&mut spa).await).await;
    cs.expect_ok("group ready").await;
    let message = format!(
        "app {} -> devserver 127.0.0.1:{}; app {} -> devserver 127.0.0.1:{}",
        first.bound, echo.port, second.bound, echo.port
    );
    caller
        .expect_records(
            &rig,
            "one record names both tunnels",
            &[("working", &message)],
        )
        .await;
    drop(cs);
    caller
        .expect_records(&rig, "client end removes the group's record", &[])
        .await;
    within("first desktop ends", first.wait()).await;
    within("second desktop ends", second.wait()).await;
}

/// Scenario 8: invalid specs never reach a server. The shared parser rejects
/// them, and the real `cs` binary (driven through its symlink name, with no
/// control socket in the environment) fails locally with the parser's own
/// words -- proving the CLI edge, not the socket error, answers first.
#[test]
fn invalid_specs_fail_at_the_cli_edge_without_a_server() {
    // The parser both ends share.
    assert_eq!(
        parse_spec("8080:", Proto::Tcp).unwrap_err(),
        SpecError::MissingPorts
    );
    assert_eq!(
        parse_spec("70000:3000", Proto::Tcp).unwrap_err(),
        SpecError::BadDesktopPort("70000".into())
    );
    assert_eq!(
        parse_spec("8080:0", Proto::Tcp).unwrap_err(),
        SpecError::ZeroDevserverPort
    );

    // The binary, invoked as `cs`.
    let dir = tempfile::tempdir().expect("tempdir");
    let cs = dir.path().join("cs");
    std::os::unix::fs::symlink(CHAN, &cs).expect("symlink cs -> chan");
    let run = |args: &[&str]| {
        let output = Command::new(&cs)
            .env_clear()
            .envs(child_env::scrubbed_process_env())
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("run cs {args:?}: {e}"));
        assert!(
            !output.status.success(),
            "cs {args:?} must fail locally: {output:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            !stderr.contains("CHAN_CONTROL_SOCKET"),
            "cs {args:?} must fail before looking for a control socket: {stderr}"
        );
        stderr
    };

    let stderr = run(&["tunnel", "8080:"]);
    assert!(
        stderr.contains("desktop-port:devserver-port"),
        "a missing port names the spec shape: {stderr}"
    );
    let stderr = run(&["tunnel", "70000:3000"]);
    assert!(
        stderr.contains("invalid desktop port"),
        "an out-of-range port names the offending end: {stderr}"
    );
    let stderr = run(&["tunnel", "8080:0"]);
    assert!(
        stderr.contains("nothing to dial"),
        "devserver port 0 is refused at parse time: {stderr}"
    );
    let stderr = run(&["tunnel", "--proto", "udp", "8080:3000"]);
    assert!(
        stderr.contains("not implemented yet"),
        "udp is refused before any round-trip: {stderr}"
    );
    let stderr = run(&["tunnel", "8000-8005:3000-3010"]);
    assert!(
        stderr.contains("6 ports") && stderr.contains("11"),
        "a range length mismatch names both counts: {stderr}"
    );
    let stderr = run(&["tunnel", "8080:3000", "8080:3001"]);
    assert!(
        stderr.contains("desktop listener 127.0.0.1:8080 is named twice"),
        "a repeated listener is refused before any round-trip: {stderr}"
    );
}
