//! Cross-stack resilience: spawn the real `chan` binary, signal it, and
//! assert clean teardown -- no hung process, no orphaned PTYs, no held flock,
//! intact on-disk config. Unit tests cover the pieces in-process; this suite
//! drives the whole stack at the process boundary the way an operator and the
//! desktop client do.
//!
//! Each test runs in a sandbox: `CHAN_HOME`, `HOME`, and `XDG_RUNTIME_DIR` point
//! at fresh tempdirs, so the entire chan library (workspace registry, devserver
//! config, per-uid discovery directory) is isolated from the developer's real
//! state and from other tests. `CHAN_NO_DESKTOP_HANDOFF` +
//! `CHAN_NO_DEVSERVER_HANDOFF` keep ordinary `chan serve` helpers standalone;
//! the multi-instance scenario removes the latter only inside its isolated
//! runtime directory.
//!
//! What this suite does NOT reach (hand-smoke only): the Tauri window
//! destroy/bury path and the desktop disconnect/forget UI wiring that calls
//! `WorkspaceHost::close_terminal_tenant` in-process. There is no HTTP route
//! for that synchronous reap, so the desktop's own teardown is verified by
//! `chan-server`'s unit tests plus a manual smoke. What IS covered here: the
//! spawned-process signal behavior (SIGINT/SIGTERM/SIGKILL of `chan serve`
//! and `chan devserver`), advisory-flock release, persisted-config survival,
//! and the host-side workspace-tenant PTY reap reachable over the management
//! API.

#![cfg(unix)]

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tempfile::TempDir;

// The library compiles its test harness for its own tests alone, so the
// file of it that scrubs a child's environment is mounted here by path.
#[path = "../src/test_env/child_env.rs"]
mod child_env;

/// The built `chan` binary under test (Cargo points this at the target dir).
const CHAN: &str = env!("CARGO_BIN_EXE_chan");

/// `serve` cancels its in-flight reindex on the shutdown signal and the
/// shared drain force-exits after the grace window, so even a SIGINT mid-boot
/// returns well inside this bound. Generous enough to absorb a loaded CI box.
const EXIT_BUDGET: Duration = Duration::from_secs(12);

// ---------------------------------------------------------------------------
// Sandbox + process plumbing.
// ---------------------------------------------------------------------------

/// Per-test sandbox: a redirected `HOME` and `XDG_RUNTIME_DIR`, plus a scratch
/// area for workspace roots and pid files. Dropping it removes everything.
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

    /// A fresh, empty workspace root under the scratch area.
    fn workspace(&self, name: &str) -> std::path::PathBuf {
        let root = self.scratch.path().join(name);
        std::fs::create_dir_all(&root).expect("create workspace root");
        root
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

    /// A command sharing this sandbox's ordinary HOME and scratch state but
    /// using an explicit chan home and runtime directory. Multi-instance
    /// discovery tests need one same-user runtime namespace with independent
    /// libraries behind it.
    fn command_in(&self, chan_home: &Path, runtime: &Path) -> Command {
        let mut cmd = self.command();
        cmd.env("CHAN_HOME", chan_home)
            .env("XDG_RUNTIME_DIR", runtime)
            .env("TMPDIR", runtime);
        cmd
    }
}

/// Drains a child's stdout+stderr in background threads into one transcript,
/// so the pipe buffers never fill (which would wedge the child) and a test
/// can wait for a marker line or scan the whole output after the fact.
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

    /// Poll the transcript for a line containing `needle` until `timeout`.
    async fn wait_for(&self, needle: &str, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(line) = self.find(needle) {
                return Some(line);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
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

impl Server {
    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn `chan serve <root>` standalone on an OS-assigned port and return it
/// once the ready URL is printed. The serve prints `chan is ready:\n<url>` to
/// stderr with the real bound address (it binds `:0` then reads `local_addr`).
async fn spawn_serve(sandbox: &Sandbox, root: &Path, no_token: bool) -> (Server, SocketAddr) {
    let mut cmd = sandbox.command();
    cmd.arg("serve")
        .arg(root)
        // `--here` serves the path verbatim, sidestepping the enclosing-VCS
        // refusal in case the temp dir ever lands inside a working tree.
        .arg("--here")
        .arg("--standalone")
        .args(["--port", "0", "--no-browser"]);
    if no_token {
        cmd.arg("--no-token");
    }
    let mut child = cmd.spawn().expect("spawn chan serve");
    let out = Transcript::capture(&mut child);
    let server = Server { child, out };
    let line = server
        .out
        .wait_for("http://127.0.0.1:", Duration::from_secs(30))
        .await
        .unwrap_or_else(|| panic!("chan serve never became ready:\n{}", server.out.dump()));
    (server, parse_addr(&line))
}

/// The devserver's own AddrInUse wording. Matching it is what separates "some
/// other process took the port" from "this devserver is broken": only the
/// former is safe to retry somewhere else.
const PORT_IN_USE: &str = "the port is already in use";

/// How many ports a helper draws before giving up. Only a lost bind race
/// spends an attempt, so a genuinely broken devserver still fails on the first.
const PORT_ATTEMPTS: usize = 5;

/// The result of one devserver startup. `PortInUse` is the only failure a
/// caller may retry elsewhere; `Failed` means the binary itself did not come
/// up and retrying would just hide it.
enum Startup {
    Listening(Server, SocketAddr),
    PortInUse(String),
    Failed(String),
}

/// Spawn `chan devserver` on `port` and wait for it to serve. The devserver
/// prints a `listening on http://<local_addr>` line and the
/// `CHAN_DEVSERVER_TOKEN=<token>` marker to stdout. A child that dies is
/// classified the moment it exits rather than at the ready deadline, so a
/// broken devserver reports in startup time instead of 30 seconds.
async fn start_devserver(sandbox: &Sandbox, port: u16) -> Startup {
    start_devserver_in(
        sandbox,
        sandbox.chan_home.path(),
        sandbox.runtime.path(),
        port,
    )
    .await
}

/// Start a devserver with explicit library + runtime roots. This is the
/// process-boundary shape for several same-user instances: distinct
/// `CHAN_HOME`s publish into one per-user discovery directory.
async fn start_devserver_in(
    sandbox: &Sandbox,
    chan_home: &Path,
    runtime: &Path,
    port: u16,
) -> Startup {
    let mut child = sandbox
        .command_in(chan_home, runtime)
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
        let exited = server.child.try_wait().expect("try_wait devserver");
        if exited.is_some() {
            server.out.join_readers().await;
            let port_taken = server.out.find(PORT_IN_USE).is_some();
            let dump = server.out.dump();
            return if port_taken {
                Startup::PortInUse(dump)
            } else {
                Startup::Failed(dump)
            };
        }
        if Instant::now() >= deadline {
            return Startup::Failed(server.out.dump());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Spawn `chan devserver` on exactly `port`. The port is taken verbatim: a
/// caller that passes one deliberately (a restart that has to land back on the
/// address it already used) gets that port or a panic, never a substitute.
async fn spawn_devserver(sandbox: &Sandbox, port: u16) -> (Server, SocketAddr) {
    match start_devserver(sandbox, port).await {
        Startup::Listening(server, addr) => (server, addr),
        Startup::PortInUse(dump) => {
            panic!("chan devserver could not take the requested port {port}:\n{dump}")
        }
        Startup::Failed(dump) => panic!("chan devserver never listened:\n{dump}"),
    }
}

/// Spawn `chan devserver` on a port the test has no opinion about, redrawing
/// the port when another process wins the bind race. Every other startup
/// failure panics on the first attempt so it stays a fast, legible red.
async fn spawn_devserver_on_free_port(sandbox: &Sandbox) -> (Server, SocketAddr) {
    let mut lost = Vec::new();
    for _ in 0..PORT_ATTEMPTS {
        let port = free_port();
        match start_devserver(sandbox, port).await {
            Startup::Listening(server, addr) => return (server, addr),
            Startup::PortInUse(_) => lost.push(port),
            Startup::Failed(dump) => panic!("chan devserver never listened on {port}:\n{dump}"),
        }
    }
    panic!(
        "lost the bind race on {PORT_ATTEMPTS} ports ({lost:?}); the devserver \
         started every time, another process just got there first"
    );
}

/// Start an instance with explicit library + runtime roots on an unclaimed
/// port. This mirrors [`spawn_devserver_on_free_port`] without collapsing the
/// distinct `CHAN_HOME`s the multi-instance test exercises.
async fn spawn_devserver_in_on_free_port(
    sandbox: &Sandbox,
    chan_home: &Path,
    runtime: &Path,
) -> (Server, SocketAddr) {
    let mut lost = Vec::new();
    for _ in 0..PORT_ATTEMPTS {
        let port = free_port();
        match start_devserver_in(sandbox, chan_home, runtime, port).await {
            Startup::Listening(server, addr) => return (server, addr),
            Startup::PortInUse(_) => lost.push(port),
            Startup::Failed(dump) => panic!("chan devserver never listened on {port}:\n{dump}"),
        }
    }
    panic!(
        "lost the bind race on {PORT_ATTEMPTS} ports ({lost:?}); the devserver \
         started every time, another process just got there first"
    );
}

/// Run an open command with devserver handoff enabled. A short standalone
/// timeout keeps a routing regression from wedging the test process forever.
async fn run_handoff_open(
    sandbox: &Sandbox,
    chan_home: &Path,
    runtime: &Path,
    root: &Path,
    selector: Option<&str>,
) -> (ExitStatus, String) {
    let mut cmd = sandbox.command_in(chan_home, runtime);
    cmd.env_remove("CHAN_NO_DEVSERVER_HANDOFF")
        .arg("serve")
        .arg(root)
        .arg("--here")
        .args(["--port", "0", "--timeout", "1s", "--no-browser"]);
    if let Some(selector) = selector {
        if selector.is_empty() {
            cmd.arg("--devserver");
        } else {
            cmd.arg(format!("--devserver={selector}"));
        }
    }
    let mut child = cmd.spawn().expect("spawn chan serve handoff");
    let out = Transcript::capture(&mut child);
    let mut command = Server { child, out };
    let (status, _) = wait_exit(&mut command, Duration::from_secs(15))
        .await
        .unwrap_or_else(|| panic!("chan serve handoff did not exit:\n{}", command.out.dump()));
    (status, command.out.dump())
}

fn discovery_sockets(runtime: &Path) -> Vec<std::path::PathBuf> {
    let dir = runtime.join("chan-devserver");
    let mut sockets: Vec<_> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("sock"))
                .collect()
        })
        .unwrap_or_default();
    sockets.sort();
    sockets
}

/// Run a `chan devserver <verb> --service=chan` daemon action that has to bind, on a
/// port drawn the same way and redrawn on the same lost race. Returns the port
/// that stuck plus the command output for the caller to assert on; any failure
/// that is not a bind collision comes back untouched.
fn start_chan_service_on_free_port(
    sandbox: &Sandbox,
    verb: Option<&str>,
    label: &str,
) -> (u16, std::process::Output) {
    let mut lost = Vec::new();
    for _ in 0..PORT_ATTEMPTS {
        let port = free_port();
        let mut cmd = sandbox.command();
        // The launching shell stands in the scratch area, apart from the
        // chan home the daemon should run in.
        cmd.current_dir(sandbox.scratch.path());
        cmd.arg("devserver").arg(verb.unwrap_or("run"));
        cmd.arg("--service=chan");
        let out = cmd
            .args(["--bind", "127.0.0.1"])
            .args(["--port", &port.to_string()])
            .output()
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        if out.status.success() || !String::from_utf8_lossy(&out.stderr).contains(PORT_IN_USE) {
            return (port, out);
        }
        lost.push(port);
    }
    panic!("{label}: lost the bind race on {PORT_ATTEMPTS} ports ({lost:?})");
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

/// Extract `host:port` from a line carrying an `http://host:port/...` URL.
fn parse_addr(line: &str) -> SocketAddr {
    let start = line.find("http://").expect("http:// in url line") + "http://".len();
    let rest = &line[start..];
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    rest[..end]
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("could not parse addr from: {line}"))
}

/// A loopback port that was free a moment ago, found by binding `:0` and
/// releasing it. Any process can take it during the gap before the server
/// rebinds, which under a loaded box happens often enough to red the suite, so
/// this is only ever called from a helper that redraws on a lost race.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind :0")
        .local_addr()
        .unwrap()
        .port()
}

/// Send `signal` (e.g. `INT`, `TERM`) to `pid` via `kill(1)` -- no signal
/// crate dependency for a unix-only suite.
fn send_signal(pid: u32, signal: &str) {
    let status = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} {pid} failed");
}

