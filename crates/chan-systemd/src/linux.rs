use std::io::{IoSlice, Read, Result};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};

use std::time::Duration;

use super::ProcessSupervision;

use rustix::fs::{fstat, fstatfs};
use rustix::io::{fcntl_getfd, fcntl_setfd, FdFlags};
use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
use rustix::process::{getppid, pidfd_open, Pid, PidfdFlags};

const LISTEN_FDS_START: i32 = 3;
const PID_FS_MAGIC: u64 = 0x5049_4446;

#[derive(Debug)]
pub struct NamedFd {
    pub name: String,
    pub fd: OwnedFd,
}

impl ProcessSupervision {
    /// Discover the parent runtime of a caller-verified chan AppImage.
    ///
    /// Pass `None` for other installations. The AppImage path must come from
    /// the caller's own-executable/AppDir check, not an inherited APPIMAGE
    /// variable alone. File identity must also match the live parent's exe.
    pub fn for_appimage(own_appimage: Option<&Path>) -> Self {
        let parent = getppid().map(|pid| pid.as_raw_nonzero().get() as u32);
        Self {
            runtime_parent: parent.filter(|pid| {
                runtime_parent_matches(own_appimage, *pid, Path::new(&format!("/proc/{pid}/exe")))
            }),
            parent_death_thread: None,
        }
    }

    /// End an AppImage child promptly if its verified runtime parent exits
    /// during startup. Call from the thread that later announces readiness.
    pub fn arm_startup_parent_death(mut self) -> Result<Self> {
        let Some(parent) = self.runtime_parent else {
            return Ok(self);
        };
        rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::TERM))?;
        self.parent_death_thread = Some(std::thread::current().id());
        if getppid().map(|pid| pid.as_raw_nonzero().get() as u32) != Some(parent) {
            rustix::process::set_parent_process_death_signal(None)?;
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "AppImage runtime parent exited during startup",
            ));
        }
        Ok(self)
    }

    fn accepts_pid(self, pid: u32) -> bool {
        pid == std::process::id() || self.runtime_parent == Some(pid)
    }

    /// Announce readiness and, for a verified AppImage runtime child, name
    /// this server as the main process in the same datagram. Keeping the
    /// wrapper main until readiness lets systemd observe startup failures.
    /// Refuse readiness if that runtime parent disappeared during startup.
    pub fn notify_ready(self) -> Result<()> {
        if self
            .parent_death_thread
            .is_some_and(|thread| thread != std::thread::current().id())
        {
            return Err(std::io::Error::other(
                "AppImage parent-death guard must be cleared on its arming thread",
            ));
        }
        let result = if let Some(parent) = self.runtime_parent {
            if getppid().map(|pid| pid.as_raw_nonzero().get() as u32) != Some(parent) {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "AppImage runtime parent exited before readiness",
                ))
            } else {
                notify(&format!("MAINPID={}\nREADY=1", std::process::id()))
            }
        } else {
            notify("READY=1")
        };
        if self.parent_death_thread.is_some() {
            rustix::process::set_parent_process_death_signal(None)?;
        }
        result
    }

    /// Adopt descriptors addressed to this process or its verified runtime
    /// parent. Activation variables are consumed even when adoption refuses.
    pub fn take_listen_fds(self) -> Vec<NamedFd> {
        let listen_pid = std::env::var("LISTEN_PID")
            .ok()
            .and_then(|value| value.parse::<u32>().ok());
        let pid_ok = listen_pid.is_some_and(|pid| self.accepts_pid(pid));
        let pidfdid = std::env::var("LISTEN_PIDFDID").ok();
        let pidfdid_ok =
            listen_pidfdid_ok(pidfdid.as_deref(), listen_pid.and_then(process_pidfdid));
        let count = std::env::var("LISTEN_FDS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let names = std::env::var("LISTEN_FDNAMES").unwrap_or_default();

        std::env::remove_var("LISTEN_PID");
        std::env::remove_var("LISTEN_PIDFDID");
        std::env::remove_var("LISTEN_FDS");
        std::env::remove_var("LISTEN_FDNAMES");

        if !pid_ok || !pidfdid_ok || count == 0 {
            return Vec::new();
        }

        let names: Vec<&str> = names.split(':').collect();
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            let raw = LISTEN_FDS_START + idx as i32;
            let name = names.get(idx).copied().unwrap_or_default().to_string();
            // SAFETY: systemd's socket activation/fdstore protocol transfers
            // ownership of descriptors 3..3+LISTEN_FDS to this process when
            // LISTEN_PID matches our pid or the verified AppImage runtime parent,
            // whose fork passed these same descriptors into this server. When
            // systemd supplies LISTEN_PIDFDID, verify the addressed process
            // through its pidfs-backed pidfd inode too.
            // We remove the env vars above so children cannot accidentally adopt
            // the same descriptors.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let _ = fcntl_getfd(&fd).and_then(|flags| fcntl_setfd(&fd, flags | FdFlags::CLOEXEC));
            out.push(NamedFd { name, fd });
        }
        out
    }
}

fn runtime_parent_matches(own_appimage: Option<&Path>, parent: u32, parent_exe: &Path) -> bool {
    let Some(image) = own_appimage else {
        return false;
    };
    if parent <= 1 || parent == std::process::id() {
        return false;
    }
    let (Ok(image), Ok(exe)) = (std::fs::metadata(image), std::fs::metadata(parent_exe)) else {
        return false;
    };
    image.is_file() && (image.dev(), image.ino()) == (exe.dev(), exe.ino())
}

pub fn take_listen_fds() -> Vec<NamedFd> {
    ProcessSupervision::default().take_listen_fds()
}

pub fn notify_ready() -> Result<()> {
    ProcessSupervision::default().notify_ready()
}

pub fn notify_watchdog() -> Result<()> {
    notify("WATCHDOG=1")
}

/// Remove systemd notification authority from a child command's environment.
///
/// Callers supply the command builder's environment-removal operation so this
/// crate owns the policy without depending on a particular process API.
pub fn scrub_child_supervision_env(mut remove_var: impl FnMut(&'static str)) {
    for key in ["WATCHDOG_PID", "WATCHDOG_USEC", "NOTIFY_SOCKET"] {
        remove_var(key);
    }
}

/// The ping cadence for the systemd watchdog: half of `WATCHDOG_USEC`.
///
/// `WATCHDOG_PID`, when present, must name this process. None when the
/// process is not watchdog-supervised, so no ping task is started.
pub fn watchdog_interval() -> Option<Duration> {
    ProcessSupervision::default().watchdog_interval()
}

impl ProcessSupervision {
    /// Half the configured watchdog interval when WATCHDOG_PID is absent,
    /// names this process, or names its verified AppImage runtime parent.
    pub fn watchdog_interval(self) -> Option<Duration> {
        match std::env::var("WATCHDOG_PID") {
            Ok(raw)
                if raw
                    .parse::<u32>()
                    .ok()
                    .is_some_and(|pid| self.accepts_pid(pid)) => {}
            Ok(_) | Err(std::env::VarError::NotUnicode(_)) => return None,
            Err(std::env::VarError::NotPresent) => {}
        }
        let raw = std::env::var("WATCHDOG_USEC").ok()?;
        let usec = raw.parse::<u64>().ok()?;
        if usec == 0 {
            return None;
        }
        Some(Duration::from_micros(usec) / 2)
    }
}

pub fn notify_barrier(timeout: Duration) -> Result<()> {
    if notify_socket_addr()?.is_none() {
        return Ok(());
    }

    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_read_timeout(Some(timeout))?;
    send_notify(Some(writer.as_fd()), "BARRIER=1")?;
    drop(writer);

    let mut buf = [0u8; 1];
    match reader.read(&mut buf) {
        Ok(0) => Ok(()),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "systemd barrier fd became readable before close",
        )),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for systemd notify barrier",
            ))
        }
        Err(e) => Err(e),
    }
}

