//! The `--service=chan` self-managed daemon: a cross-OS background devserver
//! guarded by a single-instance pidfile + flock ([`chan_workspace::daemon_lock`]).
//! It is the portable service backend where there is no OS supervisor, and the
//! explicit portable choice everywhere.
//!
//! Live records use Linux flock-owner corroboration when available and lock
//! contention plus process identity otherwise. The proc owner is the pid that
//! took the flock, not a process pinned through later signalling. An invisible
//! pid namespace owner falls back; an inherited description can retain an
//! exited taker's number in the init namespace through fork-to-exec. Separate
//! reads and signals cannot eliminate those windows.

use std::fs::{File, OpenOptions};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use chan_workspace::daemon_lock::{
    corroborate_daemon_record, daemon_lock_held, read_daemon_record, DaemonAcquire, DaemonLock,
    DaemonRecord, DaemonRecordMethod,
};

const START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

/// `~/.chan/devserver/daemon.lock`, routed through `CHAN_HOME`.
fn daemon_lock_path() -> PathBuf {
    chan_workspace::paths::config_dir()
        .join("devserver")
        .join("daemon.lock")
}

/// `~/.chan/devserver/daemon.json`, routed through `CHAN_HOME`.
fn daemon_record_path() -> PathBuf {
    chan_workspace::paths::config_dir()
        .join("devserver")
        .join("daemon.json")
}

/// Address the daemon recorded when it became ready, when parseable.
fn recorded_daemon_addr(record: &DaemonRecord) -> Option<SocketAddr> {
    record.addr.parse().ok()
}

/// `chan devserver start --service=chan`: start the background daemon and return.
/// Idempotent when the same daemon is already running on the requested address.
pub async fn run_devserver_as_chan(
    addr: SocketAddr,
    force: bool,
    verbose: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    start_devserver_chan(addr, force, verbose, tunnel)
        .await
        .map(|_| ())
}

/// `chan devserver start --service=chan`: start the background daemon and return.
pub async fn start_devserver_chan(
    addr: SocketAddr,
    force: bool,
    verbose: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<DaemonRecord> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    let log_path = crate::devserver::persisted::devserver_log_path()?;
    if verbose {
        print_daemon_paths(&lock_path, &record_path, &log_path);
    }

    if force {
        stop_live_daemon(&lock_path, &record_path, STOP_TIMEOUT)?;
    }

    if let Some(record) =
        wait_for_start_slot(&lock_path, &record_path, Duration::from_secs(2)).await?
    {
        return attach_existing(record, addr, &log_path).await;
    }

    clear_stale_record(&lock_path, &record_path);
    let mut child = spawn_daemon_child(addr, tunnel, &log_path)?;
    let record =
        wait_for_spawned_daemon(&mut child, addr, &lock_path, &record_path, &log_path).await?;
    crate::devserver::management::emit_devserver_token_marker(
        recorded_daemon_addr(&record),
        crate::devserver::management::DEVSERVER_TOKEN_WAIT,
    )
    .await?;
    eprintln!(
        "chan devserver: started the self-managed daemon (pid {}) on {}.",
        record.pid, record.addr
    );
    Ok(record)
}

/// `chan devserver restart --service=chan`: stop any running daemon, then start a new background daemon.
pub async fn restart_devserver_chan(
    addr: SocketAddr,
    force: bool,
    verbose: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    if verbose {
        let log_path = crate::devserver::persisted::devserver_log_path()?;
        print_daemon_paths(&lock_path, &record_path, &log_path);
    }
    stop_live_daemon(&lock_path, &record_path, STOP_TIMEOUT)?;
    let record = start_devserver_chan(addr, force, false, tunnel).await?;
    eprintln!(
        "chan devserver: restarted the self-managed daemon (pid {}) on {}.",
        record.pid, record.addr
    );
    Ok(())
}

/// `chan devserver join --service=chan`: start the background daemon if needed, then attach
/// as a watchdog until interrupted. Ctrl-C detaches and leaves the daemon alive.
pub async fn join_devserver_chan(
    addr: SocketAddr,
    force: bool,
    verbose: bool,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    let record = start_devserver_chan(addr, force, verbose, tunnel).await?;
    watchdog(record).await
}