/// True while `pid` exists (signal 0 probes without delivering). stderr is
/// dropped so a "No such process" line doesn't clutter the test output once
/// the child is gone.
fn pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Wait up to `timeout` for `server` to exit, returning its status and how
/// long it took. `None` means it was still running at the deadline (the
/// caller's `Drop` then force-kills it). On an exit the transcript's readers
/// are joined first, so it holds everything the child wrote; the elapsed time
/// is taken at the exit, before that join.
async fn wait_exit(server: &mut Server, timeout: Duration) -> Option<(ExitStatus, Duration)> {
    let start = Instant::now();
    loop {
        match server.child.try_wait().expect("try_wait") {
            Some(status) => {
                let elapsed = start.elapsed();
                server.out.join_readers().await;
                return Some((status, elapsed));
            }
            None if start.elapsed() >= timeout => return None,
            None => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

fn assert_output_ok(out: std::process::Output, label: &str) -> (String, String) {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "{label} failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        out.status
    );
    (stdout, stderr)
}

fn daemon_record_path(sandbox: &Sandbox) -> std::path::PathBuf {
    sandbox
        .chan_home
        .path()
        .join("devserver")
        .join("daemon.json")
}

fn read_daemon_record(sandbox: &Sandbox) -> serde_json::Value {
    let path = daemon_record_path(sandbox);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("daemon record json")
}

fn daemon_pid(sandbox: &Sandbox) -> u32 {
    read_daemon_record(sandbox)["pid"]
        .as_u64()
        .expect("pid field") as u32
}

/// The detached daemon's working directory, read from `/proc`, is the chan
/// home and not the directory `chan devserver` ran in.
#[cfg(target_os = "linux")]
fn assert_daemon_runs_in_chan_home(sandbox: &Sandbox, pid: u32) {
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).expect("the daemon's cwd");
    let chan_home = std::fs::canonicalize(sandbox.chan_home.path()).expect("canonical chan home");
    assert_eq!(
        cwd, chan_home,
        "the daemon kept the launching shell's directory"
    );
}

#[cfg(not(target_os = "linux"))]
fn assert_daemon_runs_in_chan_home(_sandbox: &Sandbox, _pid: u32) {}

// ---------------------------------------------------------------------------
// Devserver management API (a thin client over the spawned binary).
// ---------------------------------------------------------------------------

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

async fn wait_devserver_down(client: &reqwest::Client, addr: SocketAddr) -> bool {
    let url = format!("http://{addr}/api/devserver/info");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let down = match client.get(&url).send().await {
            Ok(resp) => !resp.status().is_success(),
            Err(_) => true,
        };
        if down {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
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

/// `GET /api/devserver/workspaces` as raw JSON values.
async fn list_workspaces(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
) -> Vec<serde_json::Value> {
    let url = format!("http://{addr}/api/devserver/workspaces");
    let resp = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .expect("GET workspaces");
    let text = resp.text().await.unwrap_or_default();
    serde_json::from_str(&text).expect("workspace list json")
}

/// `DELETE /api/devserver/workspaces<prefix>` -- the prefix (which starts with
/// `/api/`) is appended verbatim to the route base.
async fn forget_workspace(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
    prefix: &str,
) -> reqwest::StatusCode {
    let url = format!("http://{addr}/api/devserver/workspaces{prefix}");
    client
        .delete(&url)
        .bearer_auth(token)
        .send()
        .await
        .expect("DELETE workspace")
        .status()
}

/// `GET /api/library/windows` as raw JSON values: the full library window set
/// every client reconciles to.
async fn list_library_windows(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
) -> Vec<serde_json::Value> {
    let url = format!("http://{addr}/api/library/windows");
    let resp = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .expect("GET library windows");
    let text = resp.text().await.unwrap_or_default();
    serde_json::from_str(&text).expect("library windows json")
}

/// `DELETE /api/library/windows/{window_id}` -- discard a window by its id.
async fn discard_library_window(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
    window_id: &str,
) -> reqwest::StatusCode {
    let url = format!("http://{addr}/api/library/windows/{window_id}");
    client
        .delete(&url)
        .bearer_auth(token)
        .send()
        .await
        .expect("DELETE library window")
        .status()
}

/// `POST <prefix>/api/terminals` on a mounted tenant -- spawn a PTY running
/// `command` through the login shell (`$SHELL -lc`). Auth is the per-workspace
/// token from the workspace list.
async fn spawn_tenant_terminal(
    client: &reqwest::Client,
    addr: SocketAddr,
    prefix: &str,
    token: &str,
    name: &str,
    command: &str,
) -> reqwest::StatusCode {
    let url = format!("http://{addr}{prefix}/api/terminals");
    let body = serde_json::json!({ "name": name, "command": command }).to_string();
    client
        .post(&url)
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .expect("POST tenant terminal")
        .status()
}

// ---------------------------------------------------------------------------
// Scenarios.
// ---------------------------------------------------------------------------

async fn assert_workspace_status(sandbox: &Sandbox, root: &Path, pid: u32, served_by: &str) {
    let config_path = sandbox.chan_home.path().join("config.toml");
    let before = std::fs::read(&config_path).unwrap();
    let mut command = sandbox.command();
    command
        .args(["workspace", "status"])
        .arg(root)
        .arg("--json");
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::from(command)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("workspace status exits promptly")
    .expect("run workspace status");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["root"],
        chan_workspace::paths::canonicalize_normalized(root)
            .display()
            .to_string()
    );
    assert!(json["metadata_key"].is_string(), "{json}");
    assert_eq!(json["served"], true);
    assert_eq!(json["pid"], pid);
    assert_eq!(json["served_by"], served_by);
    for field in ["index", "graph", "report"] {
        assert!(json.get(field).is_none(), "{json}");
    }
    if served_by == "devserver" {
        assert!(json["readiness"].is_object(), "{json}");
        assert!(json["indexer"].is_object(), "{json}");
    } else {
        assert!(json.get("readiness").is_none(), "{json}");
        assert!(json.get("indexer").is_none(), "{json}");
    }
    assert_eq!(std::fs::read(&config_path).unwrap(), before);
}

#[tokio::test]
async fn workspace_status_bounds_an_unresponsive_pid_named_holder() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let sandbox = Sandbox::new();
    let root = sandbox.workspace("status-wedged");
    let config_path = sandbox.chan_home.path().join("config.toml");
    let library = chan_workspace::Library::open_at(config_path.clone()).unwrap();
    let known = library.register_workspace(&root).unwrap();
    let held = library.open_workspace(&root).unwrap();
    let before = std::fs::read(&config_path).unwrap();
    let pid = std::process::id();
    let runtime = tempfile::Builder::new()
        .prefix("chan-status-")
        .tempdir_in("/tmp")
        .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = runtime
        .path()
        .join(format!("chan-control-{pid}-wedged.sock"));
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let mut command = sandbox.command_in(sandbox.chan_home.path(), runtime.path());
    command
        .args(["workspace", "status"])
        .arg(&root)
        .arg("--json");
    let child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (stream, _) = tokio::time::timeout(Duration::from_secs(4), listener.accept())
        .await
        .expect("status connects to the pid-named holder")
        .unwrap();
    let mut stream = BufReader::new(stream);
    let mut request = String::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_line(&mut request))
        .await
        .expect("status sends Identify")
        .unwrap();
    assert!(matches!(
        serde_json::from_str::<chan_shell::ControlRequest>(&request).unwrap(),
        chan_shell::ControlRequest::Identify
    ));
    let output = tokio::time::timeout(Duration::from_secs(4), child.wait_with_output())
        .await
        .expect("status must return while the holder leaves Identify unanswered")
        .unwrap();
    drop(stream);
    let (stdout, _) = assert_output_ok(output, "status with unresponsive holder");
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["root"], held.root().display().to_string());
    assert_eq!(json["metadata_key"], known.metadata_key);
    assert_eq!(json["served"], true);
    assert_eq!(json["pid"], pid);
    assert!(json["served_by"].is_null());
    for field in ["readiness", "indexer", "index", "graph", "report"] {
        assert!(json.get(field).is_none(), "{json}");
    }
    assert_eq!(std::fs::read(&config_path).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_status_reports_a_standalone_holder_across_processes() {
    let sandbox = Sandbox::new();
    let root = sandbox.workspace("status-standalone");
    let (server, _) = spawn_serve(&sandbox, &root, false).await;
    assert_workspace_status(&sandbox, &root, server.pid(), "standalone").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_status_reports_devserver_activity_across_processes() {
    let sandbox = Sandbox::new();
    let root = sandbox.workspace("status-devserver");
    let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    mount_workspace(&http(), addr, &devserver_token(&server), &root).await;
    assert_workspace_status(&sandbox, &root, server.pid(), "devserver").await;
}

/// SIGINT a `chan serve` whose cold index is still settling: it must exit
/// inside the grace budget, and a second serve on the same root must then
/// reacquire the writer flock (proving the first released it cleanly).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve_sigint_during_reindex_exits_and_frees_flock() {
    let sandbox = Sandbox::new();
    let root = sandbox.workspace("notes");
    // Enough files to give the indexer something to chew on right after the
    // ready URL prints, so the SIGINT lands during reindex rather than idle.
    for i in 0..150 {
        let body = format!("# Note {i}\n\nlorem ipsum [[link-{}]] body text\n", i % 30);
        std::fs::write(root.join(format!("note-{i:03}.md")), body).unwrap();
    }

    let (mut server, _addr) = spawn_serve(&sandbox, &root, true).await;
    // A beat so the background reindex is genuinely in flight.
    tokio::time::sleep(Duration::from_millis(400)).await;
    send_signal(server.pid(), "INT");

    let (status, elapsed) = wait_exit(&mut server, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| {
            panic!(
                "serve did not exit within {EXIT_BUDGET:?}:\n{}",
                server.out.dump()
            )
        });
    assert!(
        status.success() || matches!(status.code(), Some(0)),
        "serve exited uncleanly after SIGINT: {status:?}"
    );
    assert!(
        elapsed < EXIT_BUDGET,
        "serve took {elapsed:?} to exit (budget {EXIT_BUDGET:?})"
    );

    // The flock is advisory and released on exit: a fresh serve on the same
    // root must reach ready instead of failing WorkspaceLocked.
    let (_reopened, _addr2) = spawn_serve(&sandbox, &root, true).await;
}

/// SIGINT a `chan devserver`: it must shut down cleanly (exit 0) inside the
/// grace budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_sigint_exits_clean() {
    let sandbox = Sandbox::new();
    let (mut server, _addr) = spawn_devserver_on_free_port(&sandbox).await;

    send_signal(server.pid(), "INT");

    let (status, elapsed) = wait_exit(&mut server, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| panic!("devserver did not exit on SIGINT:\n{}", server.out.dump()));
    assert!(
        status.success(),
        "devserver SIGINT exit not clean: {status:?}"
    );
    assert!(elapsed < EXIT_BUDGET, "devserver SIGINT took {elapsed:?}");
}

/// SIGTERM a `chan devserver`: it must shut down cleanly (exit 0) inside the
/// grace budget -- the same guarantee a service manager relies on. The
/// devserver routes SIGTERM through the shared graceful drain, so it does not
/// fall through to the default-terminate disposition.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_sigterm_exits_clean() {
    let sandbox = Sandbox::new();
    let (mut server, _addr) = spawn_devserver_on_free_port(&sandbox).await;

    send_signal(server.pid(), "TERM");

    let (status, elapsed) = wait_exit(&mut server, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| panic!("devserver did not exit on SIGTERM:\n{}", server.out.dump()));
    assert!(
        status.success(),
        "devserver SIGTERM exit not clean: {status:?}"
    );
    assert!(elapsed < EXIT_BUDGET, "devserver SIGTERM took {elapsed:?}");
}