pub fn fdstore(name: &str, fd: BorrowedFd<'_>) -> Result<()> {
    send_notify(
        Some(fd),
        &format!(
            "FDSTORE=1
FDNAME={name}
FDPOLL=0"
        ),
    )
}

pub fn fdstore_remove_many<'a>(names: impl IntoIterator<Item = &'a str>) {
    for name in names {
        let _ = fdstore_remove(name);
    }
}

/// The `FileDescriptorStoreMax` of the user service this process runs in,
/// as its manager reports it (`systemctl --user show`), for a manager that
/// exports no `$FDSTORE`. `None` when the process is in no service or the
/// manager does not answer. It runs `systemctl` and waits for it.
/// `prepare` applies the caller's child-environment policy before execution.
pub fn own_unit_fdstore_max(prepare: impl FnOnce(&mut std::process::Command)) -> Option<usize> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let unit = service_unit_from_cgroup(&cgroup)?;
    let output = fdstore_max_command(unit, prepare).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

fn fdstore_max_command(
    unit: &str,
    prepare: impl FnOnce(&mut std::process::Command),
) -> std::process::Command {
    let mut command = std::process::Command::new("systemctl");
    command
        .args([
            "--user",
            "show",
            unit,
            "--property=FileDescriptorStoreMax",
            "--value",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    prepare(&mut command);
    command
}

/// The service unit a cgroup v2 membership names: the innermost `.service`
/// component of its path.
fn service_unit_from_cgroup(cgroup: &str) -> Option<&str> {
    cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?
        .rsplit('/')
        .find(|component| component.ends_with(".service"))
}

pub fn pty_master_has_live_slave(fd: BorrowedFd<'_>) -> Result<bool> {
    let Some(tty_index) = pty_master_tty_index(fd)? else {
        return Ok(true);
    };
    let slave = PathBuf::from(format!("/dev/pts/{tty_index}"));
    let slave_id = std::fs::metadata(&slave)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));
    for proc_entry in std::fs::read_dir("/proc")? {
        let Ok(proc_entry) = proc_entry else {
            continue;
        };
        let file_name = proc_entry.file_name();
        let Some(pid) = file_name.to_str() else {
            continue;
        };
        if !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(proc_entry.path().join("fd")) else {
            continue;
        };
        for fd in fds {
            let Ok(fd) = fd else {
                continue;
            };
            let fd_path = fd.path();
            let Ok(link) = std::fs::read_link(&fd_path) else {
                continue;
            };
            if proc_fd_matches_slave(&link, &slave, slave_id, || {
                let meta = std::fs::metadata(&fd_path)?;
                Ok((meta.dev(), meta.ino()))
            }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn proc_fd_matches_slave(
    link: &Path,
    slave: &Path,
    slave_id: Option<(u64, u64)>,
    fd_meta: impl FnOnce() -> Result<(u64, u64)>,
) -> bool {
    if link != slave {
        return false;
    }
    let Some(expected) = slave_id else {
        return true;
    };
    match fd_meta() {
        Ok(actual) => actual == expected,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn fdstore_remove(name: &str) -> Result<()> {
    send_notify(
        None,
        &format!(
            "FDSTOREREMOVE=1
FDNAME={name}"
        ),
    )
}

fn notify(message: &str) -> Result<()> {
    send_notify(None, message)
}

fn send_notify(fd: Option<BorrowedFd<'_>>, message: &str) -> Result<()> {
    let Some(addr) = notify_socket_addr()? else {
        return Ok(());
    };
    let sock = UnixDatagram::unbound()?;
    sock.connect_addr(&addr)?;
    let iov = [IoSlice::new(message.as_bytes())];
    if let Some(fd) = fd {
        let fds = [fd];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        if !ancillary.push(SendAncillaryMessage::ScmRights(&fds)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "ancillary buffer too small for systemd notify message",
            ));
        }
        sendmsg(&sock, &iov, &mut ancillary, SendFlags::empty())?;
    } else {
        sock.send(message.as_bytes())?;
    }
    Ok(())
}

fn pty_master_tty_index(fd: BorrowedFd<'_>) -> Result<Option<u32>> {
    let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
    Ok(parse_pty_master_tty_index(&fdinfo))
}

fn parse_pty_master_tty_index(fdinfo: &str) -> Option<u32> {
    fdinfo.lines().find_map(|line| {
        let value = line.strip_prefix("tty-index:")?;
        value.trim().parse().ok()
    })
}

fn notify_socket_addr() -> Result<Option<SocketAddr>> {
    let Some(raw) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let raw = raw.to_string_lossy();
    if let Some(name) = raw.strip_prefix('@') {
        return SocketAddr::from_abstract_name(name.as_bytes()).map(Some);
    }
    SocketAddr::from_pathname(raw.as_ref()).map(Some)
}

fn listen_pidfdid_ok(raw: Option<&str>, own: Option<u64>) -> bool {
    let Some(raw) = raw else {
        return true;
    };
    let Ok(expected) = raw.parse::<u64>() else {
        return false;
    };
    own.is_some_and(|actual| actual == expected)
}

fn process_pidfdid(pid: u32) -> Option<u64> {
    let raw_pid = i32::try_from(pid).ok()?;
    let pid = Pid::from_raw(raw_pid)?;
    let pidfd = pidfd_open(pid, PidfdFlags::empty()).ok()?;
    let statfs = fstatfs(&pidfd).ok()?;
    if statfs.f_type as u64 != PID_FS_MAGIC {
        return None;
    }
    let stat = fstat(&pidfd).ok()?;
    if std::mem::size_of_val(&stat.st_ino) < 8 {
        return None;
    }
    Some(stat.st_ino as u64)
}

#[cfg(test)]
mod tests {
    #[test]
    fn fdstore_systemctl_applies_the_callers_environment_policy() {
        use std::ffi::OsStr;
        let mut prepared = 0;
        let command = super::fdstore_max_command("chan-devserver.service", |command| {
            prepared += 1;
            assert_eq!(command.get_program(), "systemctl");
            command.env("PATH", "/usr/bin").env_remove("PYTHONHOME");
        });
        assert_eq!(prepared, 1);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "--user",
                "show",
                "chan-devserver.service",
                "--property=FileDescriptorStoreMax",
                "--value"
            ]
        );
        let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(
            env.get(OsStr::new("PATH")),
            Some(&Some(OsStr::new("/usr/bin")))
        );
        assert_eq!(env.get(OsStr::new("PYTHONHOME")), Some(&None));
    }

    #[test]
    fn fdstore_query_executes_the_prepared_command() {
        let source = include_str!("linux.rs");
        let body = source
            .split_once("pub fn own_unit_fdstore_max(")
            .expect("query")
            .1
            .split_once("\nfn fdstore_max_command(")
            .expect("builder")
            .0;
        assert!(body.contains("fdstore_max_command(unit, prepare).output()"));
    }

    #[test]
    fn the_service_unit_is_the_innermost_service_in_the_cgroup_path() {
        let cgroup =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/chan-devserver.service\n";
        assert_eq!(
            super::service_unit_from_cgroup(cgroup),
            Some("chan-devserver.service")
        );
        assert_eq!(
            super::service_unit_from_cgroup("0::/user.slice/user-1000.slice/session-3.scope\n"),
            None,
            "a process in no service has no unit to ask"
        );
        assert_eq!(
            super::service_unit_from_cgroup("12:pids:/x.service\n"),
            None
        );
    }

    use super::*;

    use std::ffi::{OsStr, OsString};
    use std::fs::{remove_file, File, OpenOptions};
    use std::io::{ErrorKind, IoSliceMut, Read, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    use rustix::net::{recvmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
    use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
    use rustix::termios::{tcgetattr, tcsetattr, OptionalActions};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: &'static str,
        old: Option<OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
            let old = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, old }
        }

        fn remove(key: &'static str) -> Self {
            let old = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    struct SocketPathGuard(PathBuf);

    impl Drop for SocketPathGuard {
        fn drop(&mut self) {
            let _ = remove_file(&self.0);
        }
    }

    #[test]
    fn fdstore_remove_is_noop_without_notify_socket() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let _notify_socket = EnvGuard::remove("NOTIFY_SOCKET");
        fdstore_remove("chan.test").unwrap();
    }

    #[test]
    fn notify_barrier_is_noop_without_notify_socket() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let _notify_socket = EnvGuard::remove("NOTIFY_SOCKET");
        notify_barrier(Duration::from_millis(1)).unwrap();
    }

    #[test]
    fn watchdog_interval_reads_half_of_watchdog_usec() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let _watchdog_pid = EnvGuard::remove("WATCHDOG_PID");
        {
            let _guard = EnvGuard::set("WATCHDOG_USEC", "30000000");
            assert_eq!(watchdog_interval(), Some(Duration::from_secs(15)));
        }
        {
            let _guard = EnvGuard::set("WATCHDOG_USEC", "0");
            assert_eq!(watchdog_interval(), None, "zero means no watchdog");
        }
        {
            let _guard = EnvGuard::set("WATCHDOG_USEC", "nope");
            assert_eq!(watchdog_interval(), None, "garbage means no watchdog");
        }
        {
            let _guard = EnvGuard::remove("WATCHDOG_USEC");
            assert_eq!(watchdog_interval(), None, "unset means no watchdog");
        }
    }

    #[test]
    fn watchdog_interval_rejects_another_process_pid() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let own_pid = std::process::id();
        let other_pid = if own_pid == u32::MAX {
            own_pid - 1
        } else {
            own_pid + 1
        };
        let _watchdog_usec = EnvGuard::set("WATCHDOG_USEC", "30000000");
        let _watchdog_pid = EnvGuard::set("WATCHDOG_PID", other_pid.to_string());

        assert_eq!(watchdog_interval(), None);
    }

    #[test]
    fn watchdog_interval_accepts_only_a_valid_own_pid() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let _watchdog_usec = EnvGuard::set("WATCHDOG_USEC", "30000000");
        {
            let _watchdog_pid = EnvGuard::set("WATCHDOG_PID", std::process::id().to_string());
            assert_eq!(watchdog_interval(), Some(Duration::from_secs(15)));
        }
        {
            let _watchdog_pid = EnvGuard::set("WATCHDOG_PID", "not-a-pid");
            assert_eq!(watchdog_interval(), None);
        }
    }

    #[test]
    fn appimage_supervision_requires_own_image_and_parent_file_identity() {
        let parent = getppid().unwrap().as_raw_nonzero().get() as u32;
        let parent_exe = PathBuf::from(format!("/proc/{parent}/exe"));
        let own_exe = std::env::current_exe().unwrap();
        assert!(runtime_parent_matches(
            Some(&parent_exe),
            parent,
            &parent_exe
        ));
        assert!(!runtime_parent_matches(None, parent, &parent_exe));
        assert!(!runtime_parent_matches(Some(&own_exe), parent, &parent_exe));
        assert!(!runtime_parent_matches(Some(&parent_exe), 1, &parent_exe));
        assert!(!runtime_parent_matches(
            Some(&parent_exe),
            std::process::id(),
            &parent_exe
        ));
        assert!(!runtime_parent_matches(
            Some(Path::new("/absent-runtime")),
            parent,
            &parent_exe
        ));
        assert_eq!(
            ProcessSupervision::for_appimage(Some(&parent_exe)).runtime_parent,
            Some(parent)
        );
        assert_eq!(ProcessSupervision::for_appimage(None).runtime_parent, None);
        assert_eq!(
            ProcessSupervision::for_appimage(Some(&own_exe)).runtime_parent,
            None
        );
    }

    #[test]
    fn plain_supervision_never_arms_parent_death() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let _notify = EnvGuard::remove("NOTIFY_SOCKET");
        assert_eq!(
            rustix::process::parent_process_death_signal().unwrap(),
            None
        );
        let plain = ProcessSupervision::for_appimage(None)
            .arm_startup_parent_death()
            .unwrap();
        assert_eq!(plain.parent_death_thread, None);
        assert_eq!(
            rustix::process::parent_process_death_signal().unwrap(),
            None
        );
        plain.notify_ready().unwrap();
        assert_eq!(
            rustix::process::parent_process_death_signal().unwrap(),
            None
        );
    }

    #[test]
    fn parent_death_signal_is_cleared_only_on_its_arming_thread() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let _notify = EnvGuard::remove("NOTIFY_SOCKET");
        let parent = getppid().unwrap().as_raw_nonzero().get() as u32;
        let supervision = ProcessSupervision {
            runtime_parent: Some(parent),
            ..ProcessSupervision::default()
        }
        .arm_startup_parent_death()
        .unwrap();
        assert_eq!(
            rustix::process::parent_process_death_signal().unwrap(),
            Some(rustix::process::Signal::TERM)
        );
        let wrong_thread = thread::spawn(move || supervision.notify_ready().unwrap_err().kind())
            .join()
            .unwrap();
        assert_eq!(wrong_thread, ErrorKind::Other);
        assert_eq!(
            rustix::process::parent_process_death_signal().unwrap(),
            Some(rustix::process::Signal::TERM)
        );
        supervision.notify_ready().unwrap();
        assert_eq!(
            rustix::process::parent_process_death_signal().unwrap(),
            None
        );
    }

    #[test]
    fn appimage_supervision_watchdog_accepts_only_self_or_verified_parent() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let _usec = EnvGuard::set("WATCHDOG_USEC", "1000000");
        let parent = getppid().unwrap().as_raw_nonzero().get() as u32;
        let appimage = ProcessSupervision {
            runtime_parent: Some(parent),
            ..ProcessSupervision::default()
        };
        for (raw, plain_ok, appimage_ok) in [
            (std::process::id().to_string(), true, true),
            (parent.to_string(), false, true),
            ("0".to_string(), false, false),
            ("4294967295".to_string(), false, false),
            ("invalid".to_string(), false, false),
        ] {
            let _pid = EnvGuard::set("WATCHDOG_PID", &raw);
            assert_eq!(watchdog_interval().is_some(), plain_ok, "plain {raw}");
            assert_eq!(
                appimage.watchdog_interval().is_some(),
                appimage_ok,
                "AppImage {raw}"
            );
        }
    }

    #[test]
    fn appimage_supervision_claims_main_together_with_ready_only_for_runtime_child() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let path = std::env::temp_dir().join(format!(
            "ready-mainpid-{}-{}",
            std::process::id(),
            timestamp_nanos()
        ));
        let _guard = SocketPathGuard(path.clone());
        let socket = UnixDatagram::bind(&path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let _notify = EnvGuard::set("NOTIFY_SOCKET", &path);
        let mut buffer = [0; 128];
        ProcessSupervision::default().notify_ready().unwrap();
        let count = socket.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..count], b"READY=1");
        ProcessSupervision {
            runtime_parent: Some(getppid().unwrap().as_raw_nonzero().get() as u32),
            ..ProcessSupervision::default()
        }
        .notify_ready()
        .unwrap();
        let count = socket.recv(&mut buffer).unwrap();
        assert_eq!(
            &buffer[..count],
            format!("MAINPID={}\nREADY=1", std::process::id()).as_bytes()
        );
        assert!(
            socket.recv(&mut buffer).is_err(),
            "readiness and main PID must be one datagram"
        );
    }

    #[test]
    fn appimage_supervision_refuses_readiness_after_runtime_parent_changes() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let path = std::env::temp_dir().join(format!(
            "lost-parent-{}-{}",
            std::process::id(),
            timestamp_nanos()
        ));
        let _guard = SocketPathGuard(path.clone());
        let socket = UnixDatagram::bind(&path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let _notify = EnvGuard::set("NOTIFY_SOCKET", &path);
        // A reparented process no longer has the captured runtime as parent.
        let supervision = ProcessSupervision {
            runtime_parent: Some(std::process::id()),
            ..ProcessSupervision::default()
        };
        assert_eq!(
            supervision.notify_ready().unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        let mut buffer = [0; 128];
        assert!(
            socket.recv(&mut buffer).is_err(),
            "orphan must not announce readiness"
        );
    }

    struct ReparentFixture {
        dir: PathBuf,
        socket: UnixDatagram,
        child_pid: u32,
        child_pidfd: Option<OwnedFd>,
    }

    impl ReparentFixture {
        fn start(mode: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "chan-systemd-reparent-{}-{}",
                std::process::id(),
                timestamp_nanos()
            ));
            std::fs::create_dir(&dir).unwrap();
            let notify_socket = dir.join("notify.sock");
            let socket = UnixDatagram::bind(&notify_socket).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let exe = std::env::current_exe().unwrap();
            // The shell stays alive until its child has captured and checked it.
            let script = r#""$1" --exact linux::tests::appimage_runtime_reparent_child --ignored --nocapture >"$2/child.log" 2>&1 & child=$!; printf '%s\n' "$child" >"$2/child.pid"; i=0; while [ ! -e "$2/captured" ] && [ "$i" -lt 500 ]; do sleep 0.02; i=$((i + 1)); done; test -e "$2/captured""#;
            let status = Command::new("/bin/sh")
                .args(["-c", script, "sh"])
                .arg(&exe)
                .arg(&dir)
                .env("CHAN_SYSTEMD_REPARENT_DIR", &dir)
                .env("CHAN_SYSTEMD_REPARENT_MODE", mode)
                .env("NOTIFY_SOCKET", &notify_socket)
                .status()
                .unwrap();
            let child_pid = std::fs::read_to_string(dir.join("child.pid"))
                .unwrap()
                .trim()
                .parse::<u32>()
                .unwrap();
            let child_pidfd = i32::try_from(child_pid)
                .ok()
                .and_then(Pid::from_raw)
                .and_then(|pid| pidfd_open(pid, PidfdFlags::empty()).ok());
            let fixture = Self {
                dir,
                socket,
                child_pid,
                child_pidfd,
            };
            assert!(
                status.success(),
                "parent fixture failed: {}",
                std::fs::read_to_string(fixture.dir.join("child.log")).unwrap_or_default()
            );
            fixture
        }

        fn wait_for_result(&self) -> String {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Ok(result) = std::fs::read_to_string(self.dir.join("result")) {
                    return result;
                }
                assert!(
                    Instant::now() < deadline,
                    "child gave no result: {}",
                    std::fs::read_to_string(self.dir.join("child.log")).unwrap_or_default()
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for ReparentFixture {
        fn drop(&mut self) {
            if let Some(pidfd) = &self.child_pidfd {
                let _ = rustix::process::pidfd_send_signal(pidfd, rustix::process::Signal::KILL);
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn appimage_supervision_refuses_readiness_after_real_reparenting() {
        let fixture = ReparentFixture::start("readiness");
        let mut buffer = [0; 128];
        let count = fixture.socket.recv(&mut buffer).unwrap();
        assert_eq!(
            &buffer[..count],
            format!("MAINPID={}\nREADY=1", fixture.child_pid).as_bytes()
        );
        assert_eq!(fixture.wait_for_result(), "reparented and refused\n");
        fixture
            .socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        assert!(
            fixture.socket.recv(&mut buffer).is_err(),
            "reparented child must not send readiness again"
        );
    }

    #[test]
    fn appimage_runtime_parent_death_ends_startup_before_readiness() {
        let fixture = ReparentFixture::start("signal");
        let deadline = Instant::now() + Duration::from_secs(2);
        let proc_status = PathBuf::from(format!("/proc/{}/status", fixture.child_pid));
        loop {
            let status = std::fs::read_to_string(&proc_status).unwrap_or_default();
            if status.is_empty() || status.lines().any(|line| line.starts_with("State:\tZ")) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "AppImage child survived its runtime parent: {status}"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let mut buffer = [0; 128];
        fixture
            .socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        assert!(
            fixture.socket.recv(&mut buffer).is_err(),
            "orphaned child announced readiness"
        );
    }

    #[test]
    fn appimage_parent_death_signal_is_cleared_at_readiness() {
        let fixture = ReparentFixture::start("ready");
        let mut buffer = [0; 128];
        let count = fixture.socket.recv(&mut buffer).unwrap();
        assert_eq!(
            &buffer[..count],
            format!("MAINPID={}\nREADY=1", fixture.child_pid).as_bytes()
        );
        assert_eq!(
            fixture.wait_for_result(),
            "ready child survived reparenting\n"
        );
    }

    #[test]
    fn appimage_parent_death_arm_refuses_an_already_reparented_child() {
        let fixture = ReparentFixture::start("late-arm");
        assert_eq!(fixture.wait_for_result(), "late arm refused\n");
        let mut buffer = [0; 128];
        fixture
            .socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        assert!(fixture.socket.recv(&mut buffer).is_err());
    }

    #[test]
    #[ignore = "run by the real-reparenting fixtures"]
    fn appimage_runtime_reparent_child() {
        let dir = PathBuf::from(std::env::var_os("CHAN_SYSTEMD_REPARENT_DIR").unwrap());
        let before = getppid().unwrap().as_raw_nonzero().get() as u32;
        let parent_exe = std::fs::read_link(format!("/proc/{before}/exe")).unwrap();
        let supervision = ProcessSupervision::for_appimage(Some(&parent_exe));
        assert_eq!(supervision.runtime_parent, Some(before));
        let mode = std::env::var("CHAN_SYSTEMD_REPARENT_MODE").unwrap();
        if mode == "signal" {
            // This child has no server signal watcher: parent loss must end it directly.
            supervision.arm_startup_parent_death().unwrap();
            assert_eq!(
                rustix::process::parent_process_death_signal().unwrap(),
                Some(rustix::process::Signal::TERM)
            );
            std::fs::write(dir.join("captured"), "").unwrap();
            thread::sleep(Duration::from_secs(5));
            panic!("AppImage child survived its runtime parent");
        }
        if mode == "ready" {
            let supervision = supervision.arm_startup_parent_death().unwrap();
            assert_eq!(
                rustix::process::parent_process_death_signal().unwrap(),
                Some(rustix::process::Signal::TERM)
            );
            supervision.notify_ready().unwrap();
            assert_eq!(
                rustix::process::parent_process_death_signal().unwrap(),
                None
            );
        } else if mode == "readiness" {
            supervision.notify_ready().unwrap();
        }
        std::fs::write(dir.join("captured"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while getppid().map(|pid| pid.as_raw_nonzero().get() as u32) == Some(before)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(
            getppid().map(|pid| pid.as_raw_nonzero().get() as u32),
            Some(before)
        );
        if mode == "ready" {
            std::fs::write(dir.join("result"), "ready child survived reparenting\n").unwrap();
            return;
        }
        if mode == "late-arm" {
            assert_eq!(
                supervision.arm_startup_parent_death().unwrap_err().kind(),
                ErrorKind::BrokenPipe
            );
            assert_eq!(
                rustix::process::parent_process_death_signal().unwrap(),
                None
            );
            std::fs::write(dir.join("result"), "late arm refused\n").unwrap();
            return;
        }
        assert_eq!(
            supervision.notify_ready().unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        std::fs::write(dir.join("result"), "reparented and refused\n").unwrap();
    }

    #[test]
    fn appimage_supervision_adopts_only_addressed_activation_descriptors() {
        let exe = std::env::current_exe().unwrap();
        for (kind, pid, expected) in [
            ("plain", "self".to_string(), "1"),
            ("appimage", "self".to_string(), "1"),
            ("plain", std::process::id().to_string(), "0"),
            ("appimage", std::process::id().to_string(), "1"),
            ("appimage-pidfd", std::process::id().to_string(), "1"),
            ("appimage-bad-pidfd", std::process::id().to_string(), "0"),
            ("appimage", "0".to_string(), "0"),
            ("appimage", "4294967295".to_string(), "0"),
            ("appimage", "invalid".to_string(), "0"),
        ] {
            let output = Command::new("/bin/sh")
                .args(["-c", "exec 3</dev/null; exec \"$1\" linux::tests::appimage_activation_child --exact --nocapture", "sh"])
                .arg(&exe)
                .env("CHAN_SYSTEMD_ACTIVATION_TEST", kind)
                .env("CHAN_SYSTEMD_ACTIVATION_EXPECT", expected)
                .env("LISTEN_PID", pid)
                .env_remove("LISTEN_PIDFDID")
                .env("LISTEN_FDS", "1")
                .env("LISTEN_FDNAMES", "fixture")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{kind}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn appimage_activation_child() {
        let Ok(kind) = std::env::var("CHAN_SYSTEMD_ACTIVATION_TEST") else {
            return;
        };
        let context = ProcessSupervision {
            runtime_parent: kind
                .starts_with("appimage")
                .then(|| getppid().unwrap().as_raw_nonzero().get() as u32),
            ..ProcessSupervision::default()
        };
        if std::env::var("LISTEN_PID").as_deref() == Ok("self") {
            std::env::set_var("LISTEN_PID", std::process::id().to_string());
        }
        if kind == "appimage-pidfd" {
            let parent = getppid().unwrap().as_raw_nonzero().get() as u32;
            let Some(id) = process_pidfdid(parent) else {
                eprintln!("skipping kernel pidfs identity case: no pidfd inode available");
                return;
            };
            std::env::set_var("LISTEN_PIDFDID", id.to_string());
        } else if kind == "appimage-bad-pidfd" {
            std::env::set_var("LISTEN_PIDFDID", "0");
        }
        let fds = context.take_listen_fds();
        let expected: usize = std::env::var("CHAN_SYSTEMD_ACTIVATION_EXPECT")
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(fds.len(), expected);
        for fd in fds {
            assert_eq!(fd.name, "fixture");
            assert!(fcntl_getfd(&fd.fd).unwrap().contains(FdFlags::CLOEXEC));
            let mut file = File::from(fd.fd);
            assert_eq!(file.read(&mut [0]).unwrap(), 0);
        }
        for key in [
            "LISTEN_PID",
            "LISTEN_PIDFDID",
            "LISTEN_FDS",
            "LISTEN_FDNAMES",
        ] {
            assert!(std::env::var_os(key).is_none(), "{key} must be consumed");
        }
    }

    #[test]
    fn child_supervision_scrub_covers_all_notification_authority() {
        let mut removed = Vec::new();
        scrub_child_supervision_env(|key| removed.push(key));

        assert_eq!(removed, ["WATCHDOG_PID", "WATCHDOG_USEC", "NOTIFY_SOCKET"]);
    }

    #[test]
    fn listen_pidfdid_is_checked_when_available() {
        assert!(listen_pidfdid_ok(None, Some(42)));
        assert!(listen_pidfdid_ok(Some("42"), Some(42)));
        assert!(!listen_pidfdid_ok(Some("43"), Some(42)));
        assert!(!listen_pidfdid_ok(Some("nope"), Some(42)));
    }

    #[test]
    fn listen_pidfdid_is_rejected_when_kernel_cannot_report_own_id() {
        assert!(!listen_pidfdid_ok(Some("42"), None));
    }

    #[test]
    fn take_listen_fds_clears_systemd_activation_env_on_pid_mismatch() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let _listen_pid = EnvGuard::set("LISTEN_PID", "0");
        let _listen_pidfdid = EnvGuard::set("LISTEN_PIDFDID", "123");
        let _listen_fds = EnvGuard::set("LISTEN_FDS", "1");
        let _listen_fdnames = EnvGuard::set("LISTEN_FDNAMES", "chan.pty.test");

        assert!(take_listen_fds().is_empty());
        assert!(std::env::var_os("LISTEN_PID").is_none());
        assert!(std::env::var_os("LISTEN_PIDFDID").is_none());
        assert!(std::env::var_os("LISTEN_FDS").is_none());
        assert!(std::env::var_os("LISTEN_FDNAMES").is_none());
    }

    #[test]
    fn systemd_fdstore_e2e() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        if std::env::var_os("CHAN_SYSTEMD_FDSTORE_E2E").is_none() {
            eprintln!("skipping systemd fdstore e2e; set CHAN_SYSTEMD_FDSTORE_E2E=1");
            return;
        }
        if !command_status(Command::new("systemctl").args(["--user", "show-environment"])) {
            panic!("CHAN_SYSTEMD_FDSTORE_E2E=1 but systemctl --user is unavailable");
        }
        if !command_status(Command::new("systemd-run").arg("--version")) {
            panic!("CHAN_SYSTEMD_FDSTORE_E2E=1 but systemd-run is unavailable");
        }

        let unique = format!("{}-{}", std::process::id(), timestamp_nanos());
        let unit = format!("chan-systemd-fdstore-e2e-{unique}.service");
        let helper_unit = format!("chan-systemd-fdstore-e2e-helper-{unique}.service");
        let state = std::env::temp_dir().join(format!("chan-systemd-fdstore-e2e-{unique}.state"));
        let _state_guard = SocketPathGuard(state.clone());
        std::fs::write(&state, "store\n").unwrap();
        let cleanup = SystemdE2eCleanup {
            main_unit: unit.clone(),
            helper_unit: helper_unit.clone(),
            state: state.clone(),
        };

        let exe = std::env::current_exe().unwrap();
        let output = Command::new("systemd-run")
            .arg("--user")
            .arg("--unit")
            .arg(&unit)
            .arg("--property=Type=notify")
            .arg("--property=NotifyAccess=main")
            .arg("--property=FileDescriptorStoreMax=4")
            .arg("--property=KillMode=process")
            .arg("--property=RemainAfterExit=yes")
            .arg(format!(
                "--setenv=CHAN_SYSTEMD_FDSTORE_E2E_STATE={}",
                state.display()
            ))
            .arg(format!(
                "--setenv=CHAN_SYSTEMD_FDSTORE_E2E_HELPER={helper_unit}"
            ))
            .arg("--setenv=CHAN_SYSTEMD_FDSTORE_E2E_CHILD=1")
            .arg(exe.as_os_str())
            .arg("linux::tests::systemd_fdstore_e2e_child")
            .arg("--exact")
            .arg("--nocapture")
            .output()
            .unwrap();
        if !output.status.success() {
            panic_systemd_e2e(
                &cleanup,
                format!(
                    "systemd-run failed\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                ),
            );
        }
        if let Err(err) = wait_for_state(&state, "restore") {
            panic_systemd_e2e(&cleanup, err);
        }

        let output = Command::new("systemctl")
            .args(["--user", "restart", &unit])
            .output()
            .unwrap();
        if !output.status.success() {
            panic_systemd_e2e(
                &cleanup,
                format!(
                    "systemctl restart failed\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                ),
            );
        }
        if let Err(err) = wait_for_state(&state, "done") {
            panic_systemd_e2e(&cleanup, err);
        }
    }

    #[test]
    fn systemd_watchdog_fdstore_e2e() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        if std::env::var_os("CHAN_SYSTEMD_FDSTORE_E2E").is_none() {
            eprintln!("skipping systemd watchdog e2e; set CHAN_SYSTEMD_FDSTORE_E2E=1");
            return;
        }
        if !command_status(Command::new("systemctl").args(["--user", "show-environment"])) {
            panic!("CHAN_SYSTEMD_FDSTORE_E2E=1 but systemctl --user is unavailable");
        }
        if !command_status(Command::new("systemd-run").arg("--version")) {
            panic!("CHAN_SYSTEMD_FDSTORE_E2E=1 but systemd-run is unavailable");
        }

        let unique = format!("{}-{}", std::process::id(), timestamp_nanos());
        let unit = format!("chan-systemd-watchdog-e2e-{unique}.service");
        let helper_unit = format!("chan-systemd-watchdog-e2e-helper-{unique}.service");
        let state = std::env::temp_dir().join(format!("chan-systemd-watchdog-e2e-{unique}.state"));
        let _state_guard = SocketPathGuard(state.clone());
        std::fs::write(&state, "store\n").unwrap();
        let cleanup = SystemdE2eCleanup {
            main_unit: unit.clone(),
            helper_unit: helper_unit.clone(),
            state: state.clone(),
        };

        let exe = std::env::current_exe().unwrap();
        let output = Command::new("systemd-run")
            .arg("--user")
            .arg("--unit")
            .arg(&unit)
            .arg("--property=Type=notify")
            .arg("--property=NotifyAccess=main")
            .arg("--property=FileDescriptorStoreMax=4")
            .arg("--property=KillMode=process")
            .arg("--property=WatchdogSec=2s")
            .arg("--property=Restart=on-watchdog")
            .arg("--property=TimeoutStopSec=1s")
            .arg("--property=RemainAfterExit=yes")
            .arg(format!(
                "--setenv=CHAN_SYSTEMD_FDSTORE_E2E_STATE={}",
                state.display()
            ))
            .arg(format!(
                "--setenv=CHAN_SYSTEMD_FDSTORE_E2E_HELPER={helper_unit}"
            ))
            .arg("--setenv=CHAN_SYSTEMD_FDSTORE_E2E_CHILD=1")
            .arg("--setenv=CHAN_SYSTEMD_WATCHDOG_E2E=1")
            .arg(exe.as_os_str())
            .arg("linux::tests::systemd_fdstore_e2e_child")
            .arg("--exact")
            .arg("--nocapture")
            .output()
            .unwrap();
        if !output.status.success() {
            panic_systemd_e2e(
                &cleanup,
                format!(
                    "systemd-run failed\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                ),
            );
        }
        if let Err(err) = wait_for_state(&state, "restore") {
            panic_systemd_e2e(&cleanup, err);
        }

        let first_pid = systemd_unit_u32_property(&unit, "MainPID")
            .filter(|pid| *pid != 0)
            .unwrap_or_else(|| panic_systemd_e2e(&cleanup, "unit has no main pid after READY"));
        thread::sleep(Duration::from_secs(5));
        let healthy_pid = systemd_unit_u32_property(&unit, "MainPID").unwrap_or_default();
        let early_restarts = systemd_unit_u32_property(&unit, "NRestarts").unwrap_or_default();
        if healthy_pid != first_pid || early_restarts != 0 || read_state_phase(&state) != "restore"
        {
            panic_systemd_e2e(
                &cleanup,
                format!(
                    "healthy watchdog service restarted before SIGSTOP: \
                     first pid {first_pid}, current pid {healthy_pid}, \
                     restarts {early_restarts}"
                ),
            );
        }

        let stopped = Command::new("kill")
            .args(["-STOP", &first_pid.to_string()])
            .status()
            .is_ok_and(|status| status.success());
        if !stopped {
            panic_systemd_e2e(&cleanup, format!("failed to SIGSTOP pid {first_pid}"));
        }
        if let Err(err) = wait_for_state(&state, "done") {
            panic_systemd_e2e(&cleanup, err);
        }
        let journal = unit_journal(&unit);
        if !journal.contains("Watchdog timeout") {
            panic_systemd_e2e(
                &cleanup,
                "systemd journal did not record a watchdog timeout",
            );
        }
    }

    #[test]
    fn systemd_fdstore_e2e_child() {
        if std::env::var_os("CHAN_SYSTEMD_FDSTORE_E2E_CHILD").is_none() {
            return;
        }
        let state = PathBuf::from(std::env::var_os("CHAN_SYSTEMD_FDSTORE_E2E_STATE").unwrap());
        match read_state_phase(&state).as_str() {
            "store" => systemd_fdstore_e2e_store(&state),
            "restore" => systemd_fdstore_e2e_restore(&state),
            phase => panic!("unexpected e2e phase {phase:?}"),
        }
    }

    #[test]
    fn fdstore_preserves_pty_master_io_across_transfer() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let socket_path = temp_notify_socket_path();
        let _socket_path = SocketPathGuard(socket_path.clone());
        let notify = UnixDatagram::bind(&socket_path).unwrap();
        notify
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let _notify_socket = EnvGuard::set("NOTIFY_SOCKET", socket_path.as_os_str());

        let (mut master, mut slave) = open_test_pty();

        set_raw(&slave);
        set_nonblocking(&master);
        set_nonblocking(&slave);

        assert!(pty_master_has_live_slave(master.as_fd()).unwrap());
        assert_pty_roundtrip(&mut master, &mut slave, b"before-store");

        fdstore("chan.pty.test", master.as_fd()).unwrap();
        let (message, stored_master) = recv_fdstore_message(&notify);
        assert!(message.contains("FDSTORE=1"), "message: {message:?}");
        assert!(
            message.contains("FDNAME=chan.pty.test"),
            "message: {message:?}"
        );
        assert!(message.contains("FDPOLL=0"), "message: {message:?}");

        drop(master);

        let mut restored_master = File::from(stored_master);
        set_nonblocking(&restored_master);
        assert!(pty_master_has_live_slave(restored_master.as_fd()).unwrap());
        assert_pty_roundtrip(&mut restored_master, &mut slave, b"after-store");

        drop(slave);
        assert!(!pty_master_has_live_slave(restored_master.as_fd()).unwrap());
    }

    #[test]
    fn pty_master_tty_index_parser_accepts_fdinfo_spacing() {
        assert_eq!(
            parse_pty_master_tty_index("pos:\t0\nflags:\t02400002\ntty-index:\t3\n"),
            Some(3)
        );
        assert_eq!(
            parse_pty_master_tty_index("pos:\t0\ntty-index: 12\n"),
            Some(12)
        );
        assert_eq!(parse_pty_master_tty_index("pos:\t0\n"), None);
    }

    #[test]
    fn proc_fd_matches_slave_requires_matching_devpts_identity() {
        let slave = Path::new("/dev/pts/1");
        assert!(proc_fd_matches_slave(slave, slave, Some((140, 4)), || Ok(
            (140, 4)
        )));
        assert!(!proc_fd_matches_slave(slave, slave, Some((140, 4)), || Ok(
            (31, 4)
        )));
        assert!(!proc_fd_matches_slave(
            Path::new("/dev/pts/2"),
            slave,
            Some((140, 4)),
            || panic!("non-matching link must not stat fd")
        ));
        assert!(!proc_fd_matches_slave(
            slave,
            slave,
            Some((140, 4)),
            || Err(std::io::Error::from(ErrorKind::NotFound))
        ));
        assert!(proc_fd_matches_slave(slave, slave, Some((140, 4)), || Err(
            std::io::Error::from(ErrorKind::PermissionDenied)
        )));
        assert!(proc_fd_matches_slave(slave, slave, None, || panic!(
            "absent slave identity falls back to path match"
        )));
    }

    fn systemd_fdstore_e2e_store(state: &Path) {
        let helper_unit = std::env::var("CHAN_SYSTEMD_FDSTORE_E2E_HELPER").unwrap();
        let (mut master, slave, slave_path) = open_test_pty_with_slave_path();

        set_raw(&slave);
        set_nonblocking(&master);

        start_systemd_cat_helper(&helper_unit, &slave_path);
        drop(slave);

        wait_for_live_pty_slave(master.as_fd(), "systemd helper");
        assert_cat_echo(&mut master, b"real-systemd-before-store");

        fdstore("chan.pty.e2e", master.as_fd()).unwrap();
        notify_barrier(Duration::from_secs(5)).unwrap();
        write_e2e_state(state, "restore", &helper_unit);
        notify_ready().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let watchdog_tick = std::env::var_os("CHAN_SYSTEMD_WATCHDOG_E2E").map(|_| {
            watchdog_interval()
                .expect("systemd watchdog e2e child has watchdog supervision")
                .min(Duration::from_millis(500))
        });
        while Instant::now() < deadline {
            let tick = watchdog_tick.unwrap_or(Duration::from_millis(100));
            thread::sleep(tick);
            if watchdog_tick.is_some() {
                notify_watchdog().unwrap();
            }
        }
        panic!("timed out waiting for systemd to restart e2e unit");
    }

    fn systemd_fdstore_e2e_restore(state: &Path) {
        let helper_unit = read_state_helper_unit(state).expect("helper_unit in e2e state");
        let mut named = take_listen_fds();
        assert_eq!(
            named.iter().filter(|fd| fd.name == "chan.pty.e2e").count(),
            1,
            "fdstore restore must contain exactly one PTY: {named:?}"
        );
        let idx = named
            .iter()
            .position(|fd| fd.name == "chan.pty.e2e")
            .unwrap_or_else(|| panic!("chan.pty.e2e missing from LISTEN_FDS: {named:?}"));
        let mut master = File::from(named.remove(idx).fd);
        set_nonblocking(&master);

        assert!(pty_master_has_live_slave(master.as_fd()).unwrap());
        assert_cat_echo(&mut master, b"real-systemd-after-store");

        stop_systemd_unit(&helper_unit).unwrap_or_else(|err| panic!("{err}"));
        write_e2e_state(state, "done", &helper_unit);
        notify_ready().unwrap();
    }

    fn temp_notify_socket_path() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "chan-systemd-test-{}-{nanos}.sock",
            std::process::id()
        ))
    }

    fn open_test_pty() -> (File, File) {
        let (master, slave, _) = open_test_pty_with_slave_path();
        (master, slave)
    }

    fn open_test_pty_with_slave_path() -> (File, File, PathBuf) {
        let master_fd =
            openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
        grantpt(&master_fd).unwrap();
        unlockpt(&master_fd).unwrap();
        let slave_path = PathBuf::from(
            ptsname(&master_fd, Vec::new())
                .unwrap()
                .into_string()
                .unwrap(),
        );
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&slave_path)
            .unwrap();
        (File::from(master_fd), slave, slave_path)
    }

    fn set_raw(file: &File) {
        let mut termios = tcgetattr(file).unwrap();
        termios.make_raw();
        tcsetattr(file, OptionalActions::Now, &termios).unwrap();
    }

    fn set_nonblocking(file: &File) {
        let flags = fcntl_getfl(file).unwrap();
        fcntl_setfl(file, flags | OFlags::NONBLOCK).unwrap();
    }

    fn recv_fdstore_message(sock: &UnixDatagram) -> (String, OwnedFd) {
        let mut bytes = [0u8; 512];
        let mut control_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut received_fds = Vec::new();
        let received_bytes = {
            let mut iov = [IoSliceMut::new(&mut bytes)];
            let mut control = RecvAncillaryBuffer::new(&mut control_space);
            let msg = recvmsg(sock, &mut iov, &mut control, RecvFlags::empty()).unwrap();
            for ancillary in control.drain() {
                if let RecvAncillaryMessage::ScmRights(fds) = ancillary {
                    received_fds.extend(fds);
                }
            }
            msg.bytes
        };
        assert_eq!(received_fds.len(), 1);
        (
            String::from_utf8_lossy(&bytes[..received_bytes]).into_owned(),
            received_fds.remove(0),
        )
    }

    fn assert_cat_echo(master: &mut File, bytes: &[u8]) {
        write_all_eventually(master, bytes);
        read_exact_eventually(master, bytes);
    }

    fn assert_pty_roundtrip(master: &mut File, slave: &mut File, label: &[u8]) {
        let to_slave = [label, b":master-to-slave"].concat();
        write_all_eventually(master, &to_slave);
        read_exact_eventually(slave, &to_slave);

        let to_master = [label, b":slave-to-master"].concat();
        write_all_eventually(slave, &to_master);
        read_exact_eventually(master, &to_master);
    }

    fn write_all_eventually(file: &mut File, mut bytes: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !bytes.is_empty() {
            match file.write(bytes) {
                Ok(0) => panic!("PTY write returned EOF"),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if transient_io(&e) => wait_for_io(deadline, "write"),
                Err(e) => panic!("PTY write failed: {e}"),
            }
        }
    }

    fn read_exact_eventually(file: &mut File, expected: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut got = Vec::with_capacity(expected.len());
        let mut buf = [0u8; 64];
        while got.len() < expected.len() {
            match file.read(&mut buf) {
                Ok(0) => wait_for_io(deadline, "read"),
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) if transient_io(&e) => wait_for_io(deadline, "read"),
                Err(e) => panic!("PTY read failed: {e}"),
            }
        }
        assert_eq!(got, expected);
    }

    fn transient_io(e: &std::io::Error) -> bool {
        matches!(
            e.kind(),
            ErrorKind::WouldBlock | ErrorKind::Interrupted | ErrorKind::TimedOut
        )
    }

    fn wait_for_io(deadline: Instant, op: &str) {
        assert!(Instant::now() < deadline, "timed out waiting for PTY {op}");
        thread::sleep(Duration::from_millis(10));
    }

    fn command_status(command: &mut Command) -> bool {
        command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn systemd_unit_u32_property(unit: &str, property: &str) -> Option<u32> {
        let output = Command::new("systemctl")
            .args(["--user", "show", unit, "--property", property, "--value"])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().parse().ok())
            .flatten()
    }

    fn timestamp_nanos() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    }

    fn read_state_phase(state: &Path) -> String {
        std::fs::read_to_string(state)
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .to_string()
    }

    fn read_state_helper_unit(state: &Path) -> Option<String> {
        std::fs::read_to_string(state)
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("helper_unit="))
            .filter(|unit| !unit.is_empty())
            .map(ToOwned::to_owned)
    }

    fn write_e2e_state(state: &Path, phase: &str, helper_unit: &str) {
        std::fs::write(state, format!("{phase}\nhelper_unit={helper_unit}\n")).unwrap();
    }

    fn wait_for_state(state: &Path, expected: &str) -> std::result::Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if read_state_phase(state) == expected {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for e2e state {expected:?}; current state:\n{}",
                    std::fs::read_to_string(state).unwrap_or_default()
                ));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_for_live_pty_slave(fd: BorrowedFd<'_>, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match pty_master_has_live_slave(fd) {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => panic!("failed to inspect PTY slave for {label}: {e}"),
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for PTY slave owned by {label}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn start_systemd_cat_helper(unit: &str, slave_path: &Path) {
        let output = Command::new("systemd-run")
            .arg("--user")
            .arg("--unit")
            .arg(unit)
            .arg("--property=Type=simple")
            .arg("--property=KillMode=process")
            .arg(format!(
                "--property=StandardInput=file:{}",
                slave_path.display()
            ))
            .arg(format!(
                "--property=StandardOutput=file:{}",
                slave_path.display()
            ))
            .arg("--property=StandardError=null")
            .arg("cat")
            .output()
            .unwrap();
        if !output.status.success() {
            panic!(
                "systemd-run helper failed\nunit: {unit}\nslave: {}\nstdout:\n{}\nstderr:\n{}",
                slave_path.display(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn stop_systemd_unit(unit: &str) -> std::result::Result<(), String> {
        let output = Command::new("systemctl")
            .args(["--user", "stop", unit])
            .output()
            .map_err(|e| format!("systemctl stop {unit} failed: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "systemctl stop {unit} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }

    struct SystemdE2eCleanup {
        main_unit: String,
        helper_unit: String,
        state: PathBuf,
    }

    impl Drop for SystemdE2eCleanup {
        fn drop(&mut self) {
            cleanup_systemd_e2e_units(&self.main_unit, &self.helper_unit, &self.state);
        }
    }

    fn panic_systemd_e2e(cleanup: &SystemdE2eCleanup, message: impl AsRef<str>) -> ! {
        let state = std::fs::read_to_string(&cleanup.state).unwrap_or_default();
        let helper_unit =
            read_state_helper_unit(&cleanup.state).unwrap_or_else(|| cleanup.helper_unit.clone());
        let main_journal = unit_journal(&cleanup.main_unit);
        let helper_journal = unit_journal(&helper_unit);
        panic!(
            "{}\nstate:\n{}\nmain journal ({}):\n{}\nhelper journal ({}):\n{}",
            message.as_ref(),
            state,
            cleanup.main_unit,
            main_journal,
            helper_unit,
            helper_journal
        );
    }

    fn cleanup_systemd_e2e_units(main_unit: &str, helper_unit: &str, state: &Path) {
        let state_helper = read_state_helper_unit(state);
        if let Some(helper) = state_helper.as_deref() {
            cleanup_systemd_stop(helper);
        }
        if state_helper.as_deref() != Some(helper_unit) {
            cleanup_systemd_stop(helper_unit);
        }
        cleanup_systemd_stop(main_unit);
        cleanup_systemd_clean_fdstore(main_unit);
        if let Some(helper) = state_helper.as_deref() {
            cleanup_systemd_reset_failed(helper);
        }
        if state_helper.as_deref() != Some(helper_unit) {
            cleanup_systemd_reset_failed(helper_unit);
        }
        cleanup_systemd_reset_failed(main_unit);
    }

    fn cleanup_systemd_stop(unit: &str) {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn cleanup_systemd_clean_fdstore(unit: &str) {
        let _ = Command::new("systemctl")
            .args(["--user", "clean", "--what=fdstore", unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn cleanup_systemd_reset_failed(unit: &str) {
        let _ = Command::new("systemctl")
            .args(["--user", "reset-failed", unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn unit_journal(unit: &str) -> String {
        Command::new("journalctl")
            .args(["--user", "-u", unit, "-n", "80", "--no-pager"])
            .output()
            .ok()
            .map(|output| {
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                text.push_str(&String::from_utf8_lossy(&output.stderr));
                text
            })
            .unwrap_or_default()
    }
}