/// Hidden child command. This process owns the daemon lock and foreground
/// devserver; its parent owns detaching, log redirection, and readiness waits.
pub async fn run_devserver_daemon_child(
    addr: SocketAddr,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    match DaemonLock::acquire(&lock_path, &record_path, &addr.to_string(), false)
        .map_err(|e| anyhow::anyhow!("acquiring the devserver daemon lock: {e}"))?
    {
        DaemonAcquire::Daemon(guard) => serve_as_daemon(guard, addr, tunnel).await,
        DaemonAcquire::Running(record) => anyhow::bail!(
            "chan devserver: a self-managed daemon is already running on {} (pid {}).",
            record.addr,
            record.pid
        ),
    }
}

/// `chan devserver stop --service=chan`: terminate the running daemon and clear stale pidfiles.
pub async fn stop_devserver_chan(verbose: bool) -> Result<()> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    if verbose {
        let log_path = crate::devserver::persisted::devserver_log_path()?;
        print_daemon_paths(&lock_path, &record_path, &log_path);
    }

    let prior = read_daemon_record(&record_path);
    match stop_daemon(&lock_path, &record_path, STOP_TIMEOUT)? {
        Some(pid) => eprintln!(
            "chan devserver: stopped the self-managed daemon (pid {pid})."
        ),
        None => match prior {
            Some(record) => eprintln!(
                "chan devserver: no self-managed daemon is running (cleared a stale pidfile for pid {}).",
                record.pid
            ),
            None => eprintln!("chan devserver: no self-managed daemon is running."),
        },
    }
    Ok(())
}

/// `chan devserver status --service=chan`: report whether the background daemon is running.
pub fn status_devserver_chan(verbose: bool, show_url: bool) -> Result<()> {
    let lock_path = daemon_lock_path();
    let record_path = daemon_record_path();
    let log_path = crate::devserver::persisted::devserver_log_path()?;
    if verbose {
        print_daemon_paths(&lock_path, &record_path, &log_path);
    }
    match read_daemon_record(&record_path) {
        Some(r) if live_record(&lock_path, &r) => {
            let state = format!(
                "chan devserver (chan): running -- pid {}, bind {}, since {}",
                r.pid, r.addr, r.started_at
            );
            let addr = r.addr.parse::<SocketAddr>().ok();
            let command = addr.map(|addr| {
                format!(
                    "chan devserver start --service=chan --bind={} --port={}",
                    addr.ip(),
                    addr.port()
                )
            });
            let token = chan_server::persisted_devserver_token();
            let token_path = chan_workspace::paths::config_dir().join("devserver/config.json");
            print!(
                "{}",
                crate::devserver::devserver_status_text(crate::devserver::DevserverStatus {
                    state: &state,
                    running: true,
                    command: command.as_deref(),
                    log: Some(&log_path),
                    addr,
                    token: token.as_deref(),
                    token_path: &token_path,
                    show_url,
                })
            );
        }
        Some(r) => {
            let _ = std::fs::remove_file(&record_path);
            println!(
                "chan devserver (chan): not running (cleared a stale pidfile for pid {}).",
                r.pid
            );
        }
        None => println!("chan devserver (chan): not running."),
    }
    Ok(())
}

/// The pid of a live self-managed devserver daemon under this `CHAN_HOME`,
/// or `None`. A stale record (dead pid or a released lock) counts as not
/// running and is left for `stop`/`status` to clear. The desktop asks this
/// before a Windows self-update: the daemon runs from the install's own
/// `chan.exe`, which the installer cannot overwrite while it is mapped.
pub fn self_managed_devserver_pid() -> Option<u32> {
    let record = read_daemon_record(&daemon_record_path())?;
    live_record(&daemon_lock_path(), &record).then_some(record.pid)
}

/// The address the running (or last crashed) self-managed daemon recorded.
pub fn persisted_devserver_addr_chan() -> Option<SocketAddr> {
    read_daemon_record(&daemon_record_path())?.addr.parse().ok()
}

async fn attach_existing(
    record: DaemonRecord,
    requested: SocketAddr,
    log_path: &Path,
) -> Result<DaemonRecord> {
    if record.addr != requested.to_string() {
        anyhow::bail!(
            "chan devserver: a self-managed daemon is already running on {} \
             (pid {}); requested {requested}. To rebind, use chan devserver restart \
             --service=chan with the options it was started with (including tunnel \
             options), setting --bind {} and --port {}. Use chan devserver stop \
             --service=chan to stop it, or retry with --force to replace it.",
            record.addr,
            record.pid,
            requested.ip(),
            requested.port()
        );
    }
    wait_for_daemon_ready(
        requested,
        &daemon_lock_path(),
        &daemon_record_path(),
        log_path,
        Duration::from_secs(5),
    )
    .await?;
    crate::devserver::management::emit_devserver_token_marker(
        recorded_daemon_addr(&record),
        crate::devserver::management::DEVSERVER_TOKEN_WAIT,
    )
    .await?;
    eprintln!(
        "chan devserver: the self-managed daemon is already running (pid {}) on {}.",
        record.pid, record.addr
    );
    Ok(record)
}