/// Two same-user devservers publish independent discovery sockets. Automatic
/// selection follows the CLI's matching `CHAN_HOME`, an explicit port selects
/// the named peer, ambiguity refuses, and stopping one instance leaves the
/// other's endpoint usable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_discovery_routes_multiple_local_instances() {
    let sandbox = Sandbox::new();
    let home_a = tempfile::tempdir().expect("devserver A home");
    let home_b = tempfile::tempdir().expect("devserver B home");
    let unmatched_home = tempfile::tempdir().expect("unmatched CLI home");
    let runtime = sandbox.runtime.path();
    let client = http();

    let (server_a, addr_a) =
        spawn_devserver_in_on_free_port(&sandbox, home_a.path(), runtime).await;
    let (mut server_b, addr_b) =
        spawn_devserver_in_on_free_port(&sandbox, home_b.path(), runtime).await;
    let token_a = devserver_token(&server_a);
    let token_b = devserver_token(&server_b);

    let sockets = discovery_sockets(runtime);
    assert_eq!(
        sockets.len(),
        2,
        "each live instance owns one discovery socket: {sockets:?}\nA:\n{}\nB:\n{}",
        server_a.out.dump(),
        server_b.out.dump()
    );

    // The devserver keys its workspace registry under canonicalize_normalized
    // (resolves symlinks), so list_workspaces returns the canonical path. On
    // macOS /var and /tmp are symlinks (-> /private/...), so compare against the
    // canonical root or the equality misses; on Linux this is a no-op.
    let root_a = std::fs::canonicalize(sandbox.workspace("handoff-a"))
        .expect("canonicalize devserver A workspace root");
    let (status, output) =
        run_handoff_open(&sandbox, home_a.path(), runtime, &root_a, Some("")).await;
    assert!(status.success(), "matching-home handoff failed:\n{output}");
    assert!(output.contains(&addr_a.port().to_string()), "{output}");
    assert!(
        list_workspaces(&client, addr_a, &token_a)
            .await
            .iter()
            .any(|row| row["path"] == root_a.to_string_lossy().as_ref()),
        "matching CHAN_HOME must select devserver A"
    );
    assert!(
        list_workspaces(&client, addr_b, &token_b)
            .await
            .iter()
            .all(|row| row["path"] != root_a.to_string_lossy().as_ref()),
        "matching CHAN_HOME must not touch devserver B"
    );

    let root_b = std::fs::canonicalize(sandbox.workspace("handoff-explicit-b"))
        .expect("canonicalize devserver B workspace root");
    let selector_b = addr_b.port().to_string();
    let (status, output) =
        run_handoff_open(&sandbox, home_a.path(), runtime, &root_b, Some(&selector_b)).await;
    assert!(status.success(), "explicit-port handoff failed:\n{output}");
    assert!(
        list_workspaces(&client, addr_b, &token_b)
            .await
            .iter()
            .any(|row| row["path"] == root_b.to_string_lossy().as_ref()),
        "--devserver={} must select devserver B",
        addr_b.port()
    );

    let refused_root = sandbox.scratch.path().join("ambiguous-refusal");
    let (status, output) = run_handoff_open(
        &sandbox,
        unmatched_home.path(),
        runtime,
        &refused_root,
        None,
    )
    .await;
    assert!(
        !status.success(),
        "ambiguous discovery must refuse:\n{output}"
    );
    assert!(output.contains(&addr_a.port().to_string()), "{output}");
    assert!(output.contains(&addr_b.port().to_string()), "{output}");
    assert!(output.contains("--devserver="), "{output}");
    assert!(
        !refused_root.exists(),
        "route refusal must happen before creating the workspace"
    );

    let missing_root = sandbox.scratch.path().join("missing-selector-refusal");
    let (status, output) = run_handoff_open(
        &sandbox,
        home_a.path(),
        runtime,
        &missing_root,
        Some("65535"),
    )
    .await;
    assert!(
        !status.success(),
        "missing explicit target must refuse:\n{output}"
    );
    assert!(output.contains("65535"), "{output}");
    assert!(!missing_root.exists());

    send_signal(server_b.pid(), "TERM");
    wait_exit(&mut server_b, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| panic!("devserver B did not exit:\n{}", server_b.out.dump()));
    drop(server_b);
    assert!(
        wait_until(
            || discovery_sockets(runtime).len() == 1,
            Duration::from_secs(3)
        )
        .await,
        "stopping B must leave exactly A's discovery socket"
    );

    let root_after = std::fs::canonicalize(sandbox.workspace("handoff-after-b-stop"))
        .expect("canonicalize post-stop workspace root");
    let (status, output) =
        run_handoff_open(&sandbox, unmatched_home.path(), runtime, &root_after, None).await;
    assert!(
        status.success(),
        "sole remaining instance was unreachable:\n{output}"
    );
    assert!(
        list_workspaces(&client, addr_a, &token_a)
            .await
            .iter()
            .any(|row| row["path"] == root_after.to_string_lossy().as_ref()),
        "devserver A must remain discoverable after B stops"
    );
}

/// A VALUED `--devserver=<port>` under `CHAN_NO_DEVSERVER_HANDOFF` names a
/// specific instance the environment forbids reaching: that contradiction
/// must refuse loudly, naming both sides, and must never fall through to a
/// silent standalone bind. (The bare flag still requests a devserver; under
/// the opt-out, selection is skipped and this test's sandbox falls through to
/// standalone serving.)
#[tokio::test]
async fn valued_devserver_selector_refuses_under_handoff_opt_out() {
    let sandbox = Sandbox::new();
    let root = sandbox.workspace("optout-refusal");
    // `sandbox.command()` sets CHAN_NO_DEVSERVER_HANDOFF=1; the `--timeout`
    // bounds the mutated (fall-through) outcome so a regression exits with a
    // served-standalone transcript instead of wedging the test.
    let mut cmd = sandbox.command();
    cmd.arg("serve")
        .arg(&root)
        .arg("--here")
        .args(["--port", "0", "--timeout", "1s", "--no-browser"])
        .arg("--devserver=9999");
    let mut child = cmd.spawn().expect("spawn chan serve");
    let out = Transcript::capture(&mut child);
    let mut command = Server { child, out };
    let (status, _) = wait_exit(&mut command, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| panic!("refusal did not exit:\n{}", command.out.dump()));
    let dump = command.out.dump();
    assert!(!status.success(), "refusal must exit nonzero:\n{dump}");
    assert!(dump.contains("--devserver=9999"), "{dump}");
    assert!(dump.contains("CHAN_NO_DEVSERVER_HANDOFF"), "{dump}");
    assert!(
        !dump.contains("http://127.0.0.1:"),
        "no standalone server may bind on a refused selector:\n{dump}"
    );
}

/// The devserver's stable control-socket names in `dir`
/// (`chan-control-s<identity+prefix hash>.sock`), sorted. The short
/// single-hash name keeps the full path under the macOS 104-byte
/// `sun_path` cap; the `s` marker separates it from the pid-scoped
/// `chan-control-<pid>-<rand>.sock` names.
fn stable_control_sockets(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .filter(|name| name.starts_with("chan-control-s") && name.ends_with(".sock"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// A devserver restart must keep `cs` working in shells opened BEFORE the
/// restart: the control-socket path derives from the persisted library id
/// (not the pid), so the new instance rebinds the exact path already baked
/// into every pre-restart `$CHAN_CONTROL_SOCKET`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_restart_rebinds_the_same_control_socket_paths() {
    let sandbox = Sandbox::new();
    let (mut server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let port = addr.port();
    let before = stable_control_sockets(sandbox.runtime.path());
    assert!(
        !before.is_empty(),
        "devserver mints stable control sockets:\n{}",
        server.out.dump()
    );

    send_signal(server.pid(), "TERM");
    wait_exit(&mut server, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| panic!("devserver did not exit on SIGTERM:\n{}", server.out.dump()));
    drop(server);

    let (server, _addr) = spawn_devserver(&sandbox, port).await;
    let after = stable_control_sockets(sandbox.runtime.path());
    assert_eq!(
        before,
        after,
        "restart rebinds the same stable control sockets:\n{}",
        server.out.dump()
    );

    // A client holding a pre-restart $CHAN_CONTROL_SOCKET value reaches the
    // new instance.
    let pre_restart_path = sandbox.runtime.path().join(&before[0]);
    let reply =
        chan_shell::send_control_request(&pre_restart_path, chan_shell::ControlRequest::Identify)
            .await
            .expect("identify over the pre-restart control socket path");
    let identity: serde_json::Value = serde_json::from_str(&reply).expect("identity json");
    assert_eq!(identity["kind"], "devserver");
}

/// A piped status hides the token, while `--url` prints the URL built from the
/// persisted token of the same running daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chan_service_status_url_reads_persisted_token() {
    let sandbox = Sandbox::new();
    let client = http();
    let (port, started) = start_chan_service_on_free_port(&sandbox, None, "start status daemon");
    assert!(
        started.status.success(),
        "daemon start failed: {:?}",
        started.status
    );
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    wait_devserver_up(&client, addr).await;

    let config = sandbox.chan_home.path().join("devserver/config.json");
    let stored: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&config).expect("read persisted devserver config"),
    )
    .expect("parse persisted devserver config");
    let token = stored["devserver_token"]
        .as_str()
        .expect("persisted devserver token")
        .to_owned();
    let shown = sandbox
        .command()
        .args(["devserver", "status", "--service=chan", "--url"])
        .output()
        .expect("status with URL");
    let hidden = sandbox
        .command()
        .args(["devserver", "status", "--service=chan"])
        .output()
        .expect("status with piped stdout");
    let stopped = sandbox
        .command()
        .args(["devserver", "stop", "--service=chan"])
        .output()
        .expect("stop status daemon");
    assert!(
        stopped.status.success(),
        "daemon stop failed: {:?}",
        stopped.status
    );
    assert!(
        wait_devserver_down(&client, addr).await,
        "daemon still answered after stop"
    );

    assert!(
        shown.status.success(),
        "status --url failed: {:?}",
        shown.status
    );
    assert!(
        hidden.status.success(),
        "status failed: {:?}",
        hidden.status
    );
    let shown = String::from_utf8_lossy(&shown.stdout);
    let hidden = String::from_utf8_lossy(&hidden.stdout);
    let expected = format!("http://127.0.0.1:{port}/?t={token}");
    assert!(
        shown.contains(&expected),
        "status did not print the persisted launch URL"
    );
    assert!(!hidden.contains("?t="), "piped status printed a token URL");
    assert!(
        hidden.contains("--url"),
        "piped status omitted the URL flag hint"
    );
}

/// A running daemon can retain its in-memory token when the config file cannot
/// be read; status names the missing file and never prints a guessed URL.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chan_service_status_without_config_names_missing_token() {
    let sandbox = Sandbox::new();
    let client = http();
    let (port, started) =
        start_chan_service_on_free_port(&sandbox, None, "start missing-token daemon");
    assert!(
        started.status.success(),
        "daemon start failed: {:?}",
        started.status
    );
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    wait_devserver_up(&client, addr).await;

    let config = sandbox.chan_home.path().join("devserver/config.json");
    let saved = config.with_extension("json.saved");
    std::fs::rename(&config, &saved).expect("hide persisted token");
    let missing = sandbox
        .command()
        .args(["devserver", "status", "--service=chan", "--url"])
        .output()
        .expect("status without persisted token");
    std::fs::rename(&saved, &config).expect("restore persisted token");
    let stopped = sandbox
        .command()
        .args(["devserver", "stop", "--service=chan"])
        .output()
        .expect("stop missing-token daemon");
    assert!(
        stopped.status.success(),
        "daemon stop failed: {:?}",
        stopped.status
    );
    assert!(
        wait_devserver_down(&client, addr).await,
        "daemon still answered after stop"
    );
    let down = sandbox
        .command()
        .args(["devserver", "status", "--service=chan", "--url"])
        .output()
        .expect("status after stop");

    assert!(
        missing.status.success(),
        "status without token failed: {:?}",
        missing.status
    );
    assert!(
        down.status.success(),
        "status after stop failed: {:?}",
        down.status
    );
    let missing = String::from_utf8_lossy(&missing.stdout);
    let down = String::from_utf8_lossy(&down.stdout);
    assert!(
        missing.contains("running"),
        "missing-token status lost its state"
    );
    assert!(
        missing.contains(&config.display().to_string()),
        "missing token path absent"
    );
    assert!(!missing.contains("http://"), "missing token yielded a URL");
    assert!(
        down.contains("not running"),
        "stopped status lost its state"
    );
    assert!(!down.contains("http://"), "stopped status yielded a URL");
}

/// The portable `--service=chan` backend starts a detached daemon, reports
/// status from its pidfile, lets a joiner detach without stopping it, restarts
/// onto a new port, and stops idempotently.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chan_service_start_status_join_restart_stop() {
    let sandbox = Sandbox::new();
    let client = http();

    let (port, out) = start_chan_service_on_free_port(&sandbox, None, "start chan service");
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let (stdout, stderr) = assert_output_ok(out, "chan service start");
    assert!(
        stdout.contains("CHAN_DEVSERVER_TOKEN="),
        "start must surface the token marker: stdout={stdout:?} stderr={stderr:?}"
    );
    let launch_prefix = format!("chan devserver: listening on http://127.0.0.1:{port}/?t=");
    assert!(
        stdout
            .split_once("CHAN_DEVSERVER_TOKEN=")
            .is_some_and(|(before, _)| before.lines().any(|line| line.starts_with(&launch_prefix))),
        "the self-managed start did not print its bound launch URL before the marker"
    );
    wait_devserver_up(&client, addr).await;
    let first_pid = daemon_pid(&sandbox);
    assert!(pid_alive(first_pid), "daemon pid {first_pid} should run");
    assert_daemon_runs_in_chan_home(&sandbox, first_pid);

    let out = sandbox
        .command()
        .arg("devserver")
        .arg("status")
        .arg("--service=chan")
        .output()
        .expect("status chan service");
    let (stdout, _stderr) = assert_output_ok(out, "chan service status");
    assert!(stdout.contains("running"), "status output: {stdout}");
    assert!(
        stdout.contains(&port.to_string()),
        "status output: {stdout}"
    );
    assert!(!stdout.contains("?t="), "piped status exposed a token URL");
    assert!(
        stdout.contains("--url"),
        "piped status omitted the URL flag hint"
    );

    let mut join_command = sandbox.command();
    join_command
        .arg("devserver")
        .arg("join")
        .arg("--service=chan")
        .args(["--bind", "127.0.0.1"])
        .args(["--port", &port.to_string()])
        .stdin(Stdio::piped());
    let mut join_child = join_command.spawn().expect("join chan service");
    let join_stdin = join_child.stdin.take().expect("piped join stdin");
    let join_out = Transcript::capture(&mut join_child);
    let mut join = Server {
        child: join_child,
        out: join_out,
    };
    join.out
        .wait_for(
            "attached to the running self-managed daemon",
            Duration::from_secs(15),
        )
        .await
        .unwrap_or_else(|| panic!("join never attached:\n{}", join.out.dump()));
    // SSH and the desktop control terminal close the joiner's non-TTY stdin
    // when their transport goes away. The join must treat that EOF like a
    // clean detach instead of becoming a healthy orphan forever.
    drop(join_stdin);
    let (status, _elapsed) = wait_exit(&mut join, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| panic!("join did not detach after stdin EOF:\n{}", join.out.dump()));
    assert!(status.success(), "join detach exit not clean: {status:?}");
    wait_devserver_up(&client, addr).await;
    assert!(
        pid_alive(first_pid),
        "daemon pid {first_pid} should survive join detach"
    );

    let (restart_port, out) =
        start_chan_service_on_free_port(&sandbox, Some("restart"), "restart chan service");
    let restart_addr: SocketAddr = format!("127.0.0.1:{restart_port}").parse().unwrap();
    let (_stdout, _stderr) = assert_output_ok(out, "chan service restart");
    assert!(
        wait_devserver_down(&client, addr).await,
        "old daemon address {addr} still answered after restart"
    );
    wait_devserver_up(&client, restart_addr).await;
    let restarted_pid = daemon_pid(&sandbox);
    assert!(
        pid_alive(restarted_pid),
        "restarted daemon pid {restarted_pid} should run"
    );
    assert_daemon_runs_in_chan_home(&sandbox, restarted_pid);

    let out = sandbox
        .command()
        .arg("devserver")
        .arg("stop")
        .arg("--service=chan")
        .output()
        .expect("stop chan service");
    let (_stdout, _stderr) = assert_output_ok(out, "chan service stop");
    assert!(
        wait_devserver_down(&client, restart_addr).await,
        "daemon still answered after stop"
    );

    let out = sandbox
        .command()
        .arg("devserver")
        .arg("status")
        .arg("--service=chan")
        .output()
        .expect("status stopped chan service");
    let (stdout, _stderr) = assert_output_ok(out, "chan service stopped status");
    assert!(stdout.contains("not running"), "status output: {stdout}");
    assert!(!stdout.contains("http://"), "stopped status printed a URL");
}

/// An attached `chan devserver join` must ride out a stalled daemon AND a
/// `chan devserver restart` instead of exiting: the join process IS the
/// desktop connection (the connect script blocks on it), so a join that dies
/// on a bounce tears down every workspace window and blocks reconnect until
/// the control terminal is closed by hand. The watchdog's grace window
/// narrates the outage, re-pins to the restarted daemon's pid, and a later
/// Ctrl-C still detaches with exit 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chan_service_join_survives_stall_and_restart() {
    let sandbox = Sandbox::new();
    let client = http();

    let (port, out) = start_chan_service_on_free_port(&sandbox, None, "start chan service");
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    assert_output_ok(out, "chan service start");
    wait_devserver_up(&client, addr).await;
    let first_pid = daemon_pid(&sandbox);

    let mut join_command = sandbox.command();
    join_command
        .arg("devserver")
        .arg("join")
        .arg("--service=chan")
        .args(["--bind", "127.0.0.1"])
        .args(["--port", &port.to_string()])
        .stdin(Stdio::piped());
    let mut join_child = join_command.spawn().expect("join chan service");
    let _join_stdin = join_child.stdin.take().expect("piped join stdin");
    let join_out = Transcript::capture(&mut join_child);
    let mut join = Server {
        child: join_child,
        out: join_out,
    };
    join.out
        .wait_for(
            "attached to the running self-managed daemon",
            Duration::from_secs(15),
        )
        .await
        .unwrap_or_else(|| panic!("join never attached:\n{}", join.out.dump()));

    // A stalled daemon (SIGSTOP) stays alive but misses health probes. The
    // grace window must narrate the outage without ending the join, then
    // recover as soon as SIGCONT lets probes answer.
    // The stall lasts exactly as long as the narration takes to appear, well
    // inside the grace.
    send_signal(first_pid, "STOP");
    join.out
        .wait_for(
            "lost contact with the self-managed daemon",
            Duration::from_secs(30),
        )
        .await
        .unwrap_or_else(|| panic!("join never narrated the stall:\n{}", join.out.dump()));
    send_signal(first_pid, "CONT");
    join.out
        .wait_for("answering again", Duration::from_secs(30))
        .await
        .unwrap_or_else(|| panic!("join never narrated recovery:\n{}", join.out.dump()));
    assert!(
        join.child.try_wait().expect("try_wait join").is_none(),
        "join died across the stall:\n{}",
        join.out.dump()
    );

    // Restart on the SAME port -- the address the join resolved and probes.
    // The old pid dies for good, so surviving requires adopting the new one.
    let out = sandbox
        .command()
        .arg("devserver")
        .arg("restart")
        .arg("--service=chan")
        .args(["--bind", "127.0.0.1"])
        .args(["--port", &port.to_string()])
        .output()
        .expect("restart chan service");
    assert_output_ok(out, "chan service restart");
    wait_devserver_up(&client, addr).await;
    let restarted_pid = daemon_pid(&sandbox);
    assert_ne!(first_pid, restarted_pid, "restart must spawn a new pid");

    let repin_line = join
        .out
        .wait_for("restarted (pid", Duration::from_secs(30))
        .await
        .unwrap_or_else(|| panic!("join never adopted the new daemon:\n{}", join.out.dump()));
    assert!(
        repin_line.contains(&format!("-> {restarted_pid})")),
        "re-pin line must adopt the restarted pid {restarted_pid}: {repin_line}"
    );
    assert!(
        join.child.try_wait().expect("try_wait join").is_none(),
        "join died across the restart:\n{}",
        join.out.dump()
    );

    // The re-pinned join still honors the detach contract: Ctrl-C exits 0
    // and leaves the (new) daemon running.
    send_signal(join.pid(), "INT");
    let (status, _elapsed) = wait_exit(&mut join, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| panic!("join did not detach:\n{}", join.out.dump()));
    assert!(
        status.success(),
        "join detach exit not clean: {status:?}\n{}",
        join.out.dump()
    );
    assert!(
        pid_alive(restarted_pid),
        "daemon pid {restarted_pid} should survive join detach"
    );

    let out = sandbox
        .command()
        .arg("devserver")
        .arg("stop")
        .arg("--service=chan")
        .output()
        .expect("stop chan service");
    assert_output_ok(out, "chan service stop");
}

/// Re-running start against the same bind returns successfully and leaves the
/// original daemon in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chan_service_start_is_idempotent() {
    let sandbox = Sandbox::new();

    let (port, out) = start_chan_service_on_free_port(&sandbox, None, "first chan service start");
    let (_stdout, _stderr) = assert_output_ok(out, "first chan service start");
    let first_pid = daemon_pid(&sandbox);

    // The second start deliberately reuses the exact same port: that is the
    // bind it must recognize as already served.
    let out = sandbox
        .command()
        .arg("devserver")
        .arg("start")
        .arg("--service=chan")
        .args(["--bind", "127.0.0.1"])
        .args(["--port", &port.to_string()])
        .output()
        .expect("second chan service start");
    let (_stdout, stderr) = assert_output_ok(out, "second chan service start");
    let second_pid = daemon_pid(&sandbox);
    assert_eq!(first_pid, second_pid, "idempotent start must keep pid");
    assert!(
        stderr.contains("already running"),
        "second start should report idempotency: {stderr}"
    );

    let out = sandbox
        .command()
        .arg("devserver")
        .arg("stop")
        .arg("--service=chan")
        .output()
        .expect("stop chan service");
    let (_stdout, _stderr) = assert_output_ok(out, "stop chan service");
}

/// A leaked pidfile without a held daemon flock is stale and must be cleared
/// instead of reported as running or signalled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chan_service_status_clears_stale_pidfile() {
    let sandbox = Sandbox::new();
    let record_path = daemon_record_path(&sandbox);
    std::fs::create_dir_all(record_path.parent().unwrap()).unwrap();
    std::fs::write(
        &record_path,
        serde_json::json!({
            "pid": 999999999u32,
            "creation_time": 0u64,
            "addr": "127.0.0.1:8787",
            "started_at": "2026-01-01T00:00:00Z"
        })
        .to_string(),
    )
    .unwrap();

    let out = sandbox
        .command()
        .arg("devserver")
        .arg("status")
        .arg("--service=chan")
        .output()
        .expect("status stale chan service");
    let (stdout, _stderr) = assert_output_ok(out, "status stale chan service");
    assert!(stdout.contains("not running"), "status output: {stdout}");
    assert!(
        !record_path.exists(),
        "status should remove stale pidfile {}",
        record_path.display()
    );
}

/// A devserver with a live PTY on a mounted workspace must leave no orphan
/// process when it shuts down: SIGINT it, and the shell the tenant spawned is
/// gone once the process exits. This is the orphan-PTY guarantee reachable
/// over the binary. (The synchronous disconnect/forget reap of a control
/// terminal is `WorkspaceHost::close_terminal_tenant`, which the desktop calls
/// in-process -- there is no management route for it -- so it is covered by
/// `chan-server`'s unit tests and a hand-smoke, not here. The workspace-forget
/// route reaps lazily via the idle pruner, so it makes no synchronous promise
/// to assert.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_shutdown_reaps_tenant_pty() {
    let sandbox = Sandbox::new();
    let (mut server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let token = devserver_token(&server);
    let client = http();

    let root = sandbox.workspace("reap-ws");
    let prefix = mount_workspace(&client, addr, &token, &root).await;
    let ws_token = list_workspaces(&client, addr, &token)
        .await
        .into_iter()
        .find(|e| e["prefix"] == prefix)
        .and_then(|e| e["token"].as_str().map(str::to_string))
        .expect("mounted workspace token");

    // The shell records its own pid (which `exec` keeps as the sleep's pid)
    // so the test can prove that exact process dies on shutdown.
    let pid_file = sandbox.scratch.path().join("pty.pid");
    let command = format!(
        "echo $$ > '{}'; exec sleep 1000000",
        pid_file.to_string_lossy()
    );
    let status =
        spawn_tenant_terminal(&client, addr, &prefix, &ws_token, "reaptest", &command).await;
    assert!(status.is_success(), "tenant terminal create -> {status}");

    let pid = read_pid(&pid_file).await;
    assert!(
        pid_alive(pid),
        "PTY child {pid} should be running before shutdown"
    );

    send_signal(server.pid(), "INT");
    let (status, _elapsed) = wait_exit(&mut server, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| panic!("devserver did not exit on SIGINT:\n{}", server.out.dump()));
    assert!(
        status.success(),
        "devserver SIGINT exit not clean: {status:?}"
    );

    assert!(
        wait_until(|| !pid_alive(pid), Duration::from_secs(10)).await,
        "PTY child {pid} survived the devserver shutdown (orphaned)"
    );
}