async fn serve_as_daemon(
    guard: DaemonLock,
    addr: SocketAddr,
    tunnel: Option<chan_server::DevserverTunnel>,
) -> Result<()> {
    eprintln!("chan devserver: self-managed daemon running in the background (bind={addr}).");
    let result = crate::devserver::foreground::run_devserver_foreground(addr, tunnel, true).await;
    drop(guard);
    result
}

fn spawn_daemon_child(
    addr: SocketAddr,
    tunnel: Option<chan_server::DevserverTunnel>,
    log_path: &Path,
) -> Result<Child> {
    #[cfg(test)]
    if let Some(result) = lifecycle_tests::spawn() {
        return result;
    }
    let exe = crate::devserver::relaunch::resolve_relaunchable_exe()?;
    let home = DaemonHome::of_this_process()?;
    let (stdout, stderr) = open_daemon_log(log_path)?;
    let mut cmd = daemon_command(&exe, addr, tunnel, &home, std::env::vars_os());
    cmd.stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
    detach_command(&mut cmd);
    cmd.spawn()
        .with_context(|| format!("spawning `{}` __devserver-daemon", exe.display()))
}

/// The chan home the detached daemon runs in, and whether the daemon has to
/// be handed it as `CHAN_HOME` to resolve the home its parent waits on.
#[derive(Debug)]
struct DaemonHome {
    /// The parent's resolved chan home, absolute: the daemon's working
    /// directory, so it keeps no directory of the user's busy.
    dir: PathBuf,
    /// Set when the parent has a `CHAN_HOME` override, which the daemon gets
    /// as the absolute `dir` because a relative one would resolve against
    /// the daemon's own directory, or when no home resolves, where the
    /// fallback makes a fresh directory per process. A daemon whose home
    /// resolves finds `dir` from any directory, and a `CHAN_HOME` it did not
    /// need would read as an override to every terminal it spawns.
    hand_over: bool,
}

impl DaemonHome {
    /// This process's chan home, as the daemon it starts should get it.
    fn of_this_process() -> Result<Self> {
        let resolved = chan_workspace::paths::config_dir();
        let parent_dir = if resolved.is_absolute() {
            PathBuf::new()
        } else {
            std::env::current_dir()
                .context("reading the working directory a relative CHAN_HOME names")?
        };
        let has_override = std::env::var_os("CHAN_HOME").is_some_and(|value| !value.is_empty());
        // With no override, `local_bin_dir` has no base exactly when no home
        // resolves, the case in which `config_dir` falls back.
        let home_resolves = chan_workspace::paths::local_bin_dir().is_some();
        Ok(Self::from_parts(
            &parent_dir,
            &resolved,
            has_override,
            home_resolves,
        ))
    }

    /// `resolved`, the parent's chan home, made absolute against
    /// `parent_dir`, the parent's working directory.
    fn from_parts(
        parent_dir: &Path,
        resolved: &Path,
        has_override: bool,
        home_resolves: bool,
    ) -> Self {
        Self {
            dir: parent_dir.join(resolved),
            hand_over: has_override || !home_resolves,
        }
    }
}