/// SIGKILL a `chan devserver` that has a workspace mounted: the advisory flock
/// must release (a standalone serve on the same root then starts), and a fresh
/// devserver on the same HOME must come back with the same token and re-mount
/// the workspace from its persisted config.
///
/// Token equality here is WITHIN-ROTATION-WINDOW stability, not
/// mint-once-forever: the first boot stamps `token_minted_at`, and a restart
/// keeps the token only until it outlives DEVSERVER_TOKEN_MAX_AGE_SECS (30
/// days) or an operator runs `chan devserver rotate-token` (see
/// devserver_rotate_token_retires_the_old_bearer_and_survives_restart).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_sigkill_releases_flock_and_survives_config() {
    let sandbox = Sandbox::new();
    let root = sandbox.workspace("survivor");

    let (mut first, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let port = addr.port();
    let token1 = devserver_token(&first);
    let client = http();
    let initial_windows = list_library_windows(&client, addr, &token1).await;
    assert_eq!(
        initial_windows.len(),
        1,
        "fresh devserver has one initial terminal: {initial_windows:?}"
    );
    let initial_window_id = initial_windows[0]["window_id"]
        .as_str()
        .expect("initial terminal window id")
        .to_string();
    let prefix = mount_workspace(&client, addr, &token1, &root).await;

    // Hard kill: no chance to run cleanup, so this proves the kernel-released
    // advisory flock and the atomic config write carry the resilience.
    first.child.kill().expect("SIGKILL devserver");
    first.child.wait().expect("reap killed devserver");

    // Flock freed by the dead process: a standalone serve on the root starts.
    {
        let (_serve, _serve_addr) = spawn_serve(&sandbox, &root, true).await;
        // Dropped here, releasing the flock again before the devserver returns.
    }

    // Same HOME + port: the persisted token survives and the workspace
    // re-mounts on boot.
    let (second, addr2) = spawn_devserver(&sandbox, port).await;
    let token2 = devserver_token(&second);
    assert_eq!(
        token1, token2,
        "devserver token must persist across SIGKILL (within-rotation-window \
         stability: the fresh mint stamped token_minted_at, so this restart \
         sits inside the 30-day window)"
    );

    let entries = list_workspaces(&client, addr2, &token2).await;
    assert!(
        entries.iter().any(|e| e["prefix"] == prefix),
        "workspace did not re-mount from persisted config: {entries:?}"
    );
    let restored_windows = list_library_windows(&client, addr2, &token2).await;
    assert_eq!(
        restored_windows.len(),
        1,
        "restart must not duplicate the initial terminal: {restored_windows:?}"
    );
    assert_eq!(
        restored_windows[0]["window_id"].as_str(),
        Some(initial_window_id.as_str()),
        "restart preserves the existing terminal record"
    );
}

/// The rotation contract end to end: an operator rotation through the live
/// management API retires the old bearer IMMEDIATELY, a SIGKILL + restart on
/// the same HOME comes back with the ROTATED token (the stability window
/// restarts at the rotation's mint), the pre-rotation token stays dead across
/// the restart, and the persisted workspace set still re-mounts. Red mutation:
/// leave `require_bearer` (or the launcher gates) reading a copy of the
/// pre-rotation token, or rotate without persisting -- either fails an assert
/// below.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_rotate_token_retires_the_old_bearer_and_survives_restart() {
    let sandbox = Sandbox::new();
    let root = sandbox.workspace("rotated");

    let (mut first, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let port = addr.port();
    let token1 = devserver_token(&first);
    let client = http();
    let prefix = mount_workspace(&client, addr, &token1, &root).await;

    // Rotate through the live management API under the current bearer.
    let res = client
        .post(format!("http://{addr}/api/devserver/rotate-token"))
        .bearer_auth(&token1)
        .send()
        .await
        .expect("rotate-token request");
    assert!(
        res.status().is_success(),
        "rotate-token -> {}",
        res.status()
    );
    let rotated: serde_json::Value = res.json().await.expect("rotate-token response json");
    let token_new = rotated["token"]
        .as_str()
        .expect("rotate-token response carries the new token")
        .to_string();
    assert_ne!(token1, token_new, "rotation must mint a different bearer");

    // The old bearer dies on the very next request; the new one authorizes.
    let res = client
        .get(format!("http://{addr}/api/devserver/workspaces"))
        .bearer_auth(&token1)
        .send()
        .await
        .expect("old-token probe");
    assert_eq!(
        res.status().as_u16(),
        401,
        "the pre-rotation bearer must stop authorizing on the live server"
    );
    let entries = list_workspaces(&client, addr, &token_new).await;
    assert!(
        entries.iter().any(|e| e["prefix"] == prefix),
        "the rotated bearer must serve the management API: {entries:?}"
    );

    // SIGKILL (no shutdown flush): proves the rotation PERSISTED at rotation
    // time. The restart re-emits the marker with the rotated token.
    first.child.kill().expect("SIGKILL devserver");
    first.child.wait().expect("reap killed devserver");
    let (second, addr2) = spawn_devserver(&sandbox, port).await;
    let token2 = devserver_token(&second);
    assert_eq!(
        token_new, token2,
        "the restart must come back with the ROTATED token, not the original"
    );
    let res = client
        .get(format!("http://{addr2}/api/devserver/workspaces"))
        .bearer_auth(&token1)
        .send()
        .await
        .expect("old-token probe after restart");
    assert_eq!(
        res.status().as_u16(),
        401,
        "the pre-rotation bearer must stay dead across the restart"
    );
    let entries = list_workspaces(&client, addr2, &token2).await;
    assert!(
        entries.iter().any(|e| e["prefix"] == prefix),
        "workspace did not re-mount after rotate + restart: {entries:?}"
    );
}

/// The library-owned first-open rule, at the process boundary: a FRESH
/// devserver provisions exactly one `kind=terminal` window so a plain client
/// (a browser, not just the desktop) sees a window on connect. Discarding that
/// window then restarting the devserver on the same HOME must come back with
/// ZERO windows -- the first-open marker persisted under `~/.chan/devserver/`,
/// so "closed it → reopening has no terminal" holds for the headless library
/// exactly as for the desktop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devserver_first_open_mints_one_terminal_then_honors_the_marker() {
    let sandbox = Sandbox::new();
    let client = http();

    // Fresh devserver: exactly one terminal window in the library feed.
    let (mut first, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let port = addr.port();
    let token = devserver_token(&first);
    let windows = list_library_windows(&client, addr, &token).await;
    assert_eq!(
        windows.len(),
        1,
        "fresh devserver must mint exactly one window, got: {windows:?}"
    );
    assert_eq!(
        windows[0]["kind"], "terminal",
        "the first-open window is a terminal: {windows:?}"
    );
    let window_id = windows[0]["window_id"]
        .as_str()
        .expect("window_id field")
        .to_string();

    // Discard the terminal (the user closes it for good), then shut the
    // devserver down cleanly so the marker is durably persisted.
    let status = discard_library_window(&client, addr, &token, &window_id).await;
    assert_eq!(
        status,
        reqwest::StatusCode::NO_CONTENT,
        "discard the only terminal window"
    );
    assert!(
        list_library_windows(&client, addr, &token).await.is_empty(),
        "feed empty right after the discard"
    );
    send_signal(first.pid(), "INT");
    let (exit, _) = wait_exit(&mut first, EXIT_BUDGET)
        .await
        .unwrap_or_else(|| panic!("devserver did not exit on SIGINT:\n{}", first.out.dump()));
    assert!(exit.success(), "devserver SIGINT exit not clean: {exit:?}");

    // Restart on the same HOME: the marker is set, so NO terminal re-mints.
    let (second, addr2) = spawn_devserver(&sandbox, port).await;
    let token2 = devserver_token(&second);
    let after = list_library_windows(&client, addr2, &token2).await;
    assert!(
        after.is_empty(),
        "restart after the discard must mint no terminal (marker honored): {after:?}"
    );
}

/// Close then immediately reopen the same root in a tight loop: every mount
/// must succeed, proving the close path waits for the flock to release before
/// returning so the next mount never races a lingering lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_then_reopen_under_pressure() {
    let sandbox = Sandbox::new();
    let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let token = devserver_token(&server);
    let client = http();
    let root = sandbox.workspace("churn");

    for round in 0..10 {
        let prefix = mount_workspace(&client, addr, &token, &root).await;
        let deleted = forget_workspace(&client, addr, &token, &prefix).await;
        assert_eq!(
            deleted,
            reqwest::StatusCode::NO_CONTENT,
            "round {round}: DELETE status"
        );
    }
    // A final mount still succeeds, leaving the host in a clean state.
    let _final = mount_workspace(&client, addr, &token, &root).await;
}

/// A `chan close <path>` reaches the devserver through the per-tenant control
/// socket. The served tenant is gone immediately, and the management API must
/// report the row as off with no stale tenant token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chan_close_marks_devserver_workspace_off() {
    let sandbox = Sandbox::new();
    let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let token = devserver_token(&server);
    let client = http();
    let root = sandbox.workspace("close-state");

    let prefix = mount_workspace(&client, addr, &token, &root).await;
    let before = list_workspaces(&client, addr, &token)
        .await
        .into_iter()
        .find(|row| row["prefix"] == prefix)
        .expect("mounted row");
    assert_eq!(before["on"], true);
    assert_eq!(before["status"], "running");
    assert!(
        !before["token"].as_str().unwrap_or_default().is_empty(),
        "mounted workspace carries a tenant token"
    );

    let out = sandbox
        .command()
        .arg("close")
        .arg(&root)
        .output()
        .expect("run chan close");
    assert!(
        out.status.success(),
        "chan close failed: status={:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("closed"),
        "chan close did not report success: {}",
        String::from_utf8_lossy(&out.stdout),
    );

    let after = list_workspaces(&client, addr, &token)
        .await
        .into_iter()
        .find(|row| row["prefix"] == prefix)
        .expect("closed row stays registered");
    assert_eq!(after["on"], false);
    assert_eq!(after["status"], "stopped");
    assert_eq!(after["token"], "");
}

/// A `chan workspace forget <path>` reaches the same devserver control socket
/// but asks the host to forget the workspace. The management API must drop the
/// row immediately rather than retaining the devserver's stale in-memory record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_forget_drops_devserver_workspace() {
    let sandbox = Sandbox::new();
    let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let token = devserver_token(&server);
    let client = http();
    let root = sandbox.workspace("close-remove-state");

    let prefix = mount_workspace(&client, addr, &token, &root).await;
    assert!(
        list_workspaces(&client, addr, &token)
            .await
            .iter()
            .any(|row| row["prefix"] == prefix),
        "mounted workspace should be listed before removal"
    );

    let out = sandbox
        .command()
        .args(["workspace", "forget"])
        .arg(&root)
        .output()
        .expect("run chan workspace forget");
    assert!(
        out.status.success(),
        "chan workspace forget failed: status={:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );

    let after = list_workspaces(&client, addr, &token).await;
    assert!(
        after.iter().all(|row| row["prefix"] != prefix),
        "removed workspace must disappear from devserver list: {after:?}"
    );
}

fn devserver_overlay_rows(home: &Path) -> Vec<serde_json::Value> {
    let path = home.join("devserver/workspaces.json");
    serde_json::from_slice(&std::fs::read(path).expect("devserver overlay file"))
        .expect("devserver overlay rows")
}

fn persisted_devserver_windows(home: &Path) -> Vec<serde_json::Value> {
    let path = home.join("devserver/windows.json");
    serde_json::from_slice(&std::fs::read(path).expect("devserver windows file"))
        .expect("persisted devserver windows")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_forget_keeps_an_off_row_when_an_unreachable_holder_owns_its_lock() {
    let sandbox = Sandbox::new();
    let (devserver, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let client = http();
    let token = devserver_token(&devserver);
    let root = std::fs::canonicalize(sandbox.workspace("off-locked")).unwrap();
    let prefix = mount_workspace(&client, addr, &token, &root).await;
    let window = client
        .post(format!("http://{addr}/api/library/windows"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "kind": "workspace", "workspace_path": root }))
        .send()
        .await
        .expect("mint workspace window");
    assert!(window.status().is_success(), "mint: {window:?}");
    let close = sandbox.command().arg("close").arg(&root).output().unwrap();
    assert!(close.status.success(), "{close:?}");

    let (holder, _) = spawn_serve(&sandbox, &root, false).await;
    let library =
        chan_workspace::Library::open_at(sandbox.chan_home.path().join("config.toml")).unwrap();
    let paths = library.workspace_paths_for(&root).unwrap();
    assert_eq!(
        chan_workspace::lock::read_lock_record(&paths.lock)
            .expect("holder lock record")
            .pid,
        holder.pid()
    );
    assert!(!chan_workspace::lock::is_free(&paths.lock));
    let socket_prefix = format!("chan-control-{}-", holder.pid());
    let sockets: Vec<_> = std::fs::read_dir(sandbox.runtime.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&socket_prefix) && name.ends_with(".sock"))
        })
        .collect();
    assert!(!sockets.is_empty(), "holder had no PID control socket");
    for socket in sockets {
        std::fs::remove_file(socket).unwrap();
    }

    let overlay_before = devserver_overlay_rows(sandbox.chan_home.path());
    assert!(overlay_before
        .iter()
        .any(|row| { row["path"] == root.to_string_lossy().as_ref() && row["on"] == false }));
    let windows_before = persisted_devserver_windows(sandbox.chan_home.path());
    assert!(windows_before
        .iter()
        .any(|row| { row["workspace_path"] == root.to_string_lossy().as_ref() }));
    let list_before = list_workspaces(&client, addr, &token).await;
    assert!(list_before.iter().any(|row| row["prefix"] == prefix));
    let feed_before = list_library_windows(&client, addr, &token).await;

    let forget = sandbox
        .command()
        .args(["workspace", "forget"])
        .arg(&root)
        .output()
        .unwrap();
    assert_eq!(forget.status.code(), Some(1), "{forget:?}");
    let rows = chan_workspace::Library::open_at(sandbox.chan_home.path().join("config.toml"))
        .unwrap()
        .list_workspaces();
    assert!(rows.iter().any(|row| row.root_path == root), "{rows:?}");
    assert_eq!(
        devserver_overlay_rows(sandbox.chan_home.path()),
        overlay_before,
        "forget must not ask the devserver to remove an off row while another process holds its lock"
    );
    assert_eq!(
        persisted_devserver_windows(sandbox.chan_home.path()),
        windows_before,
        "forget must preserve the off workspace's window records"
    );
    assert_eq!(list_workspaces(&client, addr, &token).await, list_before);
    assert_eq!(
        list_library_windows(&client, addr, &token).await,
        feed_before
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_forget_of_an_off_devserver_row_clears_the_overlay_and_restart() {
    let sandbox = Sandbox::new();
    let (mut server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let client = http();
    let token = devserver_token(&server);
    let root = std::fs::canonicalize(sandbox.workspace("off-forget")).unwrap();
    let _prefix = mount_workspace(&client, addr, &token, &root).await;

    let close = sandbox.command().arg("close").arg(&root).output().unwrap();
    assert!(close.status.success(), "{close:?}");
    let off = devserver_overlay_rows(sandbox.chan_home.path());
    assert!(
        off.iter()
            .any(|row| row["path"] == root.to_string_lossy().as_ref() && row["on"] == false),
        "{off:?}\n{close:?}"
    );
    let close_again = sandbox.command().arg("close").arg(&root).output().unwrap();
    assert!(close_again.status.success(), "{close_again:?}");
    assert!(
        String::from_utf8_lossy(&close_again.stdout).contains("(not served:"),
        "{close_again:?}"
    );

    let forget = sandbox
        .command()
        .args(["workspace", "forget"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(forget.status.success(), "{forget:?}");
    let overlay = devserver_overlay_rows(sandbox.chan_home.path());
    assert!(
        overlay
            .iter()
            .all(|row| row["path"] != root.to_string_lossy().as_ref()),
        "off row survived forget: {overlay:?}"
    );
    let list = sandbox
        .command()
        .args(["workspace", "ls"])
        .output()
        .unwrap();
    assert!(list.status.success(), "{list:?}");
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("no workspaces registered"),
        "{list:?}"
    );

    server.child.kill().expect("SIGKILL devserver");
    server.child.wait().expect("reap devserver");
    let (again, addr2) = spawn_devserver(&sandbox, addr.port()).await;
    let token2 = devserver_token(&again);
    let entries = list_workspaces(&client, addr2, &token2).await;
    assert!(
        entries
            .iter()
            .all(|row| row["path"] != root.to_string_lossy().as_ref()),
        "row returned after restart: {entries:?}"
    );
    let list_after = sandbox
        .command()
        .args(["workspace", "ls"])
        .output()
        .unwrap();
    assert!(list_after.status.success(), "{list_after:?}");
    assert!(
        String::from_utf8_lossy(&list_after.stdout).contains("no workspaces registered"),
        "{list_after:?}"
    );
}

/// A close that cannot reach the devserver holding the workspace does not
/// report it closed: the devserver still serves it and its overlay row stays
/// on, so the close fails and names the holder. A close that reaches the
/// devserver then records the off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_that_cannot_reach_the_holding_devserver_fails() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let client = http();
    let token = devserver_token(&server);
    let root = std::fs::canonicalize(sandbox.workspace("unreached")).unwrap();
    let _prefix = mount_workspace(&client, addr, &token, &root).await;
    let on_row = |rows: &[serde_json::Value], on: bool| {
        rows.iter()
            .any(|row| row["path"] == root.to_string_lossy().as_ref() && row["on"] == on)
    };

    // A runtime directory of its own hides the devserver's control sockets.
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::set_permissions(elsewhere.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let unreached = sandbox
        .command_in(sandbox.chan_home.path(), elsewhere.path())
        .arg("close")
        .arg(&root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&unreached.stderr);
    assert!(!unreached.status.success(), "{unreached:?}");
    assert!(
        stderr.contains(&format!("pid {}", server.pid())),
        "{unreached:?}"
    );
    let rows = devserver_overlay_rows(sandbox.chan_home.path());
    assert!(on_row(&rows, true), "{rows:?}");

    let close = sandbox.command().arg("close").arg(&root).output().unwrap();
    assert!(close.status.success(), "{close:?}");
    let rows = devserver_overlay_rows(sandbox.chan_home.path());
    assert!(on_row(&rows, false), "{rows:?}\n{close:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_forget_of_an_off_row_selects_its_own_devserver_library() {
    let sandbox = Sandbox::new();
    let home_a = tempfile::tempdir().unwrap();
    let home_b = tempfile::tempdir().unwrap();
    let home_c = tempfile::tempdir().unwrap();
    let runtime = sandbox.runtime.path();
    let client = http();
    let (server_a, addr_a) =
        spawn_devserver_in_on_free_port(&sandbox, home_a.path(), runtime).await;
    let (server_b, addr_b) =
        spawn_devserver_in_on_free_port(&sandbox, home_b.path(), runtime).await;
    let root_a = std::fs::canonicalize(sandbox.workspace("off-a")).unwrap();
    let root_b = std::fs::canonicalize(sandbox.workspace("on-b")).unwrap();
    mount_workspace(&client, addr_a, &devserver_token(&server_a), &root_a).await;
    mount_workspace(&client, addr_b, &devserver_token(&server_b), &root_b).await;
    let root_c = std::fs::canonicalize(sandbox.workspace("unhosted-c")).unwrap();
    let lib_c = chan_workspace::Library::open_at(home_c.path().join("config.toml")).unwrap();
    lib_c.register_workspace(&root_c).unwrap();
    let unmatched = sandbox
        .command_in(home_c.path(), runtime)
        .args(["workspace", "forget"])
        .arg(&root_c)
        .output()
        .unwrap();
    assert!(unmatched.status.success(), "{unmatched:?}");
    assert!(
        chan_workspace::Library::open_at(home_c.path().join("config.toml"))
            .unwrap()
            .list_workspaces()
            .is_empty()
    );
    let close = sandbox
        .command_in(home_a.path(), runtime)
        .arg("close")
        .arg(&root_a)
        .output()
        .unwrap();
    assert!(close.status.success(), "{close:?}");
    let forget = sandbox
        .command_in(home_a.path(), runtime)
        .args(["workspace", "forget"])
        .arg(&root_a)
        .output()
        .unwrap();
    assert!(forget.status.success(), "{forget:?}");
    let overlay_a = devserver_overlay_rows(home_a.path());
    let overlay_b = devserver_overlay_rows(home_b.path());
    assert!(
        overlay_a
            .iter()
            .all(|row| row["path"] != root_a.to_string_lossy().as_ref()),
        "A: {overlay_a:?}"
    );
    assert!(
        overlay_b
            .iter()
            .any(|row| row["path"] == root_b.to_string_lossy().as_ref()),
        "B: {overlay_b:?}"
    );
    let rows_b = chan_workspace::Library::open_at(home_b.path().join("config.toml"))
        .unwrap()
        .list_workspaces();
    assert!(
        rows_b.iter().any(|row| row.root_path == root_b),
        "{rows_b:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_forget_refuses_two_devservers_for_one_library() {
    let sandbox = Sandbox::new();
    let (first, first_addr) = spawn_devserver_on_free_port(&sandbox).await;
    let (second, second_addr) = spawn_devserver_on_free_port(&sandbox).await;
    let root = std::fs::canonicalize(sandbox.workspace("off-ambiguous")).unwrap();
    let lib =
        chan_workspace::Library::open_at(sandbox.chan_home.path().join("config.toml")).unwrap();
    lib.register_workspace(&root).unwrap();

    let forget = sandbox
        .command()
        .args(["workspace", "forget"])
        .arg(&root)
        .output()
        .unwrap();
    assert_eq!(forget.status.code(), Some(1), "{forget:?}");
    let stderr = String::from_utf8_lossy(&forget.stderr);
    assert!(
        stderr.contains("multiple matching devservers")
            && stderr.contains(&first.pid().to_string())
            && stderr.contains(&second.pid().to_string())
            && stderr.contains(&first_addr.port().to_string())
            && stderr.contains(&second_addr.port().to_string())
            && stderr.contains(&sandbox.chan_home.path().display().to_string()),
        "{stderr}"
    );
    let rows = chan_workspace::Library::open_at(sandbox.chan_home.path().join("config.toml"))
        .unwrap()
        .list_workspaces();
    assert!(rows.iter().any(|row| row.root_path == root), "{rows:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_forget_refuses_when_matching_devserver_has_no_control_socket() {
    let sandbox = Sandbox::new();
    let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let client = http();
    let token = devserver_token(&server);
    let root = std::fs::canonicalize(sandbox.workspace("off-unreachable")).unwrap();
    mount_workspace(&client, addr, &token, &root).await;
    let close = sandbox.command().arg("close").arg(&root).output().unwrap();
    assert!(close.status.success(), "{close:?}");
    let sockets = stable_control_sockets(sandbox.runtime.path());
    assert!(!sockets.is_empty(), "no stable sockets to unlink");
    for socket in sockets {
        std::fs::remove_file(sandbox.runtime.path().join(socket)).unwrap();
    }
    let forget = sandbox
        .command()
        .args(["workspace", "forget"])
        .arg(&root)
        .output()
        .unwrap();
    assert_eq!(forget.status.code(), Some(1), "{forget:?}");
    let stderr = String::from_utf8_lossy(&forget.stderr);
    assert!(
        stderr.contains("devserver")
            && stderr.contains(&server.pid().to_string())
            && stderr.contains(&addr.port().to_string())
            && stderr.contains(&sandbox.chan_home.path().display().to_string()),
        "{stderr}"
    );
    let rows = chan_workspace::Library::open_at(sandbox.chan_home.path().join("config.toml"))
        .unwrap()
        .list_workspaces();
    assert!(rows.iter().any(|row| row.root_path == root), "{rows:?}");
    let overlay = devserver_overlay_rows(sandbox.chan_home.path());
    assert!(
        overlay
            .iter()
            .any(|row| row["path"] == root.to_string_lossy().as_ref()),
        "{overlay:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_forget_keeps_the_row_on_a_devserver_error_answer() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let sandbox = Sandbox::new();
    let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let client = http();
    let token = devserver_token(&server);
    let root = std::fs::canonicalize(sandbox.workspace("off-error")).unwrap();
    mount_workspace(&client, addr, &token, &root).await;
    let close = sandbox.command().arg("close").arg(&root).output().unwrap();
    assert!(close.status.success(), "{close:?}");
    let sockets = stable_control_sockets(sandbox.runtime.path());
    assert!(!sockets.is_empty());
    for socket in sockets {
        std::fs::remove_file(sandbox.runtime.path().join(socket)).unwrap();
    }
    let fake = sandbox
        .runtime
        .path()
        .join("chan-control-s0123456789abcdef.sock");
    let listener = tokio::net::UnixListener::bind(&fake).unwrap();
    let pid = server.pid();
    let responder = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            BufReader::new(read).read_line(&mut line).await.unwrap();
            let request: chan_shell::ControlRequest = serde_json::from_str(&line).unwrap();
            let response = if index == 0 {
                assert!(matches!(&request, chan_shell::ControlRequest::Identify));
                let identity = chan_shell::Identity {
                    kind: chan_shell::ServeKind::Devserver,
                    version: env!("CARGO_PKG_VERSION").into(),
                    pid,
                    library_id: None,
                    workspace_root: None,
                    metadata_key: None,
                };
                chan_shell::ControlResponse::Ok {
                    message: serde_json::to_string(&identity).unwrap(),
                }
            } else {
                chan_shell::ControlResponse::Error {
                    message: "off-row refusal sentinel".into(),
                }
            };
            requests.push(request);
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            write.write_all(&bytes).await.unwrap();
        }
        requests
    });
    let forget = sandbox
        .command()
        .args(["workspace", "forget"])
        .arg(&root)
        .output()
        .unwrap();
    assert_eq!(forget.status.code(), Some(1), "{forget:?}");
    assert!(
        String::from_utf8_lossy(&forget.stderr).contains("off-row refusal sentinel"),
        "{forget:?}"
    );
    let requests = tokio::time::timeout(Duration::from_secs(5), responder)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(requests.as_slice(), [chan_shell::ControlRequest::Identify,
        chan_shell::ControlRequest::Close { path, remove: true, .. }] if path == &root),
        "{requests:?}"
    );
    let rows = chan_workspace::Library::open_at(sandbox.chan_home.path().join("config.toml"))
        .unwrap()
        .list_workspaces();
    assert!(rows.iter().any(|row| row.root_path == root), "{rows:?}");
    let overlay = devserver_overlay_rows(sandbox.chan_home.path());
    assert!(
        overlay
            .iter()
            .any(|row| row["path"] == root.to_string_lossy().as_ref()),
        "{overlay:?}"
    );
}

// ---------------------------------------------------------------------------
// Small async polls.
// ---------------------------------------------------------------------------

async fn read_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        if Instant::now() >= deadline {
            panic!("PTY never wrote its pid file at {}", path.display());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// `--no-settings` on a route that hands the workspace off.
//
// The server `chan serve` binds is what refuses settings writes. Neither
// handoff request carries the flag, so a desktop or a devserver would open
// the workspace with its settings writable. These tests drive the real binary
// against a real devserver and against a stand-in for chan-desktop on the
// sandbox's handoff socket, and read what each attempt left behind.
// ---------------------------------------------------------------------------

/// Extra environment for one serve attempt, as name and value pairs.
type Env<'a> = &'a [(&'a str, &'a str)];

/// One route that binds here under `--no-settings`: its label, its flags, its
/// environment, and whether a desktop is live beside it.
type FallbackCase<'a> = (&'a str, &'a [&'a str], Env<'a>, bool);

/// The spellings of the serve command: the top-level verb, its alias, and the
/// workspace family's verb.
const SERVE_SPELLINGS: [&[&str]; 3] = [&["serve"], &["open"], &["workspace", "serve"]];

/// What one serve attempt did, as its exit, its output, the filesystem and
/// the peer it could have reached show. `peer` lists what the attempt caused
/// there: a request the desktop received, a workspace row or a window on the
/// devserver, a launch of the desktop.
#[derive(Debug, PartialEq)]
struct Attempt {
    spelling: String,
    exited_ok: bool,
    names_no_settings: bool,
    names_standalone: bool,
    bound_a_server: bool,
    root_created: bool,
    peer: Vec<String>,
}

impl Attempt {
    fn observed(
        spelling: &[&str],
        status: ExitStatus,
        output: &str,
        root: &Path,
        peer: Vec<String>,
    ) -> Self {
        Self {
            spelling: spelling.join(" "),
            exited_ok: status.success(),
            names_no_settings: output.contains("--no-settings"),
            names_standalone: output.contains("--standalone"),
            bound_a_server: output.contains("http://127.0.0.1:"),
            root_created: root.exists(),
            peer,
        }
    }

    /// The refusal: a failed exit that names the flag and the way out, with
    /// nothing bound, nothing created and nothing sent.
    fn refused(spelling: &[&str]) -> Self {
        Self {
            spelling: spelling.join(" "),
            exited_ok: false,
            names_no_settings: true,
            names_standalone: true,
            bound_a_server: false,
            root_created: false,
            peer: Vec::new(),
        }
    }

    /// A handoff: the CLI created the root, left `peer` behind and exited
    /// without binding a server.
    fn handed_off(spelling: &[&str], peer: &[String]) -> Self {
        Self {
            spelling: spelling.join(" "),
            exited_ok: true,
            names_no_settings: false,
            names_standalone: false,
            bound_a_server: false,
            root_created: true,
            peer: peer.to_vec(),
        }
    }
}

/// A serve command in the environment of a plain shell in a GUI session: both
/// handoffs allowed, a display present, no SSH session, and no update probe.
/// `APPIMAGE` names what a desktop launch would run, so it and `APPDIR` are
/// cleared unless `env` sets them.
fn serve_command(
    sandbox: &Sandbox,
    spelling: &[&str],
    root: &Path,
    flags: &[&str],
    env: &[(&str, &str)],
) -> Command {
    let mut cmd = sandbox.command();
    cmd.env_remove("CHAN_NO_DESKTOP_HANDOFF")
        .env_remove("CHAN_NO_DEVSERVER_HANDOFF")
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_TTY")
        .env_remove("SSH_CLIENT")
        .env_remove("APPIMAGE")
        .env_remove("APPDIR")
        .env("DISPLAY", ":0")
        .env("CHAN_UPDATE_CHECK", "0")
        .envs(env.iter().copied())
        .args(spelling)
        .arg(root)
        .arg("--here")
        .args(["--port", "0", "--no-browser", "--no-token"])
        .args(flags);
    cmd
}

/// Run one serve attempt to its exit. `--timeout 1s` ends a serve that binds
/// a server instead of exiting, so a route that falls through reports its
/// transcript rather than wedging the test.
async fn serve_attempt(
    sandbox: &Sandbox,
    spelling: &[&str],
    root: &Path,
    flags: &[&str],
    env: &[(&str, &str)],
) -> (ExitStatus, String) {
    let mut cmd = serve_command(sandbox, spelling, root, flags, env);
    cmd.args(["--timeout", "1s"]);
    let mut child = cmd.spawn().expect("spawn chan serve");
    let out = Transcript::capture(&mut child);
    let mut command = Server { child, out };
    // Longer than the 20 s a serve waits for a desktop it launched.
    let (status, _) = wait_exit(&mut command, Duration::from_secs(40))
        .await
        .unwrap_or_else(|| panic!("chan serve did not exit:\n{}", command.out.dump()));
    (status, command.out.dump())
}

/// A stand-in for chan-desktop on the sandbox's handoff socket: it records
/// every request it receives and answers that the window opened.
fn fake_desktop(
    sandbox: &Sandbox,
) -> (
    chan_server::handoff::ListenerHandle,
    Arc<Mutex<Vec<serde_json::Value>>>,
) {
    use chan_server::handoff::{Capabilities, Response, CHAN_VERSION};
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let listener = chan_server::handoff::start_listener(
        sandbox.runtime.path().join("chan-desktop.sock"),
        move |request| {
            seen.lock()
                .unwrap()
                .push(serde_json::to_value(&request).expect("request as json"));
            async {
                Response::Opened {
                    desktop_version: CHAN_VERSION.into(),
                    capabilities: Capabilities {
                        open_local_workspace: true,
                    },
                }
            }
        },
    )
    .expect("bind the fake desktop");
    (listener, requests)
}

/// The requests the fake desktop received since the last call, as
/// `<type> <workspace path>`.
fn desktop_requests(requests: &Mutex<Vec<serde_json::Value>>) -> Vec<String> {
    requests
        .lock()
        .unwrap()
        .drain(..)
        .map(|request| {
            format!(
                "{} {}",
                request["type"].as_str().unwrap_or("?"),
                request["workspace_path"].as_str().unwrap_or("?")
            )
        })
        .collect()
}

/// The directory of the chan binary under test, as the `$APPDIR` an AppImage
/// runtime would set for it.
fn appdir_of_chan() -> String {
    Path::new(env!("CARGO_BIN_EXE_chan"))
        .parent()
        .and_then(Path::to_str)
        .expect("the chan binary's utf-8 directory")
        .to_string()
}

/// A stand-in for the desktop GUI binary. A serve that launches the desktop
/// runs what `$APPIMAGE` names, and this script records that it ran by
/// creating the returned marker.
///
/// The serve runs `$APPIMAGE` only as its own AppImage, one whose runtime set
/// `$APPDIR` to the directory its executable lies in, so a launch sets both:
/// [`appdir_of_chan`] beside this script.
fn desktop_launcher(sandbox: &Sandbox) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let script = sandbox.scratch.path().join("desktop-gui");
    std::fs::write(&script, "#!/bin/sh\n: > \"$0.launched\"\n").expect("write the launcher");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("make the launcher executable");
    let marker = sandbox.scratch.path().join("desktop-gui.launched");
    (script, marker)
}

/// What a serve attempt left on the devserver: a row for `root` in its
/// workspace list, and the change in its window count since `windows`.
async fn devserver_effects(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
    root: &Path,
    windows: &mut usize,
) -> Vec<String> {
    let mut effects = Vec::new();
    let rows = list_workspaces(client, addr, token).await;
    if rows
        .iter()
        .any(|row| row["path"] == root.to_string_lossy().as_ref())
    {
        effects.push("workspace row".to_string());
    }
    let now = list_library_windows(client, addr, token).await.len();
    if now != *windows {
        effects.push(format!("{} window", now as i64 - *windows as i64));
        *windows = now;
    }
    effects
}

/// The sandbox's scratch area with symlinks resolved, so a root under it
/// compares equal to the path the CLI and the devserver report.
fn canonical_scratch(sandbox: &Sandbox) -> PathBuf {
    std::fs::canonicalize(sandbox.scratch.path()).expect("canonicalize the scratch area")
}

/// A live chan-desktop would be handed the workspace, so `--no-settings` is
/// refused under every spelling before the root exists or a request is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_settings_refuses_a_desktop_handoff_before_any_request() {
    let sandbox = Sandbox::new();
    let (_desktop, requests) = fake_desktop(&sandbox);
    let scratch = canonical_scratch(&sandbox);
    let (mut attempts, mut expected, mut transcripts) = (Vec::new(), Vec::new(), String::new());
    for spelling in SERVE_SPELLINGS {
        let root = scratch.join(format!("desktop-{}", spelling.join("-")));
        let (status, output) =
            serve_attempt(&sandbox, spelling, &root, &["--no-settings"], &[]).await;
        let peer = desktop_requests(&requests);
        attempts.push(Attempt::observed(spelling, status, &output, &root, peer));
        expected.push(Attempt::refused(spelling));
        transcripts.push_str(&output);
    }
    assert_eq!(
        attempts, expected,
        "--no-settings with a live desktop:\n{transcripts}"
    );
}

/// A live devserver would mount the workspace and mint a window for it, so
/// `--no-settings` is refused under every spelling before the root exists and
/// with nothing registered on the devserver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_settings_refuses_a_devserver_registration_before_any_mount() {
    let sandbox = Sandbox::new();
    let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let token = devserver_token(&server);
    let client = http();
    let scratch = canonical_scratch(&sandbox);
    let mut windows = list_library_windows(&client, addr, &token).await.len();
    let (mut attempts, mut expected, mut transcripts) = (Vec::new(), Vec::new(), String::new());
    for spelling in SERVE_SPELLINGS {
        let root = scratch.join(format!("devserver-{}", spelling.join("-")));
        let (status, output) =
            serve_attempt(&sandbox, spelling, &root, &["--no-settings"], &[]).await;
        let peer = devserver_effects(&client, addr, &token, &root, &mut windows).await;
        attempts.push(Attempt::observed(spelling, status, &output, &root, peer));
        expected.push(Attempt::refused(spelling));
        transcripts.push_str(&output);
    }
    assert_eq!(
        attempts, expected,
        "--no-settings with a live devserver:\n{transcripts}"
    );
}