/// The `__devserver-daemon` command `exe` runs for a daemon bound to `addr`
/// in `home`, without its output files and before it is detached. From an
/// AppImage `exe` is the `chan` wrapper, which starts the AppImage again, so
/// the daemon is handed the environment the user had rather than `parent`,
/// this process's, whose search paths name this process's mount
/// ([`chan_server::hand_appimage_host_env`]).
fn daemon_command(
    exe: &Path,
    addr: SocketAddr,
    tunnel: Option<chan_server::DevserverTunnel>,
    home: &DaemonHome,
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Command {
    let mut cmd = Command::new(exe);
    chan_server::hand_appimage_host_env(&mut cmd, parent);
    cmd.arg("__devserver-daemon")
        .arg(format!("--bind={}", addr.ip()))
        .arg(format!("--port={}", addr.port()))
        .stdin(Stdio::null())
        .current_dir(&home.dir);
    if home.hand_over {
        cmd.env("CHAN_HOME", &home.dir);
    }
    match tunnel {
        Some(tunnel) => {
            cmd.arg(format!("--tunnel-url={}", tunnel.tunnel_url));
            // The resolved display name is not a secret; it rides argv
            // (no shell in between, so spaces survive). Only the token
            // stays env-only.
            cmd.arg(format!("--tunnel-devserver-name={}", tunnel.name));
            // The WireGuard file path or gateway origin is not a secret either;
            // only the key contents and PAT are. Clear the opposite env var so
            // an inherited CHAN_TUNNEL_* never leaks into the daemon child.
            match &tunnel.wireguard {
                Some(chan_server::DevserverWireguard::File { path, .. }) => {
                    let mut arg = std::ffi::OsString::from("--tunnel-wireguard=");
                    arg.push(path);
                    cmd.arg(arg);
                    cmd.env_remove("CHAN_TUNNEL_GATEWAY");
                }
                Some(chan_server::DevserverWireguard::Enrolled(enrolled)) => {
                    cmd.arg(format!("--tunnel-gateway={}", enrolled.gateway_origin));
                    cmd.env_remove("CHAN_TUNNEL_WIREGUARD");
                }
                None => {
                    cmd.env_remove("CHAN_TUNNEL_WIREGUARD");
                    cmd.env_remove("CHAN_TUNNEL_GATEWAY");
                }
            }
            cmd.env("CHAN_TUNNEL_TOKEN", tunnel.token);
        }
        None => {
            cmd.env_remove("CHAN_TUNNEL_TOKEN");
            cmd.env_remove("CHAN_TUNNEL_WIREGUARD");
            cmd.env_remove("CHAN_TUNNEL_GATEWAY");
        }
    }
    cmd
}

/// Open `devserver.log` for the daemon child's stdout and stderr.
///
/// The child prints the tokened launch URL and the `CHAN_DEVSERVER_TOKEN=`
/// marker on every ready, so this file holds the same bearer the token store
/// keeps at 0600. Create it 0600 rather than at the process umask, and narrow
/// a log left behind by an earlier start before appending to it.
fn open_daemon_log(log_path: &Path) -> Result<(File, File)> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    restrict_existing_log(log_path)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    set_owner_only_create_mode(&mut options);
    let stdout = options
        .open(log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let stderr = stdout
        .try_clone()
        .with_context(|| format!("cloning {}", log_path.display()))?;
    Ok((stdout, stderr))
}

/// `mode` applies only when the open creates the file, and by the second
/// `chan devserver start` the log always exists, so the reused file needs its
/// own chmod. Skips anything that is not a regular file: the open would refuse
/// it or follow it elsewhere, and neither is this function's to repair.
#[cfg(unix)]
fn restrict_existing_log(log_path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let Ok(meta) = std::fs::symlink_metadata(log_path) else {
        return Ok(());
    };
    if !meta.is_file() || meta.permissions().mode() & 0o777 == 0o600 {
        return Ok(());
    }
    std::fs::set_permissions(log_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 600 {}", log_path.display()))
}

#[cfg(not(unix))]
fn restrict_existing_log(_log_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_owner_only_create_mode(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;

    options.mode(0o600);
}

#[cfg(not(unix))]
fn set_owner_only_create_mode(_options: &mut OpenOptions) {}

#[cfg(unix)]
fn detach_command(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: this runs in the child after fork and before exec. setsid is a
    // single syscall that detaches the daemon from the launching terminal.
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setsid()
                .map(|_| ())
                .map_err(|e| std::io::Error::from_raw_os_error(e.raw_os_error()))
        });
    }
}

#[cfg(windows)]
fn detach_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(any(unix, windows)))]
fn detach_command(_cmd: &mut Command) {}