/// A forced-desktop serve with no desktop running launches the GUI and then
/// hands it the workspace, so `--no-settings` is refused before the launch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_settings_refuses_before_launching_the_desktop() {
    let sandbox = Sandbox::new();
    let (launcher, launched) = desktop_launcher(&sandbox);
    let root = canonical_scratch(&sandbox).join("launch");
    let appdir = appdir_of_chan();
    let env = [
        ("CHAN_DESKTOP_HANDOFF", "1"),
        ("APPIMAGE", launcher.to_str().expect("utf-8 launcher path")),
        ("APPDIR", appdir.as_str()),
    ];
    let spelling = ["serve"];
    let (status, output) =
        serve_attempt(&sandbox, &spelling, &root, &["--no-settings"], &env).await;
    let peer = if launched.exists() {
        vec!["desktop launched".to_string()]
    } else {
        Vec::new()
    };
    assert_eq!(
        Attempt::observed(&spelling, status, &output, &root, peer),
        Attempt::refused(&spelling),
        "--no-settings on a serve that would launch the desktop:\n{output}"
    );
}

/// Without the flag every spelling still hands the workspace to a live
/// desktop: one request each, naming the root, and a clean exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_without_no_settings_still_hands_off_to_the_desktop() {
    let sandbox = Sandbox::new();
    let (_desktop, requests) = fake_desktop(&sandbox);
    let scratch = canonical_scratch(&sandbox);
    let (mut attempts, mut expected, mut transcripts) = (Vec::new(), Vec::new(), String::new());
    for spelling in SERVE_SPELLINGS {
        let root = scratch.join(format!("desktop-{}", spelling.join("-")));
        let (status, output) = serve_attempt(&sandbox, spelling, &root, &[], &[]).await;
        let peer = desktop_requests(&requests);
        attempts.push(Attempt::observed(spelling, status, &output, &root, peer));
        expected.push(Attempt::handed_off(
            spelling,
            &[format!("open_workspace {}", root.display())],
        ));
        transcripts.push_str(&output);
    }
    assert_eq!(
        attempts, expected,
        "a serve with a live desktop:\n{transcripts}"
    );
}

/// Without the flag every spelling still registers with a live devserver:
/// the workspace is mounted there and one window is minted for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_without_no_settings_still_registers_with_the_devserver() {
    let sandbox = Sandbox::new();
    let (server, addr) = spawn_devserver_on_free_port(&sandbox).await;
    let token = devserver_token(&server);
    let client = http();
    let scratch = canonical_scratch(&sandbox);
    let mut windows = list_library_windows(&client, addr, &token).await.len();
    let (mut attempts, mut expected, mut transcripts) = (Vec::new(), Vec::new(), String::new());
    for spelling in SERVE_SPELLINGS {
        let root = scratch.join(format!("devserver-{}", spelling.join("-")));
        let (status, output) = serve_attempt(&sandbox, spelling, &root, &[], &[]).await;
        let peer = devserver_effects(&client, addr, &token, &root, &mut windows).await;
        attempts.push(Attempt::observed(spelling, status, &output, &root, peer));
        expected.push(Attempt::handed_off(
            spelling,
            &["workspace row".to_string(), "1 window".to_string()],
        ));
        transcripts.push_str(&output);
    }
    assert_eq!(
        attempts, expected,
        "a serve with a live devserver:\n{transcripts}"
    );
}

/// Without the flag a forced-desktop serve with no desktop running still
/// launches the GUI and hands it the workspace once it listens. This is also
/// what shows the launcher's marker can report a launch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_without_no_settings_still_launches_the_desktop() {
    let sandbox = Sandbox::new();
    let (launcher, launched) = desktop_launcher(&sandbox);
    let root = canonical_scratch(&sandbox).join("launch");
    let appdir = appdir_of_chan();
    let env = [
        ("CHAN_DESKTOP_HANDOFF", "1"),
        ("APPIMAGE", launcher.to_str().expect("utf-8 launcher path")),
        ("APPDIR", appdir.as_str()),
    ];
    let spelling = ["serve"];
    let mut child = serve_command(&sandbox, &spelling, &root, &[], &env)
        .spawn()
        .expect("spawn chan serve");
    let out = Transcript::capture(&mut child);
    let mut command = Server { child, out };
    let deadline = Instant::now() + Duration::from_secs(20);
    while !launched.exists()
        && command.child.try_wait().expect("try_wait serve").is_none()
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let mut peer = Vec::new();
    if launched.exists() {
        peer.push("desktop launched".to_string());
    }
    // The real GUI binds the handoff socket once it is up, and the serve
    // retries its request until something answers there.
    let (_desktop, requests) = fake_desktop(&sandbox);
    let (status, _) = wait_exit(&mut command, Duration::from_secs(30))
        .await
        .unwrap_or_else(|| panic!("chan serve did not exit:\n{}", command.out.dump()));
    let output = command.out.dump();
    peer.extend(desktop_requests(&requests));
    assert_eq!(
        Attempt::observed(&spelling, status, &output, &root, peer),
        Attempt::handed_off(
            &spelling,
            &[
                "desktop launched".to_string(),
                format!("open_workspace {}", root.display()),
            ],
        ),
        "a forced-desktop serve with no desktop running:\n{output}"
    );
}

/// What a serve that should bind a restricted server here did: whether it
/// came up, what it said, what it answers to a settings write and to a
/// settings read, and what it caused at a peer.
#[derive(Debug, PartialEq)]
struct Restricted {
    case: String,
    served: bool,
    says_restricted: bool,
    write_status: u16,
    write_names_the_flag: bool,
    read_status: u16,
    peer: Vec<String>,
}

impl Restricted {
    /// A bound server that says it is restricted, answers 403 naming the
    /// flag to a settings write, still answers a settings read, and reached
    /// no peer.
    fn enforced(case: &str) -> Self {
        Self {
            case: case.to_string(),
            served: true,
            says_restricted: true,
            write_status: 403,
            write_names_the_flag: true,
            read_status: 200,
            peer: Vec::new(),
        }
    }
}

/// Start a serve that should bind a server here, ask it for a settings write
/// and a settings read, and stop it. A serve that exits instead of binding is
/// reported as not served, with its transcript.
async fn restricted_serve(
    sandbox: &Sandbox,
    case: &str,
    spelling: &[&str],
    root: &Path,
    flags: &[&str],
    env: &[(&str, &str)],
) -> (Restricted, String) {
    let mut child = serve_command(sandbox, spelling, root, flags, env)
        .spawn()
        .expect("spawn chan serve");
    let out = Transcript::capture(&mut child);
    let mut server = Server { child, out };
    let mut observed = Restricted {
        case: case.to_string(),
        served: false,
        says_restricted: false,
        write_status: 0,
        write_names_the_flag: false,
        read_status: 0,
        peer: Vec::new(),
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let addr = loop {
        if let Some(line) = server.out.find("http://127.0.0.1:") {
            break parse_addr(&line);
        }
        if server.child.try_wait().expect("try_wait serve").is_some() {
            server.out.join_readers().await;
            return (observed, server.out.dump());
        }
        if Instant::now() >= deadline {
            return (observed, server.out.dump());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    observed.served = true;
    observed.says_restricted = server.out.find("--no-settings is set").is_some();
    let client = http();
    let url = format!("http://{addr}/api/config");
    let write = client
        .patch(&url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{}")
        .send()
        .await
        .expect("PATCH /api/config");
    observed.write_status = write.status().as_u16();
    observed.write_names_the_flag = write
        .text()
        .await
        .unwrap_or_default()
        .contains("started with --no-settings");
    observed.read_status = client
        .get(&url)
        .send()
        .await
        .expect("GET /api/config")
        .status()
        .as_u16();
    (observed, server.out.dump())
}

/// `--standalone --no-settings` binds here under every spelling and refuses
/// settings writes, with a desktop live that it never contacts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_serve_enforces_no_settings() {
    let sandbox = Sandbox::new();
    let (_desktop, requests) = fake_desktop(&sandbox);
    let (mut served, mut expected, mut transcripts) = (Vec::new(), Vec::new(), String::new());
    for spelling in SERVE_SPELLINGS {
        let case = spelling.join(" ");
        let root = sandbox.workspace(&format!("standalone-{}", spelling.join("-")));
        let flags = ["--standalone", "--no-settings"];
        let (mut observed, output) =
            restricted_serve(&sandbox, &case, spelling, &root, &flags, &[]).await;
        observed.peer = desktop_requests(&requests);
        served.push(observed);
        expected.push(Restricted::enforced(&case));
        transcripts.push_str(&output);
    }
    assert_eq!(
        served, expected,
        "--standalone --no-settings:\n{transcripts}"
    );
}

/// A route that resolves to the desktop or to a devserver with nothing to
/// hand the workspace to still binds here, where `--no-settings` holds: the
/// desktop handoff opted out, no GUI session, no desktop running, and no
/// devserver live.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_settings_serves_standalone_where_nothing_is_handed_off() {
    let forced = ("CHAN_DESKTOP_HANDOFF", "1");
    let cases: [FallbackCase; 4] = [
        (
            "forced desktop, handoff opted out, desktop live",
            &["--no-settings"],
            &[forced, ("CHAN_NO_DESKTOP_HANDOFF", "1")],
            true,
        ),
        (
            "forced desktop, no GUI session",
            &["--no-settings"],
            &[forced, ("SSH_CONNECTION", "192.0.2.1 1 192.0.2.2 22")],
            false,
        ),
        (
            "--desktop, no desktop running",
            &["--desktop", "--no-settings"],
            &[],
            false,
        ),
        (
            "--devserver, no devserver live",
            &["--devserver", "--no-settings"],
            &[],
            false,
        ),
    ];
    let (mut served, mut expected, mut transcripts) = (Vec::new(), Vec::new(), String::new());
    let appdir = appdir_of_chan();
    for (case, flags, env, desktop_live) in cases {
        let sandbox = Sandbox::new();
        let (launcher, launched) = desktop_launcher(&sandbox);
        let desktop = desktop_live.then(|| fake_desktop(&sandbox));
        let mut env = env.to_vec();
        env.push(("APPIMAGE", launcher.to_str().expect("utf-8 launcher path")));
        env.push(("APPDIR", appdir.as_str()));
        let root = sandbox.workspace("fallback");
        let (mut observed, output) =
            restricted_serve(&sandbox, case, &["serve"], &root, flags, &env).await;
        if launched.exists() {
            observed.peer.push("desktop launched".to_string());
        }
        if let Some((_listener, requests)) = &desktop {
            observed.peer.extend(desktop_requests(requests));
        }
        served.push(observed);
        expected.push(Restricted::enforced(case));
        transcripts.push_str(&output);
    }
    assert_eq!(
        served, expected,
        "--no-settings on a route with nothing to hand to:\n{transcripts}"
    );
}

/// `--no-settings` leaves the devserver selection refusals as they are: a
/// valued selector that matches nothing live, and one the environment opts
/// out of, are still refused in their own words before the root is created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_settings_keeps_the_devserver_selection_refusals() {
    let sandbox = Sandbox::new();
    let scratch = canonical_scratch(&sandbox);
    // Each case: the selector, its environment, and the refusal's wording.
    let cases: [(&str, Env, &str); 2] = [
        (
            "--devserver=65535",
            &[],
            "no live local devserver matches --devserver=65535",
        ),
        (
            "--devserver=9999",
            &[("CHAN_NO_DEVSERVER_HANDOFF", "1")],
            "--devserver=9999 conflicts with CHAN_NO_DEVSERVER_HANDOFF",
        ),
    ];
    let (mut refusals, mut expected, mut transcripts) = (Vec::new(), Vec::new(), String::new());
    for (selector, env, wording) in cases {
        let root = scratch.join(format!("selection{}", selector.replace('=', "-")));
        let flags = [selector, "--no-settings"];
        let (status, output) = serve_attempt(&sandbox, &["serve"], &root, &flags, env).await;
        refusals.push((
            selector,
            status.success(),
            output.contains(wording),
            root.exists(),
        ));
        expected.push((selector, false, true, false));
        transcripts.push_str(&output);
    }
    assert_eq!(
        refusals, expected,
        "(selector, exited ok, its own refusal wording, root created):\n{transcripts}"
    );
}