async fn wait_for_spawned_daemon(
    child: &mut Child,
    addr: SocketAddr,
    lock_path: &Path,
    record_path: &Path,
    log_path: &Path,
) -> Result<DaemonRecord> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().context("checking daemon child status")? {
            anyhow::bail!(
                "chan devserver: daemon child exited before readiness ({status}).\n{}",
                recent_log_tail(log_path)
            );
        }
        if let Some(record) = ready_record(addr, lock_path, record_path).await? {
            return Ok(record);
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "chan devserver: daemon did not become ready within 15s.\n{}",
                recent_log_tail(log_path)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_for_daemon_ready(
    addr: SocketAddr,
    lock_path: &Path,
    record_path: &Path,
    log_path: &Path,
    timeout: Duration,
) -> Result<DaemonRecord> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(record) = ready_record(addr, lock_path, record_path).await? {
            return Ok(record);
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "chan devserver: daemon pidfile exists but health did not become ready.\n{}",
                recent_log_tail(log_path)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn ready_record(
    addr: SocketAddr,
    lock_path: &Path,
    record_path: &Path,
) -> Result<Option<DaemonRecord>> {
    let Some(record) = live_daemon_record(lock_path, record_path) else {
        return Ok(None);
    };
    if record.addr != addr.to_string() {
        anyhow::bail!(
            "chan devserver: daemon pidfile reports {}, expected {addr}.",
            record.addr
        );
    }
    let client = crate::http_client::local_devserver(Duration::from_secs(2))?;
    let url = format!("http://{addr}/api/health");
    // Startup polls loop at 100ms under their own deadline; the short cap
    // keeps one hung probe from eating the whole readiness budget.
    if crate::devserver::management::health_ok(&client, &url, Duration::from_secs(2)).await {
        Ok(Some(record))
    } else {
        Ok(None)
    }
}

// An unrecorded holder can be starting or exiting, so both the lock and
// its identity determine whether a new daemon may be started.
async fn wait_for_start_slot(
    lock_path: &Path,
    record_path: &Path,
    timeout: Duration,
) -> Result<Option<DaemonRecord>> {
    #[cfg(test)]
    let timeout = lifecycle_tests::timeout(timeout);
    let deadline = Instant::now() + timeout;
    loop {
        // Probe before the deadline check so release on the last turn wins.
        if !daemon_lock_held(lock_path) {
            return Ok(None);
        }
        if let Some(record) = live_daemon_record(lock_path, record_path) {
            return Ok(Some(record));
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "chan devserver: a self-managed daemon is starting but has not written \
                 its pidfile yet. Retry shortly, or use --force if it is wedged."
            );
        }
        tokio::time::sleep(
            Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

fn live_daemon_record(lock_path: &Path, record_path: &Path) -> Option<DaemonRecord> {
    let record = read_daemon_record(record_path)?;
    live_record(lock_path, &record).then_some(record)
}

fn live_record(lock_path: &Path, record: &DaemonRecord) -> bool {
    let check = corroborate_daemon_record(lock_path, record);
    let (holder_pid, reason) = match check.method {
        DaemonRecordMethod::LinuxProcLocks { holder_pid } => (Some(holder_pid), None),
        DaemonRecordMethod::TwoFacts { reason } => (None, Some(reason)),
    };
    tracing::debug!(
        method = ?check.method, ?reason, recorded_pid = record.pid, ?holder_pid,
        lock_path = %lock_path.display(), live = check.live, "daemon record corroboration"
    );
    check.live
}

fn clear_stale_record(lock_path: &Path, record_path: &Path) {
    if let Some(record) = read_daemon_record(record_path) {
        if !live_record(lock_path, &record) {
            let _ = std::fs::remove_file(record_path);
        }
    }
}

fn stop_live_daemon(lock_path: &Path, record_path: &Path, timeout: Duration) -> Result<()> {
    stop_daemon(lock_path, record_path, timeout).map(|_| ())
}

// The record disappears before its owner's flock is released. Only the
// lock probe completes a stop, including one entered during that window.
fn stop_daemon(lock_path: &Path, record_path: &Path, timeout: Duration) -> Result<Option<u32>> {
    #[cfg(test)]
    let timeout = lifecycle_tests::timeout(timeout);
    let deadline = Instant::now() + timeout;
    let mut signalled = None;
    loop {
        if !daemon_lock_held(lock_path) {
            clear_stale_record(lock_path, record_path);
            return Ok(signalled);
        }
        if signalled.is_none() {
            if let Some(record) = live_daemon_record(lock_path, record_path) {
                eprintln!(
                    "chan devserver: stopping the running daemon (pid {}).",
                    record.pid
                );
                signal_daemon(record.pid);
                signalled = Some(record.pid);
            }
        }
        if Instant::now() >= deadline {
            if let Some(pid) = signalled {
                anyhow::bail!(
                    "chan devserver: the self-managed daemon (pid {pid}) did not stop within 15s."
                );
            }
            anyhow::bail!(
                "chan devserver: the daemon lock {} is held by a process that wrote no pidfile \
                 and did not release it within 15s; stop that process (on Linux, fuser {} \
                 names it) and retry.",
                lock_path.display(),
                lock_path.display()
            );
        }
        pause_stop(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn signal_daemon(pid: u32) {
    #[cfg(test)]
    if lifecycle_tests::signal(pid) {
        return;
    }
    chan_workspace::daemon_lock::signal_terminate(pid);
}

fn pause_stop(duration: Duration) {
    #[cfg(test)]
    if lifecycle_tests::wait() {
        return;
    }
    std::thread::sleep(duration);
}

async fn watchdog(record: DaemonRecord) -> Result<()> {
    eprintln!(
        "chan devserver: attached to the running self-managed daemon (pid {}) on {}; \
         Ctrl-C to detach.",
        record.pid, record.addr
    );
    // The subject deliberately omits the pid: the watchdog re-pins to a
    // restarted daemon's pid, so a pid baked in here would go stale.
    crate::devserver::watchdog::run_health_watchdog(
        &record.addr,
        crate::devserver::watchdog::DaemonLiveness::Chan {
            record_path: daemon_record_path(),
            pid: record.pid,
        },
        "self-managed daemon",
    )
    .await
}

fn recent_log_tail(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let mut tail: Vec<&str> = text.lines().rev().take(30).collect();
            tail.reverse();
            tail.join("\n")
        }
        Err(e) => format!("(could not read {}: {e})", path.display()),
    }
}

/// `-v`: print the daemon subsystem and the files it touches.
fn print_daemon_paths(lock_path: &Path, record_path: &Path, log_path: &Path) {
    eprintln!("chan devserver: subsystem=chan (self-managed background daemon)");
    eprintln!("  pidfile: {}", record_path.display());
    eprintln!("  lock:    {}", lock_path.display());
    eprintln!("  log:     {}", log_path.display());
    eprintln!(
        "  config:  {}",
        chan_workspace::paths::config_dir()
            .join("devserver")
            .join("config.json")
            .display()
    );
}

#[cfg(test)]
mod address_tests {
    use super::*;

    #[test]
    fn readiness_ignores_proxy() {
        use crate::test_env::http_proxy::{check, Route};
        check(
            "devserver_daemon::address_tests::readiness_ignores_proxy",
            vec![Route {
                method: "GET",
                path: "/api/health",
                token: None,
                body: "{}",
            }],
            0,
            |addr| async move {
                let dir = tempfile::tempdir().unwrap();
                let lock_path = dir.path().join("daemon.lock");
                let record_path = dir.path().join("daemon.json");
                let DaemonAcquire::Daemon(_lock) =
                    DaemonLock::acquire(&lock_path, &record_path, &addr.to_string(), false)
                        .unwrap()
                else {
                    panic!("test owns the daemon fixture lock");
                };
                let record = ready_record(addr, &lock_path, &record_path).await.unwrap();
                assert_eq!(record.unwrap().pid, std::process::id());
            },
        );
    }

    #[tokio::test]
    async fn address_mismatch_names_real_management_commands() {
        let record = DaemonRecord {
            pid: 1,
            creation_time: 0,
            addr: "127.0.0.1:8787".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
        };
        let error = attach_existing(
            record,
            "127.0.0.1:9898".parse().unwrap(),
            Path::new("unused-daemon.log"),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("chan devserver restart --service=chan"),
            "{error}"
        );
        assert!(
            error.contains("chan devserver stop --service=chan"),
            "{error}"
        );
        assert!(
            error.contains("with the options it was started with (including tunnel options)"),
            "{error}"
        );
        assert!(
            error.contains("setting --bind 127.0.0.1 and --port 9898"),
            "{error}"
        );
        assert!(error.contains("--force"), "{error}");
        assert!(!error.contains("--restart"), "{error}");
        assert!(!error.contains("--stop"), "{error}");
    }
}

#[cfg(test)]
mod command_tests {
    use super::*;

    /// An absolute path under the temporary directory, which is absolute on
    /// every platform.
    fn absolute(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    fn command_for(home: &DaemonHome) -> Command {
        daemon_command(
            Path::new("chan"),
            "127.0.0.1:0".parse().unwrap(),
            None,
            home,
            Vec::new(),
        )
    }

    /// From an AppImage the daemon is the AppImage again, through the
    /// `chan` wrapper: it gets the user's `LD_LIBRARY_PATH` and `PATH`, none
    /// of this process's mount, so its own runtime adds one block and its
    /// terminals get the user's values back.
    #[cfg(unix)]
    #[test]
    fn the_daemon_gets_the_users_environment_not_this_mount() {
        let mount = "/tmp/.mount_ChanCLI";
        let ld = [
            "usr/lib/",
            "usr/lib/i386-linux-gnu/",
            "usr/lib/x86_64-linux-gnu/",
            "usr/lib32/",
            "usr/lib64/",
            "lib/",
            "lib/i386-linux-gnu/",
            "lib/x86_64-linux-gnu/",
            "lib32/",
            "lib64/",
        ]
        .map(|entry| format!("{mount}/{entry}"))
        .join(":");
        let path = ["usr/bin/", "usr/sbin/", "usr/games/", "bin/", "sbin/"]
            .map(|entry| format!("{mount}/{entry}"))
            .join(":");
        let parent: Vec<(std::ffi::OsString, std::ffi::OsString)> = [
            ("APPDIR", mount.to_string()),
            ("APPIMAGE", "/home/u/Applications/Chan.AppImage".to_string()),
            ("LD_LIBRARY_PATH", format!("{ld}:")),
            ("PATH", format!("{path}:/usr/local/bin:/usr/bin")),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        let cmd = daemon_command(
            Path::new("/home/u/.local/bin/chan"),
            "127.0.0.1:0".parse().unwrap(),
            None,
            &home,
            parent,
        );
        let env = |key: &str| {
            cmd.get_envs()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
        };
        assert_eq!(env("LD_LIBRARY_PATH"), Some(None));
        assert_eq!(env("PATH"), Some(Some("/usr/local/bin:/usr/bin".into())));
        assert_eq!(env("APPIMAGE"), Some(None));
        assert_eq!(env("APPDIR"), Some(None));
    }

    /// The detached daemon runs in the resolved chan home, not in the
    /// directory the launching shell stood in, so it keeps no folder or
    /// mount of the user's busy for as long as it runs.
    #[test]
    fn the_daemon_runs_in_the_resolved_chan_home() {
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), true, true);
        assert_eq!(
            command_for(&home).get_current_dir(),
            Some(absolute("home").as_path()),
            "the daemon keeps the launching shell's directory"
        );
    }

    fn handed_chan_home(cmd: &Command) -> Option<&std::ffi::OsStr> {
        cmd.get_envs()
            .find(|(key, _)| *key == "CHAN_HOME")
            .and_then(|(_, value)| value)
    }

    /// With no override and a home that resolves, the daemon is not handed
    /// CHAN_HOME: it resolves the same home from any directory, and a
    /// CHAN_HOME it did not need would read as an override to everything it
    /// spawns.
    #[test]
    fn a_home_that_resolves_is_not_handed_to_the_daemon() {
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        assert_eq!(handed_chan_home(&command_for(&home)), None);
    }

    /// An override is handed to the daemon as an absolute path: a relative
    /// one, left to inheritance, would resolve against the daemon's own
    /// directory.
    #[test]
    fn a_relative_override_is_handed_to_the_daemon_as_an_absolute_path() {
        let home =
            DaemonHome::from_parts(&absolute("launch"), Path::new("relative-home"), true, true);
        let cmd = command_for(&home);
        let expected = absolute("launch").join("relative-home");
        assert_eq!(handed_chan_home(&cmd), Some(expected.as_os_str()));
        assert_eq!(cmd.get_current_dir(), Some(expected.as_path()));
    }

    /// With no home to resolve, the daemon is handed the home its parent
    /// resolved: the fallback makes a fresh directory per process, so the
    /// two would otherwise split.
    #[test]
    fn a_home_less_parent_hands_the_daemon_its_resolved_home() {
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("fallback"), false, false);
        assert_eq!(
            handed_chan_home(&command_for(&home)),
            Some(absolute("fallback").as_os_str())
        );
    }

    /// The daemon child gets the WireGuard file's path on argv, beside the
    /// endpoint, and never its contents: the token stays the only secret the
    /// parent hands over, through the environment.
    #[test]
    fn the_daemon_is_handed_the_wireguard_path_not_the_file() {
        const PRIVATE_KEY: &str = "yAnz5TF+lXXJte14tji3zlMNq+hd2rYUIgJBgB3fBmk=";
        let config = chan_wireguard::config::Config::parse(&format!(
            "[Interface]\nPrivateKey = {PRIVATE_KEY}\nAddress = 10.7.0.2/32\n\
             [Peer]\nPublicKey = xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=\n\
             Endpoint = 192.0.2.1:51820\nAllowedIPs = 10.7.0.1/32\n"
        ))
        .unwrap();
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        let cmd = daemon_command(
            Path::new("chan"),
            "127.0.0.1:0".parse().unwrap(),
            Some(chan_server::DevserverTunnel {
                tunnel_url: "http://10.7.0.1:4443/v1/tunnel".into(),
                token: "chan_pat_a".into(),
                name: "box".into(),
                wireguard: Some(chan_server::DevserverWireguard::File {
                    path: absolute("wg dir").join("chan.conf"),
                    config: Box::new(config),
                }),
            }),
            &home,
            Vec::new(),
        );
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        let mut expected = std::ffi::OsString::from("--tunnel-wireguard=");
        expected.push(absolute("wg dir").join("chan.conf"));
        assert!(args.contains(&expected.as_os_str()), "{args:?}");
        for arg in &args {
            assert!(
                !arg.to_string_lossy().contains(PRIVATE_KEY),
                "argv carries the key: {args:?}"
            );
        }
        assert!(cmd
            .get_envs()
            .any(|(key, value)| key == "CHAN_TUNNEL_TOKEN" && value.is_some()));
    }

    #[test]
    fn the_daemon_is_handed_the_gateway_origin_for_enrolled_wireguard() {
        let (secret, _) = chan_wireguard::config::generate_keypair();
        let (_, peer_pub) = chan_wireguard::config::generate_keypair();
        let private_b64 = chan_wireguard::config::encode_private_key(&secret);
        let enrolled = chan_server::EnrolledWireguard {
            gateway_origin: "https://gw.example.com".into(),
            key_path: absolute("home").join("devserver/wireguard.key"),
            state_path: Some(absolute("home").join("devserver/gateway.json")),
            private_key: secret,
            preshared_key: None,
            addresses: vec![chan_wireguard::config::Cidr::parse("10.7.0.2/32").unwrap()],
            allowed_ips: vec![chan_wireguard::config::Cidr::parse("10.7.0.0/16").unwrap()],
            ingress_addresses: vec!["10.7.0.1".parse().unwrap()],
            persistent_keepalive: Some(25),
            ingresses: vec![chan_server::EnrolledIngress {
                id: "proxy-1".into(),
                endpoint: chan_wireguard::config::Endpoint::parse("192.0.2.1:51820").unwrap(),
                public_key: peer_pub,
            }],
            discovery_client: None,
        };
        let home = DaemonHome::from_parts(&absolute("launch"), &absolute("home"), false, true);
        let cmd = daemon_command(
            Path::new("chan"),
            "127.0.0.1:0".parse().unwrap(),
            Some(chan_server::DevserverTunnel {
                tunnel_url: "https://proxy.example.com/v1/tunnel".into(),
                token: "chan_pat_a".into(),
                name: "box".into(),
                wireguard: Some(chan_server::DevserverWireguard::Enrolled(Box::new(
                    enrolled,
                ))),
            }),
            &home,
            Vec::new(),
        );
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert!(
            args.contains(&std::ffi::OsStr::new(
                "--tunnel-gateway=https://gw.example.com"
            )),
            "{args:?}"
        );
        for arg in &args {
            assert!(
                !arg.to_string_lossy().contains(&private_b64),
                "argv carries private key: {args:?}"
            );
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::open_daemon_log;

    fn mode_of(path: &std::path::Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn daemon_log_is_created_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("devserver").join("devserver.log");

        let _handles = open_daemon_log(&log).unwrap();

        assert_eq!(mode_of(&log), 0o600);
    }

    /// The common case: the log exists from an earlier start, so the create
    /// mode never applies and only the chmod keeps the token off the group
    /// and other bits.
    #[test]
    fn daemon_log_from_an_earlier_start_is_narrowed_before_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("devserver.log");
        std::fs::write(&log, b"CHAN_DEVSERVER_TOKEN=tok_abc\n").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();

        let _handles = open_daemon_log(&log).unwrap();

        assert_eq!(mode_of(&log), 0o600);
        assert_eq!(
            std::fs::read(&log).unwrap(),
            b"CHAN_DEVSERVER_TOKEN=tok_abc\n",
            "reuse must append, not truncate"
        );
    }
}

#[cfg(test)]
mod lifecycle_tests;
