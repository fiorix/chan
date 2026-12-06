// Locations chan uses on this machine.
//
// Layout:
//
//                config_dir
//                ----------------
//   all          ~/.chan
//
// `~/.chan/config.toml` holds the registry of known workspaces
// (chan-workspace's responsibility). Editor / UI preferences (fonts,
// theme, API keys) live elsewhere and are an app-level concern;
// chan-workspace does not read or write them.
//
// Per-workspace metadata lives under `~/.chan/workspaces/<metadata_key>/`.
// The key is derived from the canonical workspace root at registration
// time and preserved across `Library::move_workspace`, so moving the
// workspace directory updates only the registry row.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

#[cfg(target_os = "android")]
static APP_DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Set Android's private files directory before any chan config is opened.
/// The caller must resolve `Context.getFilesDir()` before constructing the
/// app state. A second call is rejected because changing the home after a
/// config open would split one process's state across directories.
#[cfg(target_os = "android")]
pub fn set_app_data_dir(path: PathBuf) -> Result<(), PathBuf> {
    APP_DATA_DIR.set(path)
}

/// Per-user config dir. Holds the global `config.toml` (workspace
/// registry + default-workspace). Uses `.chan` under the OS-provided home
/// on desktop platforms, under the app sandbox's Application Support on iOS
/// (Apple's backed-up home for app data), and under the private files
/// directory supplied by Android's `Context.getFilesDir()` on Android.
///
/// `CHAN_HOME` overrides this with the directory to use IN PLACE OF `~/.chan`
/// (CARGO_HOME / GNUPGHOME semantics -- the dir itself, not a parent): set
/// `CHAN_HOME=/tmp/x` and chan reads its registry, devservers, and config under
/// `/tmp/x`, leaving the real `~/.chan` untouched (an isolated smoke instance).
/// Checked FIRST, so every delegator (`state_dir`, `cache_dir`,
/// `global_config_path`, `workspaces_dir`, …) inherits it. This is the SINGLE
/// authority for the chan home; nothing else resolves `~/.chan` independently.
/// If the OS cannot resolve a home directory, chan falls back to
/// `/var/tmp/chan-<uid>` on Unix and `C:\ProgramData\chan` on Windows, then
/// to a fresh private directory under a temp location, and only last to
/// `.chan` under the working directory; see `resolve_fallback_home`. The
/// choice is made once per process and logged.
pub fn config_dir() -> PathBuf {
    config_dir_with_sources(chan_home_override(), android_app_data_dir(), os_home_dir())
}

#[cfg(target_os = "android")]
fn android_app_data_dir() -> Option<PathBuf> {
    APP_DATA_DIR.get().cloned()
}

#[cfg(not(target_os = "android"))]
fn android_app_data_dir() -> Option<PathBuf> {
    None
}

/// The OS home the chan home hangs under: the sandbox's Application
/// Support on iOS, the login home elsewhere when Android has no hook.
#[cfg(target_os = "ios")]
fn os_home_dir() -> Option<PathBuf> {
    dirs::data_dir()
}

/// The OS home the chan home hangs under: the sandbox's Application
/// Support on iOS, the login home elsewhere when Android has no hook.
#[cfg(not(target_os = "ios"))]
fn os_home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

fn config_dir_with_sources(
    override_dir: Option<PathBuf>,
    app_data_dir: Option<PathBuf>,
    home: Option<PathBuf>,
) -> PathBuf {
    config_dir_from(
        override_dir,
        app_data_dir,
        home,
        home_unavailable_config_dir,
    )
}

/// Resolve the chan home from an injected override, Android files dir, OS home and fallback.
/// Keeping these inputs explicit makes the unavailable-home branch testable
/// without mutating the process environment or touching the host's real
/// fallback locations.
fn config_dir_from(
    override_dir: Option<PathBuf>,
    app_data_dir: Option<PathBuf>,
    home: Option<PathBuf>,
    fallback: impl FnOnce() -> PathBuf,
) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir;
    }
    default_config_dir(app_data_dir.or(home), fallback)
}

fn default_config_dir(home: Option<PathBuf>, fallback: impl FnOnce() -> PathBuf) -> PathBuf {
    home.map(|path| path.join(".chan")).unwrap_or_else(fallback)
}

#[cfg(unix)]
fn home_unavailable_config_dir() -> PathBuf {
    // Resolved once: the later steps make a fresh directory per call, and
    // one process must not scatter its state across several homes.
    static RESOLVED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    RESOLVED
        .get_or_init(|| {
            let home = unix_fallback_home(
                Path::new("/var/tmp"),
                &std::env::temp_dir(),
                std::env::current_dir().ok().as_deref(),
                rustix::process::getuid().as_raw(),
            );
            home.report();
            home.path
        })
        .clone()
}

#[cfg(windows)]
fn home_unavailable_config_dir() -> PathBuf {
    static RESOLVED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    RESOLVED
        .get_or_init(|| {
            let home = resolve_fallback_home(
                Path::new(r"C:\ProgramData\chan"),
                vet_windows_home,
                &[&std::env::temp_dir()],
                "chan-",
                std::env::current_dir().ok().as_deref(),
            );
            home.report();
            home.path
        })
        .clone()
}

/// Where chan put its home when the OS home could not be resolved, with
/// one line per location it refused on the way and one per caveat about the
/// location it took.
#[derive(Debug)]
struct FallbackHome {
    path: PathBuf,
    refused: Vec<String>,
    caveats: Vec<String>,
}

impl FallbackHome {
    fn report(&self) {
        for why in &self.refused {
            tracing::warn!("chan home fallback refused {why}");
        }
        for caveat in &self.caveats {
            tracing::warn!("chan home fallback: {caveat}");
        }
        tracing::warn!(
            "no OS home directory; using {} as the chan home",
            self.path.display()
        );
    }
}

/// The fallback chain, in order of preference. A broken system must never
/// stop chan from starting, so every step that fails is recorded and the
/// next one tried, and the last step cannot fail:
///
/// 1. `predictable`, accepted only if `vet` passes. It is the one location
///    a later run finds again, which keeps the registry and tokens across
///    restarts.
/// 2. A fresh directory under each of `fresh_parents`, made by mkdtemp, so
///    no other user can have prepared it. It is new per process, so state
///    kept there does not survive a restart.
/// 3. `.chan` under the working directory, where chan otherwise never keeps
///    state, created `0700` and absolute whenever the working directory can
///    be read. Nothing vets it, because nothing is left to fall back to; a
///    checkout used this way gains an untracked `.chan` holding the config
///    and its token. When the working directory cannot be read the path is
///    relative, and the caveat says so.
fn resolve_fallback_home(
    predictable: &Path,
    vet: impl Fn(&Path) -> Result<(), String>,
    fresh_parents: &[&Path],
    fresh_prefix: &str,
    cwd: Option<&Path>,
) -> FallbackHome {
    let mut refused = Vec::new();
    match vet(predictable) {
        Ok(()) => {
            return FallbackHome {
                path: predictable.to_path_buf(),
                refused,
                caveats: Vec::new(),
            }
        }
        Err(why) => refused.push(format!("{}: {why}", predictable.display())),
    }
    let mut tried: Vec<&Path> = Vec::new();
    for parent in fresh_parents {
        if tried.contains(parent) {
            continue;
        }
        tried.push(parent);
        let mut builder = tempfile::Builder::new();
        builder.prefix(fresh_prefix);
        // Private from creation rather than chmod'ed after it: the directory
        // is never visible under a laxer mode.
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        match builder.tempdir_in(parent) {
            Ok(dir) => {
                return FallbackHome {
                    path: dir.keep(),
                    refused,
                    caveats: Vec::new(),
                }
            }
            Err(error) => refused.push(format!(
                "{}: cannot create a private directory there: {error}",
                parent.display()
            )),
        }
    }
    let mut caveats = Vec::new();
    let path = match cwd {
        Some(cwd) => {
            let path = cwd.join(".chan");
            if let Err(error) = create_private_dir(&path) {
                caveats.push(format!("cannot create {}: {error}", path.display()));
            }
            path
        }
        None => {
            // Nothing is created: with no readable working directory there
            // is no telling where a relative `.chan` would land.
            caveats.push(
                "the working directory could not be read, so the chan home `.chan` \
                 is relative to whatever directory chan runs in"
                    .to_string(),
            );
            PathBuf::from(".chan")
        }
    };
    FallbackHome {
        path,
        refused,
        caveats,
    }
}

/// Create `path` as a directory, `0700` on Unix; an existing one is left as
/// it is, since the last resort has nothing left to refuse it for.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    };
    #[cfg(not(unix))]
    let created = std::fs::create_dir(path);
    match created {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// The Unix chain: `/var/tmp/chan-<uid>`, then mkdtemp under `/var/tmp` and
/// the temp dir, then the working directory. `/var/tmp` is world-writable,
/// so another local user can create the predictable name first.
#[cfg(unix)]
fn unix_fallback_home(
    var_tmp: &Path,
    temp_dir: &Path,
    cwd: Option<&Path>,
    uid: u32,
) -> FallbackHome {
    resolve_fallback_home(
        &var_tmp.join(format!("chan-{uid}")),
        |path| vet_private_dir(path, uid),
        &[var_tmp, temp_dir],
        &format!("chan-{uid}-"),
        cwd,
    )
}

/// Make `path` a directory only `uid` can use, or say why it cannot be one:
/// create it `0700`, and accept an existing entry only when it is a real
/// directory owned by `uid`, tightening its mode if needed.
#[cfg(unix)]
fn vet_private_dir(path: &Path, uid: u32) -> Result<(), String> {
    use rustix::fs::{fchmod, fstat, lstat, mkdir, open, FileType, Mode, OFlags};
    use rustix::io::Errno;

    let describe = |errno: Errno| std::io::Error::from(errno).to_string();
    match mkdir(path, Mode::RWXU) {
        Ok(()) => {}
        Err(errno) if errno == Errno::EXIST => {}
        Err(errno) => return Err(format!("cannot create it: {}", describe(errno))),
    }
    let stat = lstat(path).map_err(|errno| format!("cannot stat it: {}", describe(errno)))?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => {}
        FileType::Symlink => return Err("it is a symlink".to_string()),
        _ => return Err("it is not a directory".to_string()),
    }
    // Everything after the lstat goes through one descriptor that cannot
    // follow a link swapped in since, so the owner read and the mode change
    // both land on the directory that was checked.
    let dir = open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| format!("cannot open it as a directory: {}", describe(errno)))?;
    let stat = fstat(&dir).map_err(|errno| format!("cannot stat it: {}", describe(errno)))?;
    if stat.st_uid != uid {
        return Err(format!("it is owned by uid {}", stat.st_uid));
    }
    if stat.st_mode & 0o777 != 0o700 {
        fchmod(&dir, Mode::RWXU).map_err(|errno| {
            format!(
                "it has mode {:o} and cannot be made private: {}",
                stat.st_mode & 0o777,
                describe(errno)
            )
        })?;
    }
    Ok(())
}

/// Windows vetting refuses a reparse point and a non-directory. It has no
/// owner check, so a `C:\ProgramData\chan` that another user created first is
/// trusted, and because a subdirectory of `C:\ProgramData` gives its creator
/// full control, that user keeps control of chan's home. Reading the owner
/// needs the Windows security API, which this does not call.
#[cfg(windows)]
fn vet_windows_home(path: &Path) -> Result<(), String> {
    match std::fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("cannot create it: {error}")),
    }
    let meta =
        std::fs::symlink_metadata(path).map_err(|error| format!("cannot stat it: {error}"))?;
    if meta.file_type().is_symlink() {
        return Err("it is a symlink".to_string());
    }
    if !meta.is_dir() {
        return Err("it is not a directory".to_string());
    }
    Ok(())
}

/// The `CHAN_HOME` override, if set to a non-empty value: the directory chan
/// uses IN PLACE OF `~/.chan` (CARGO_HOME / GNUPGHOME semantics -- the dir
/// itself). The SINGLE place the env is read, shared by [`config_dir`] and
/// [`local_bin_dir`] so the two never drift. `var_os` (a path need not be
/// UTF-8); an empty value is treated as unset so `CHAN_HOME=` does not collapse
/// the home to the cwd.
fn chan_home_override() -> Option<PathBuf> {
    chan_home_override_from(std::env::var_os("CHAN_HOME"))
}

fn chan_home_override_from(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    value.filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The dir chan-desktop installs the `chan`/`cs` bin shims into:
/// `CHAN_HOME/.local/bin` when `CHAN_HOME` is set (so an isolated smoke
/// instance's shims do not clobber the real `~/.local/bin/chan`), else
/// `$HOME/.local/bin`. `None` when neither `CHAN_HOME` nor `$HOME` resolves.
///
/// NOTE: unlike [`config_dir`], the unset fallback is `$HOME/.local/bin`, NOT
/// `$HOME/.chan/...` -- it is the standard user bin dir, so it does NOT route
/// through `config_dir`. The base is `CHAN_HOME`-or-`$HOME`, then `.local/bin`.
pub fn local_bin_dir() -> Option<PathBuf> {
    local_bin_dir_with_sources(chan_home_override(), dirs::home_dir())
}

fn local_bin_dir_with_sources(
    override_dir: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    override_dir
        .or(home)
        .map(|base| base.join(".local").join("bin"))
}

/// Per-user state dir. Kept as `~/.chan` for callers that still ask
/// chan-workspace for a global state root.
pub fn state_dir() -> PathBuf {
    config_dir()
}

/// Per-user cache dir. Kept as `~/.chan` for callers that still ask
/// chan-workspace for a global cache root.
pub fn cache_dir() -> PathBuf {
    config_dir()
}

/// Global config file. Workspace registry and per-machine defaults.
pub fn global_config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Per-workspace metadata parent.
pub fn workspaces_dir() -> PathBuf {
    config_dir().join("workspaces")
}

/// Stable metadata key for a workspace root.
///
/// The readable prefix is the canonical absolute path with path
/// separators and filename-awkward characters replaced by `-`. The
/// 8-hex suffix is a deterministic hash of the same canonical path
/// string, preventing collisions between similar slugs.
pub fn metadata_key_for_root(workspace_root: &Path) -> String {
    metadata_key_for_canonical(&canonicalize_normalized(workspace_root))
}

/// [`metadata_key_for_root`] of a path that is already canonical, without
/// touching the filesystem.
pub(crate) fn metadata_key_for_canonical(canonical: &Path) -> String {
    let canonical_s = canonical.as_os_str().to_string_lossy();
    let slug = metadata_slug(&canonical_s);
    format!("{slug}-{}", canonical_hash8(&canonical_s))
}

/// First 8 hex chars of the sha256 of a workspace root's canonical path.
///
/// Deterministic per root: the same root always hashes the same across
/// restarts, and two roots that share a basename but differ in their parent
/// hash differently. This is the collision-breaking suffix shared by the
/// metadata key (above) and the public mount prefix
/// ([`allocate_workspace_prefix`](../../chan_library/fn.allocate_workspace_prefix.html),
/// chan-library), so the keyed pathspec `/{basename-slug}-{8hex}` is unique
/// even across two same-basename workspaces.
pub fn canonical_root_hash8(workspace_root: &Path) -> String {
    canonical_path_hash8(&canonicalize_normalized(workspace_root))
}

/// [`canonical_root_hash8`] of a path that is already canonical, such as a
/// registry row's stored root, without touching the filesystem.
pub fn canonical_path_hash8(canonical: &Path) -> String {
    canonical_hash8(
        &strip_verbatim_prefix(canonical)
            .as_os_str()
            .to_string_lossy(),
    )
}

/// Canonicalize `workspace_root`, stripping any Windows `\\?\` verbatim
/// (extended-length) prefix so a path keys and compares identically whether a
/// process resolved it with or without the prefix. The CLI and the serving
/// devserver must agree on this, or a workspace's lock record keys under one
/// form and `chan ps` looks it up under the other and reads no PID.
/// `dunce::canonicalize` avoids emitting the prefix for legacy-length paths;
/// [`strip_verbatim_prefix`] then guarantees it is gone (long paths, or the
/// fallback when the FS can't canonicalize) and makes the normalization
/// testable off-Windows. Falls back to the (stripped) input when the root is
/// missing or asleep.
pub fn canonicalize_normalized(workspace_root: &Path) -> PathBuf {
    #[cfg(any(test, feature = "test-hooks"))]
    root_stall::stall_point(workspace_root);
    match dunce::canonicalize(workspace_root) {
        Ok(canonical) => strip_verbatim_prefix(&canonical),
        Err(_) => strip_verbatim_prefix(workspace_root),
    }
}

/// Test seam: hold every canonicalization of one root, and of any path under
/// it, every health revalidation of a workspace at that root, and its open-time
/// recovery worker before it claims a pass, until the test releases it, the
/// way a stalled network mount holds the syscall.
///
/// Compiled for this crate's tests and for downstream test builds that enable
/// `test-hooks`: chan-server's tests link chan-workspace as a normal
/// dependency, so `cfg(test)` alone would not reach them. A test can hold one
/// named [`Step`] of an operation and let the rest through. The code that runs
/// a step opens it on the thread that makes the step's calls, so a step is
/// known in every build profile and on every platform: a release build strips
/// the symbol names a backtrace would offer, and inlining removes frames. Each
/// held call records the steps open on it and the path it asked, so a test
/// that finds an operation stuck can name the call that waited on the stalled
/// root. Stalls are keyed by root, so tests that stall their own temporary
/// roots do not interfere.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod root_stall {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::fmt;
    use std::marker::PhantomData;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
    use std::time::{Duration, Instant};

    /// One named step of an operation on a root, such as an open's lookup of
    /// its root. The code that runs the step opens it with [`Step::open`], and
    /// a test holds its calls with [`stall_matching`]. A step's constant is
    /// defined beside the line that opens it and under the same `cfg`, so a
    /// test cannot name a step that no code of its build opens.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Step(&'static str);

    impl Step {
        /// A step named `name`.
        pub const fn new(name: &'static str) -> Self {
            Self(name)
        }

        /// The name a held call's record gives this step.
        pub fn name(self) -> &'static str {
            self.0
        }

        /// Open this step on the calling thread until the returned guard
        /// drops. A step is open only on the thread that opened it, so it is
        /// opened in synchronous code where the step's filesystem calls run:
        /// inside a closure that moves to another thread, not around it. The
        /// guard is not `Send`, so a spawned future cannot hold it across an
        /// await.
        #[must_use = "a step is open only while its guard lives"]
        pub fn open(self) -> OpenStep {
            OPEN_STEPS.with(|open| open.borrow_mut().push(self));
            OpenStep {
                step: self,
                _thread: PhantomData,
            }
        }
    }

    impl fmt::Display for Step {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    /// A step open on this thread. Dropping it closes the step, also when the
    /// step's function unwinds.
    pub struct OpenStep {
        step: Step,
        _thread: PhantomData<*const ()>,
    }

    impl Drop for OpenStep {
        fn drop(&mut self) {
            let closed = OPEN_STEPS.with(|open| open.borrow_mut().pop());
            if closed != Some(self.step) && !std::thread::panicking() {
                panic!("step {} closed while {closed:?} was open", self.step);
            }
        }
    }

    thread_local! {
        /// The steps open on this thread, outermost first.
        static OPEN_STEPS: RefCell<Vec<Step>> = const { RefCell::new(Vec::new()) };
    }

    /// [`Library::open_workspace`](crate::Library::open_workspace).
    pub const OPEN_WORKSPACE: Step = Step::new("Library::open_workspace");
    /// [`Library::register_workspace_with_name`](crate::Library::register_workspace_with_name),
    /// which every registration runs.
    pub const REGISTER_WORKSPACE: Step = Step::new("Library::register_workspace_with_name");
    /// [`Library::unregister_workspace`](crate::Library::unregister_workspace)
    /// and [`Library::unregister_workspace_row`](crate::Library::unregister_workspace_row),
    /// which every unregister runs.
    pub const UNREGISTER_WORKSPACE: Step = Step::new("Library::unregister_workspace");
    /// [`Workspace::revalidate_root`](crate::Workspace::revalidate_root).
    pub const REVALIDATE_ROOT: Step = Step::new("Workspace::revalidate_root");
    /// [`Library::open_workspace`](crate::Library::open_workspace) once it
    /// holds its workspace's writer lock, before that workspace is live.
    /// Held only by a stall that names it.
    pub const OPEN_HOLDS_LOCK: Step = Step::new("Library::open_workspace holds the writer lock");
    /// [`Library::register_workspace_with_name`](crate::Library::register_workspace_with_name)
    /// once it holds the row it is about to drop as a second row for its
    /// directory, before that row's state is wiped. Held only by a stall
    /// that names it.
    pub const REGISTER_HOLDS_DROPPED_ROW: Step =
        Step::new("Library::register_workspace_with_name holds the row it drops");

    #[derive(Default)]
    struct Gate {
        state: Mutex<GateState>,
        changed: Condvar,
    }

    #[derive(Default)]
    struct GateState {
        released: bool,
        /// Calls still to let through before the stall starts holding.
        passes: usize,
        /// Only calls made while one of these steps is open are held; empty
        /// holds every call.
        only: Vec<Step>,
        /// Calls let through so far.
        passed: usize,
        /// Bumped by [`RootStall::release_held`], which lets go the calls
        /// held before it and keeps holding the ones after.
        epoch: u64,
        entered: Vec<String>,
        /// Registry lookups that gave up waiting for this root to answer:
        /// each one's id and how long it waited.
        lookup_waits: Vec<(u64, Duration)>,
    }

    static STALLS: OnceLock<Mutex<HashMap<PathBuf, Arc<Gate>>>> = OnceLock::new();

    fn stalls() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Arc<Gate>>> {
        STALLS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A stalled root. Dropping it releases every call it holds.
    pub struct RootStall {
        roots: Vec<PathBuf>,
        gate: Arc<Gate>,
    }

    /// Stall every canonicalization of `root` and of the paths under it, by
    /// the spelling given or by its canonical one, and every health
    /// revalidation of a workspace rooted there and its open-time recovery
    /// worker before it claims a pass, until the returned guard drops.
    /// Panics when `root` is already stalled.
    pub fn stall(root: impl Into<PathBuf>) -> RootStall {
        stall_after(root, 0)
    }

    /// [`stall`] that lets the first `passes` calls through, the way a root
    /// answers a request's first lookup and then stops answering. Held calls
    /// are what [`RootStall::entered`] reports.
    pub fn stall_after(root: impl Into<PathBuf>, passes: usize) -> RootStall {
        install(root.into(), passes, Vec::new())
    }

    /// [`stall`] that holds only the calls made while one of `steps` is open
    /// on the calling thread, and lets every other call through, so a test
    /// can hold one step of an operation on the root and not the rest.
    /// Panics when `steps` is empty: [`stall`] holds every call.
    pub fn stall_matching(root: impl Into<PathBuf>, steps: &[Step]) -> RootStall {
        assert!(
            !steps.is_empty(),
            "stall_matching needs at least one step; stall holds every call"
        );
        install(root.into(), 0, steps.to_vec())
    }

    /// [`stall_matching`] that lets through the first `passes` of the calls
    /// it would hold, so a test can hold a later call of a step: an open's
    /// first call on its root is its lookup, and its second follows its
    /// read of the registry row.
    pub fn stall_matching_after(
        root: impl Into<PathBuf>,
        steps: &[Step],
        passes: usize,
    ) -> RootStall {
        assert!(
            !steps.is_empty(),
            "stall_matching_after needs at least one step; stall_after holds every call"
        );
        install(root.into(), passes, steps.to_vec())
    }

    fn install(root: PathBuf, passes: usize, only: Vec<Step>) -> RootStall {
        let mut roots = vec![root.clone()];
        if let Ok(canonical) = dunce::canonicalize(&root) {
            if canonical != root {
                roots.push(canonical);
            }
        }
        let gate = Arc::new(Gate::default());
        {
            let mut state = gate.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.passes = passes;
            state.only = only;
        }
        let mut map = stalls();
        for spelling in &roots {
            let previous = map.insert(spelling.clone(), Arc::clone(&gate));
            assert!(
                previous.is_none(),
                "{} is already stalled",
                spelling.display()
            );
        }
        drop(map);
        RootStall { roots, gate }
    }

    impl RootStall {
        /// Wait up to `timeout` for a call to reach the stall; true when one
        /// has.
        pub fn wait_entered(&self, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while state.entered.is_empty() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                state = self
                    .gate
                    .changed
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            true
        }

        /// Let go every call held so far and keep holding later ones.
        pub fn release_held(&self) {
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.epoch += 1;
            self.gate.changed.notify_all();
        }

        /// Wait up to `timeout` until `count` calls under the root have been
        /// let through; true when they have.
        pub fn wait_passed(&self, count: usize, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while state.passed < count {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                state = self
                    .gate
                    .changed
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            true
        }

        /// How many calls under the root have been let through.
        pub fn passed(&self) -> usize {
            self.gate
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .passed
        }

        /// The record of every call that has reached the stall: the steps
        /// open on it, innermost first and joined by ` <- `, then ` @ ` and
        /// the path it asked.
        pub fn entered(&self) -> Vec<String> {
            self.gate
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entered
                .clone()
        }

        /// The registry lookups that gave up on the root, in the order they
        /// did: each one's id, shared by every stall that lookup gave up on,
        /// and how long it waited, from the moment before its waits to its
        /// return. A lookup joins a probe already in flight rather than
        /// starting its own, so [`RootStall::entered`] counts the probes and
        /// this the waits; the time is what the lookup waited, read off the
        /// clock, not its budget.
        pub fn lookup_waits(&self) -> Vec<(u64, Duration)> {
            self.gate
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .lookup_waits
                .clone()
        }

        /// Run `operation` on a thread of its own and return its output;
        /// panic naming `what` and the calls this stall holds when it has
        /// not finished within `bound`.
        pub fn finishes_beside<T: Send + 'static>(
            &self,
            what: &str,
            bound: Duration,
            operation: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let (done, finished) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = done.send(operation());
            });
            finished.recv_timeout(bound).unwrap_or_else(|_| {
                panic!(
                    "{what} did not finish while another root hung; calls held on the hung root: {:#?}",
                    self.entered()
                )
            })
        }
    }

    impl Drop for RootStall {
        fn drop(&mut self) {
            let mut map = stalls();
            for spelling in &self.roots {
                map.remove(spelling);
            }
            drop(map);
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.released = true;
            self.gate.changed.notify_all();
        }
    }

    /// Hold the calling thread while `path` is under a stalled root.
    pub(crate) fn stall_point(path: &Path) {
        let Some(map) = STALLS.get() else {
            return;
        };
        let gate = map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(root, _)| path.starts_with(root))
            .map(|(_, gate)| Arc::clone(gate));
        let Some(gate) = gate else {
            return;
        };
        let open = OPEN_STEPS.with(|open| open.borrow().clone());
        let mut state = gate.state.lock().unwrap_or_else(PoisonError::into_inner);
        let holds = state.only.is_empty() || state.only.iter().any(|step| open.contains(step));
        if !holds || state.passes > 0 {
            if holds {
                state.passes -= 1;
            }
            state.passed += 1;
            gate.changed.notify_all();
            return;
        }
        state.entered.push(record(&open, path));
        let epoch = state.epoch;
        gate.changed.notify_all();
        while !state.released && state.epoch == epoch {
            state = gate
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// A stall point of `step` alone, at a place that asks no filesystem:
    /// hold the calling thread while `path` is under a root whose stall
    /// names `step`. To every other stall it is no call at all, neither
    /// held nor counted, so adding one changes no count an existing test
    /// reads.
    pub(crate) fn step_point(step: Step, path: &Path) {
        let Some(map) = STALLS.get() else {
            return;
        };
        let named = map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(root, _)| path.starts_with(root))
            .is_some_and(|(_, gate)| {
                gate.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .only
                    .contains(&step)
            });
        if named {
            let _open = step.open();
            stall_point(path);
        }
    }

    /// Record one registry lookup that gave up on the roots in `unanswered`
    /// after waiting `waited`: once against each stall that holds one of
    /// them, under one id, so a test can tell one lookup that met several
    /// stalled roots from several lookups.
    pub(crate) fn lookup_gave_up<'a>(
        unanswered: impl IntoIterator<Item = &'a Path>,
        waited: Duration,
    ) {
        static NEXT_LOOKUP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let Some(map) = STALLS.get() else {
            return;
        };
        let mut gates: Vec<Arc<Gate>> = Vec::new();
        {
            let map = map.lock().unwrap_or_else(PoisonError::into_inner);
            for root in unanswered {
                let held = map
                    .iter()
                    .find(|(stalled, _)| root.starts_with(stalled))
                    .map(|(_, gate)| gate);
                if let Some(gate) = held {
                    if !gates.iter().any(|seen| Arc::ptr_eq(seen, gate)) {
                        gates.push(Arc::clone(gate));
                    }
                }
            }
        }
        if gates.is_empty() {
            return;
        }
        let lookup = NEXT_LOOKUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for gate in gates {
            gate.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .lookup_waits
                .push((lookup, waited));
        }
    }

    /// A held call's record: the steps open on it, innermost first, and the
    /// path it asked.
    fn record(open: &[Step], path: &Path) -> String {
        if open.is_empty() {
            return format!("(no step) @ {}", path.display());
        }
        let steps: Vec<&str> = open.iter().rev().map(|step| step.name()).collect();
        format!("{} @ {}", steps.join(" <- "), path.display())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const OUTER: Step = Step::new("root_stall::tests::outer");
        const INNER: Step = Step::new("root_stall::tests::inner");
        const BOUND: Duration = Duration::from_secs(10);

        /// A step marks the calls of the thread that opened it and of no
        /// other: while one thread has the step open, a call under the root
        /// on another thread goes through, and the opening thread's call is
        /// held. So a closure that moves to another thread leaves its
        /// caller's steps behind.
        #[test]
        fn a_step_holds_calls_on_its_own_thread_only() {
            let root = tempfile::tempdir().expect("root");
            let stall = stall_matching(root.path(), &[OUTER]);
            let (opened, open) = std::sync::mpsc::channel();
            let (ask, asked) = std::sync::mpsc::channel::<()>();
            let inside = root.path().join("inside");
            let stepping = std::thread::spawn(move || {
                let _step = OUTER.open();
                opened.send(()).expect("test thread");
                asked.recv().expect("test thread");
                stall_point(&inside);
            });
            open.recv_timeout(BOUND).expect("the step never opened");
            let outside = root.path().join("outside");
            stall.finishes_beside("a call outside the step", BOUND, move || {
                stall_point(&outside)
            });
            assert_eq!(
                stall.passed(),
                1,
                "the call outside the step was not let through"
            );
            assert!(
                stall.entered().is_empty(),
                "a call outside the step was held: {:#?}",
                stall.entered()
            );
            ask.send(()).expect("stepping thread");
            assert!(
                stall.wait_entered(BOUND),
                "the call inside the step was not held"
            );
            drop(stall);
            stepping.join().expect("stepping thread");
        }

        /// A held call's record names the steps open on it, innermost first,
        /// and the path it asked; a step is held while an outer one is open.
        #[test]
        fn a_held_call_records_its_steps_innermost_first() {
            let root = tempfile::tempdir().expect("root");
            let stall = stall_matching(root.path(), &[INNER]);
            let path = root.path().join("asked");
            let asked = path.clone();
            let holding = std::thread::spawn(move || {
                let _outer = OUTER.open();
                let _inner = INNER.open();
                stall_point(&asked);
            });
            assert!(
                stall.wait_entered(BOUND),
                "the call inside both steps was not held"
            );
            assert_eq!(
                stall.entered(),
                vec![format!("{INNER} <- {OUTER} @ {}", path.display())]
            );
            drop(stall);
            holding.join().expect("holding thread");
        }

        /// A step closes when its function unwinds: a later call on the same
        /// thread is let through.
        #[test]
        fn a_step_closes_when_its_function_unwinds() {
            let root = tempfile::tempdir().expect("root");
            let stall = stall_matching(root.path(), &[OUTER]);
            let after = root.path().join("after");
            stall.finishes_beside("a call after its step unwound", BOUND, move || {
                let unwound = std::panic::catch_unwind(|| {
                    let _step = OUTER.open();
                    panic!("the step's function fails");
                });
                assert!(unwound.is_err(), "the step's function did not unwind");
                stall_point(&after);
            });
            assert_eq!(
                stall.passed(),
                1,
                "the call after the unwind was not let through"
            );
        }

        /// The guard of an open step is not `Send`, so a spawned future cannot
        /// hold a step open across an await. This stops compiling when the
        /// guard is `Send`: both impls below then apply and the call is
        /// ambiguous.
        #[test]
        fn an_open_step_is_not_send() {
            trait AmbiguousIfSend<A> {
                fn some_item() {}
            }
            impl<T: ?Sized> AmbiguousIfSend<()> for T {}
            impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}
            <OpenStep as AmbiguousIfSend<_>>::some_item();
        }

        /// A stall asked to hold no step refuses: holding every call is what
        /// `stall` does.
        #[test]
        #[should_panic(expected = "stall_matching needs at least one step")]
        fn stall_matching_refuses_no_steps() {
            let root = tempfile::tempdir().expect("root");
            let _stall = stall_matching(root.path(), &[]);
        }
    }
}

/// Strip a leading Windows `\\?\` verbatim prefix (`\\?\UNC\srv\share` ->
/// `\\srv\share`, `\\?\C:\x` -> `C:\x`) as a pure string operation, regardless
/// of build OS, so the normalization is deterministic and unit-testable
/// off-Windows. Any other path passes through unchanged.
pub fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let s = p.as_os_str().to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// Resolve `.` and `..` components lexically, without touching the
/// filesystem: a not-yet-existing path still normalizes, and a symlink keeps
/// the name the user typed (the filesystem is consulted only where a
/// canonical identity is wanted, see [`canonicalize_normalized`]). A `..`
/// that would climb above the accumulated path pops nothing more than the
/// root, so `/..` stays `/`. Prefix and root components pass through.
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// sha256 of an already-canonicalized path string → its first 8 hex chars.
/// Single-sourced so the metadata key and the mount prefix derive the suffix
/// identically.
fn canonical_hash8(canonical_s: &str) -> String {
    let mut h = Sha256::new();
    h.update(canonical_s.as_bytes());
    let hex = format!("{:x}", h.finalize());
    hex[..8].to_string()
}

fn metadata_slug(path: &str) -> String {
    path.chars()
        .map(|c| match c {
            '/' | '\\' => '-',
            c if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') => c,
            _ => '-',
        })
        .collect()
}

/// Per-workspace global paths. Computed once per Workspace open.
#[derive(Debug, Clone)]
pub struct WorkspacePaths {
    /// Metadata root for this workspace, `<chan-home>/workspaces/<metadata_key>/`.
    pub root: PathBuf,
    /// Per-workspace sessions directory. Opaque JSON; chan-workspace does
    /// not interpret. Apps put window/pane layout files here.
    pub sessions: PathBuf,
    /// Per-workspace directory of the editor's recovery records, one
    /// bounded JSON file per document or drawing with unsaved authority.
    /// An app-level surface: chan-server writes and reads inside through
    /// [`Workspace::editor_sessions`](crate::Workspace::editor_sessions),
    /// which creates the directory on first use.
    pub editor_sessions: PathBuf,
    /// Workspace drafts and their companion files, outside the user root.
    /// Created on the first draft.
    pub drafts: PathBuf,
    /// Flat trash for discarded workspace drafts. Created on first discard.
    pub drafts_trash: PathBuf,
    /// Where a workspace draft is built before it is published into
    /// `drafts`, and where a promoted draft's source is retired before it is
    /// removed. Created on first use.
    pub drafts_staging: PathBuf,
    /// Per-workspace search-index directory (tantivy segments + config).
    pub index: PathBuf,
    /// Per-workspace graph database (sqlite). Regenerable from the
    /// source-of-truth markdown, but a rebuild is more expensive
    /// than a search reindex.
    pub graph_db: PathBuf,
    /// Per-workspace directory carrying graph-related sidecar state:
    /// the `rebuild.inprogress` marker (written before a graph
    /// rebuild starts, removed after the search index commits;
    /// presence on `Workspace::open` flags the workspace as needing a full
    /// reindex) and the persisted `rename_log.json`. Sibling of
    /// `graph_db` (same parent), so wiping this directory reclaims
    /// both the DB and the sidecars in one step.
    pub graph_dir: PathBuf,
    /// Per-workspace lock dir. Holds the index-writer lockfile that
    /// prevents two processes from writing the same workspace's index.
    pub lock: PathBuf,
    /// Per-workspace tokens dir. App-level surface (chan-server stores
    /// its bearer token here, mode 0600). chan-workspace only allocates
    /// the directory; it does not read or write inside.
    pub tokens: PathBuf,
    /// Per-workspace trash dir. Holds soft-deleted files / dirs as
    /// `<id>/{meta.json, payload[/]}`. Lazily GC'd on Workspace::open
    /// and on every trash_* call.
    pub trash: PathBuf,
    /// Per-workspace code/SLOC report. JSONL serialized by
    /// `chan-report`, persisted atomically by chan-workspace's
    /// ReportState writer thread. The report is regenerable from a
    /// full rescan if missing or corrupt.
    pub report: PathBuf,
}

/// Resolve the per-workspace paths for a metadata key under the process-wide
/// chan home. The key is the workspace's `KnownWorkspace.metadata_key`,
/// assigned at registration time and preserved across `Library::move_workspace`.
/// Callers that hold a `&Path` should look the key up through
/// `Library::workspace_paths_for` so an explicitly located Library uses its
/// own home and the registry remains the source of truth after moves.
pub fn workspace_paths_for_metadata_key(metadata_key: &str) -> WorkspacePaths {
    workspace_paths_for_metadata_key_in(&config_dir(), metadata_key)
}

/// A workspace metadata directory's editor recovery store.
const EDITOR_SESSIONS: &str = "editor-sessions";
/// A workspace metadata directory's drafts.
const DRAFTS: &str = "Drafts";

/// The drafts directory beside the editor recovery store `editor_sessions`,
/// in the same workspace metadata directory.
pub(crate) fn drafts_beside(editor_sessions: &Path) -> PathBuf {
    editor_sessions
        .parent()
        .unwrap_or(editor_sessions)
        .join(DRAFTS)
}

pub(crate) fn workspace_paths_for_metadata_key_in(
    chan_home: &Path,
    metadata_key: &str,
) -> WorkspacePaths {
    let root = chan_home.join("workspaces").join(metadata_key);
    let graph_dir = root.join("graph");
    WorkspacePaths {
        root: root.clone(),
        sessions: root.join("sessions"),
        editor_sessions: root.join(EDITOR_SESSIONS),
        drafts: root.join(DRAFTS),
        drafts_trash: root.join("drafts-trash"),
        drafts_staging: root.join("drafts-staging"),
        index: root.join("index"),
        graph_db: graph_dir.join("graph.sqlite"),
        graph_dir,
        lock: root.join("locks"),
        tokens: root.join("tokens"),
        trash: root.join("trash"),
        report: root.join("report").join("report.jsonl"),
    }
}

/// Create the standard per-workspace metadata directory skeleton under the
/// process-wide chan home. Library operations use their captured home instead.
pub fn ensure_workspace_metadata_dirs(metadata_key: &str) -> std::io::Result<WorkspacePaths> {
    ensure_workspace_metadata_dirs_in(&config_dir(), metadata_key)
}

pub(crate) fn ensure_workspace_metadata_dirs_in(
    chan_home: &Path,
    metadata_key: &str,
) -> std::io::Result<WorkspacePaths> {
    let paths = workspace_paths_for_metadata_key_in(chan_home, metadata_key);
    std::fs::create_dir_all(&paths.sessions)?;
    std::fs::create_dir_all(&paths.trash)?;
    std::fs::create_dir_all(paths.report.parent().expect("report has parent"))?;
    std::fs::create_dir_all(&paths.lock)?;
    std::fs::create_dir_all(&paths.graph_dir)?;
    std::fs::create_dir_all(&paths.index)?;
    std::fs::create_dir_all(&paths.tokens)?;
    Ok(paths)
}

/// Per-workspace metadata parent directories. Used by the orphan-sweep
/// path to walk metadata roots and reconcile against the registry's
/// metadata-key set. Returns absolute paths; it may not exist on a
/// fresh install, callers must handle that.
pub fn workspace_subsystem_dirs() -> Vec<PathBuf> {
    workspace_subsystem_dirs_in(&config_dir())
}

pub(crate) fn workspace_subsystem_dirs_in(chan_home: &Path) -> Vec<PathBuf> {
    vec![chan_home.join("workspaces")]
}

/// One cloud-storage provider's root the first-launch picker can
/// suggest as a chan workspace location. The `suggested_root` is the
/// concrete directory chan would land its workspace in (provider root
/// joined with "Chan" by convention so iOS / Android Files-app
/// users see a recognizable directory name across devices).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedCloud {
    /// User-facing label for the picker (e.g. "iCloud Drive",
    /// "Google Drive (alex@example.com)", "Dropbox").
    pub provider: String,
    /// Absolute path to the provider's mount point on this OS.
    pub provider_root: PathBuf,
    /// Recommended workspace location: provider_root joined with
    /// "Chan". Not created here; the picker decides whether to
    /// auto-init or prompt.
    pub suggested_root: PathBuf,
}

/// Probe the OS for known cloud-storage mount points and return
/// the ones that exist. Used by the first-launch workspace picker so
/// users on iCloud / Google Drive / Dropbox can land their workspace
/// somewhere syncing across devices instead of a local-only directory.
///
/// Per-OS coverage:
///
///   - macOS: iCloud Drive
///     (`~/Library/Mobile Documents/com~apple~CloudDocs`),
///     Google Drive
///     (`~/Library/CloudStorage/GoogleDrive-*/My Drive`, one
///     entry per signed-in account), Dropbox (`~/Dropbox`).
///   - Windows: iCloud Drive (`%USERPROFILE%\iCloudDrive`),
///     Google Drive (`G:\My Drive`, the default mapped workspace),
///     Dropbox (`%USERPROFILE%\Dropbox`).
///   - Linux: Dropbox (`~/Dropbox`); iCloud isn't available and
///     Google Drive on Linux ships through third-party tools
///     (Insync, rclone) with user-chosen paths chan can't predict.
///
/// Empty list = no cloud workspaces detected; the picker falls back to
/// prompting for an explicit local directory.
pub fn detected_cloud_drives() -> Vec<DetectedCloud> {
    let mut out = Vec::new();
    let Some(home) = dirs::home_dir() else {
        return out;
    };

    #[cfg(target_os = "macos")]
    {
        let icloud = home
            .join("Library")
            .join("Mobile Documents")
            .join("com~apple~CloudDocs");
        if icloud.is_dir() {
            out.push(DetectedCloud {
                provider: "iCloud Drive".into(),
                suggested_root: icloud.join("Chan"),
                provider_root: icloud,
            });
        }
        // Google Drive for Desktop mounts each signed-in account
        // under ~/Library/CloudStorage/GoogleDrive-<email>/My Drive.
        // Multiple accounts -> multiple picker entries.
        let cloud_storage = home.join("Library").join("CloudStorage");
        if let Ok(rd) = std::fs::read_dir(&cloud_storage) {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if let Some(rest) = name.strip_prefix("GoogleDrive-") {
                    let my_drive = entry.path().join("My Drive");
                    if my_drive.is_dir() {
                        out.push(DetectedCloud {
                            provider: format!("Google Drive ({rest})"),
                            suggested_root: my_drive.join("Chan"),
                            provider_root: my_drive,
                        });
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let icloud = home.join("iCloudDrive");
        if icloud.is_dir() {
            out.push(DetectedCloud {
                provider: "iCloud Drive".into(),
                suggested_root: icloud.join("Chan"),
                provider_root: icloud,
            });
        }
        // Default G:\ mapping for Google Drive for Desktop.
        let g_my_drive = PathBuf::from("G:\\My Drive");
        if g_my_drive.is_dir() {
            out.push(DetectedCloud {
                provider: "Google Drive".into(),
                suggested_root: g_my_drive.join("Chan"),
                provider_root: g_my_drive,
            });
        }
    }

    let dropbox = home.join("Dropbox");
    if dropbox.is_dir() {
        out.push(DetectedCloud {
            provider: "Dropbox".into(),
            suggested_root: dropbox.join("Chan"),
            provider_root: dropbox,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn lexical_normalize_resolves_dots_without_the_filesystem() {
        use super::lexical_normalize;
        use std::path::{Path, PathBuf};
        assert_eq!(
            lexical_normalize(Path::new("/a/./b/../c/.")),
            PathBuf::from("/a/c")
        );
        assert_eq!(lexical_normalize(Path::new("/a/b/..")), PathBuf::from("/a"));
        assert_eq!(lexical_normalize(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(
            lexical_normalize(Path::new("/a/nope/.")),
            PathBuf::from("/a/nope")
        );
        assert_eq!(lexical_normalize(Path::new("a/../b")), PathBuf::from("b"));
        assert_eq!(
            lexical_normalize(Path::new("/plain")),
            PathBuf::from("/plain")
        );
    }

    use super::*;

    #[cfg(windows)]
    fn test_home() -> PathBuf {
        PathBuf::from(r"C:\Users\chan-test")
    }

    #[cfg(not(windows))]
    fn test_home() -> PathBuf {
        PathBuf::from("/home/chan-test")
    }

    #[cfg(windows)]
    fn test_override_dir() -> PathBuf {
        PathBuf::from(r"C:\Temp\chan-home-test")
    }

    #[cfg(not(windows))]
    fn test_override_dir() -> PathBuf {
        PathBuf::from("/tmp/chan-home-test")
    }

    #[test]
    fn global_config_path_ends_in_config_toml() {
        let p = global_config_path();
        assert_eq!(p.file_name().and_then(|s| s.to_str()), Some("config.toml"));
    }

    #[test]
    fn config_dir_honors_chan_home_override() {
        let home = test_home();
        let expected_override = test_override_dir();
        let override_dir =
            chan_home_override_from(Some(expected_override.clone().into_os_string()));
        assert_eq!(
            config_dir_with_sources(override_dir, None, Some(home.clone())),
            expected_override
        );

        // Empty is treated as unset: the absolute home-based default, not cwd.
        let empty_override = chan_home_override_from(Some("".into()));
        let default = config_dir_with_sources(empty_override, None, Some(home.clone()));
        assert!(
            default.is_absolute(),
            "default chan home is absolute: {default:?}"
        );
        assert_eq!(default, home.join(".chan"));
    }

    #[test]
    fn chan_home_override_precedes_android_app_data_dir() {
        let override_dir = test_override_dir();
        let result = config_dir_from(
            Some(override_dir.clone()),
            Some(test_home().join("files")),
            Some(test_home()),
            || panic!("fallback must not run"),
        );
        assert_eq!(result, override_dir);
    }

    #[test]
    fn android_app_data_dir_precedes_os_home_and_fallback() {
        let files_dir = test_home().join("files");
        let result = config_dir_from(None, Some(files_dir.clone()), Some(test_home()), || {
            panic!("fallback must not run")
        });
        assert_eq!(result, files_dir.join(".chan"));
    }

    #[test]
    fn unset_android_app_data_dir_preserves_os_home_and_fallback() {
        let home = test_home();
        assert_eq!(
            config_dir_from(None, None, Some(home.clone()), || {
                panic!("fallback must not run")
            }),
            home.join(".chan")
        );
        let fallback = test_override_dir();
        assert_eq!(
            config_dir_from(None, None, None, || fallback.clone()),
            fallback
        );
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }

    #[cfg(unix)]
    fn uid() -> u32 {
        rustix::process::getuid().as_raw()
    }

    /// A private `var_tmp` and temp dir per test, so no test touches the
    /// host's real `/var/tmp`.
    #[cfg(unix)]
    struct FallbackFixture {
        _tmp: tempfile::TempDir,
        var_tmp: PathBuf,
        temp: PathBuf,
        cwd: PathBuf,
    }

    #[cfg(unix)]
    fn fallback_fixture() -> FallbackFixture {
        let tmp = tempfile::tempdir().unwrap();
        let var_tmp = tmp.path().join("var-tmp");
        let temp = tmp.path().join("temp");
        let cwd = tmp.path().join("cwd");
        for dir in [&var_tmp, &temp, &cwd] {
            std::fs::create_dir(dir).unwrap();
        }
        FallbackFixture {
            _tmp: tmp,
            var_tmp,
            temp,
            cwd,
        }
    }

    #[cfg(unix)]
    fn fresh_under(home: &FallbackHome, parent: &Path, uid: u32) -> bool {
        home.path.parent() == Some(parent)
            && home
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&format!("chan-{uid}-")))
            && home.path.is_dir()
            && mode_of(&home.path) == 0o700
    }

    #[cfg(unix)]
    #[test]
    fn the_fallback_home_is_created_private() {
        let fx = fallback_fixture();

        let home = unix_fallback_home(&fx.var_tmp, &fx.temp, Some(&fx.cwd), uid());

        assert_eq!(home.path, fx.var_tmp.join(format!("chan-{}", uid())));
        assert!(home.path.is_dir(), "the fallback home exists");
        assert_eq!(mode_of(&home.path), 0o700);
        assert!(home.refused.is_empty(), "{:?}", home.refused);
    }

    #[cfg(unix)]
    #[test]
    fn an_own_fallback_home_with_an_open_mode_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fallback_fixture();
        let predictable = fx.var_tmp.join(format!("chan-{}", uid()));
        std::fs::create_dir(&predictable).unwrap();
        std::fs::set_permissions(&predictable, std::fs::Permissions::from_mode(0o755)).unwrap();

        let home = unix_fallback_home(&fx.var_tmp, &fx.temp, Some(&fx.cwd), uid());

        assert_eq!(home.path, predictable);
        assert_eq!(mode_of(&predictable), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_fallback_home_is_refused_for_a_fresh_one() {
        let fx = fallback_fixture();
        let elsewhere = fx.cwd.join("attacker-owned");
        std::fs::create_dir(&elsewhere).unwrap();
        let predictable = fx.var_tmp.join(format!("chan-{}", uid()));
        std::os::unix::fs::symlink(&elsewhere, &predictable).unwrap();

        let home = unix_fallback_home(&fx.var_tmp, &fx.temp, Some(&fx.cwd), uid());

        assert!(
            fresh_under(&home, &fx.var_tmp, uid()),
            "a symlink is refused for a fresh private directory: {home:?}"
        );
        assert!(
            home.refused.iter().any(|why| why.contains("symlink")),
            "{:?}",
            home.refused
        );
        assert!(
            std::fs::read_dir(&elsewhere).unwrap().next().is_none(),
            "nothing is written through the symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fallback_home_owned_by_another_uid_is_refused_for_a_fresh_one() {
        let fx = fallback_fixture();
        // The fake uid is the check under test: the directory this process
        // creates is owned by its real uid, which is "another user" to it.
        let fake_uid = uid().wrapping_add(4242);
        let predictable = fx.var_tmp.join(format!("chan-{fake_uid}"));
        std::fs::create_dir(&predictable).unwrap();

        let home = unix_fallback_home(&fx.var_tmp, &fx.temp, Some(&fx.cwd), fake_uid);

        assert!(fresh_under(&home, &fx.var_tmp, fake_uid), "{home:?}");
        assert!(
            home.refused
                .iter()
                .any(|why| why.contains(&format!("owned by uid {}", uid()))),
            "{:?}",
            home.refused
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fallback_home_that_is_a_file_is_refused_for_a_fresh_one() {
        let fx = fallback_fixture();
        let predictable = fx.var_tmp.join(format!("chan-{}", uid()));
        std::fs::write(&predictable, "not a directory").unwrap();

        let home = unix_fallback_home(&fx.var_tmp, &fx.temp, Some(&fx.cwd), uid());

        assert!(fresh_under(&home, &fx.var_tmp, uid()), "{home:?}");
        assert!(
            home.refused
                .iter()
                .any(|why| why.contains("not a directory")),
            "{:?}",
            home.refused
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unusable_var_tmp_falls_back_to_the_temp_dir() {
        let fx = fallback_fixture();
        let missing = fx.var_tmp.join("missing");

        let home = unix_fallback_home(&missing, &fx.temp, Some(&fx.cwd), uid());

        assert!(fresh_under(&home, &fx.temp, uid()), "{home:?}");
        assert_eq!(home.refused.len(), 2, "{:?}", home.refused);
    }

    #[cfg(unix)]
    #[test]
    fn with_no_usable_temp_location_the_working_directory_is_the_last_resort() {
        let fx = fallback_fixture();
        let missing = fx.var_tmp.join("missing");

        let home = unix_fallback_home(&missing, &missing, Some(&fx.cwd), uid());

        assert_eq!(home.path, fx.cwd.join(".chan"));
        assert!(home.path.is_absolute());
        assert!(!home.refused.is_empty());
        assert!(home.path.is_dir(), "the last resort is created");
        assert_eq!(mode_of(&home.path), 0o700, "the last resort is private");
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_working_directory_is_logged_as_a_relative_last_resort() {
        let fx = fallback_fixture();
        let missing = fx.var_tmp.join("missing");

        let home = unix_fallback_home(&missing, &missing, None, uid());

        assert_eq!(home.path, PathBuf::from(".chan"));
        assert!(
            home.caveats
                .iter()
                .any(|why| why.contains("working directory could not be read")),
            "a relative last resort must be logged as one: {home:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn config_dir_without_os_home_uses_named_absolute_fallback() {
        let fx = fallback_fixture();
        let fallback = config_dir_from(None, None, None, || {
            unix_fallback_home(&fx.var_tmp, &fx.temp, Some(&fx.cwd), uid()).path
        });
        assert!(
            fallback.is_absolute(),
            "fallback must be absolute: {fallback:?}"
        );
        assert_eq!(fallback, fx.var_tmp.join(format!("chan-{}", uid())));
    }

    #[test]
    fn default_config_dir_uses_home_and_absolute_fallback() {
        let home = test_home();
        let fallback = test_override_dir();
        let resolved = [
            default_config_dir(Some(home.clone()), || fallback.clone()),
            default_config_dir(None, || fallback.clone()),
        ];
        assert_eq!(resolved, [home.join(".chan"), fallback]);
        assert!(resolved.iter().all(|path| path.is_absolute()));
        assert_eq!(
            default_config_dir(Some(home.clone()), || panic!("home must bypass fallback")),
            home.join(".chan"),
        );
    }

    #[test]
    fn local_bin_dir_honors_chan_home() {
        // Set: CHAN_HOME/.local/bin -- an isolated smoke instance's shims.
        assert_eq!(
            local_bin_dir_with_sources(Some(test_override_dir()), Some(test_home()),),
            Some(test_override_dir().join(".local").join("bin"))
        );

        // Unset: $HOME/.local/bin -- the standard user bin dir, NOT under `.chan`
        // (deliberately different from config_dir's `~/.chan` fallback).
        let home = test_home();
        let unset =
            local_bin_dir_with_sources(None, Some(home.clone())).expect("injected home resolves");
        assert_eq!(unset, home.join(".local").join("bin"));
        assert!(!unset.to_string_lossy().contains("/.chan"));
    }

    #[test]
    fn metadata_key_is_stable_and_path_slugged() {
        let tmp = tempfile::TempDir::new().unwrap();
        let k1 = metadata_key_for_root(tmp.path());
        let k2 = metadata_key_for_root(tmp.path());
        assert_eq!(k1, k2);
        assert!(k1.contains('-'));
        let suffix = k1.rsplit_once('-').unwrap().1;
        assert_eq!(suffix.len(), 8);
        assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn metadata_key_keeps_example_readable_prefix() {
        let p = PathBuf::from("/home/hacker/dev/github.com/fiorix/chan");
        let key = metadata_key_for_root(&p);
        assert!(key.starts_with("-home-hacker-dev-github.com-fiorix-chan-"));
        assert_eq!(key.rsplit_once('-').unwrap().1.len(), 8);
    }

    #[test]
    fn strip_verbatim_prefix_removes_windows_extended_length_prefix() {
        // The disk-designator and UNC verbatim prefixes are stripped; a plain
        // path is unchanged. A pure string op, so it runs the same on every OS.
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Users\me\proj")),
            PathBuf::from(r"C:\Users\me\proj")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\proj")),
            PathBuf::from(r"\\server\share\proj")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\Users\me\proj")),
            PathBuf::from(r"C:\Users\me\proj")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new("/home/me/proj")),
            PathBuf::from("/home/me/proj")
        );
    }

    #[test]
    fn metadata_key_identical_across_verbatim_prefix() {
        // The CLI and the serving devserver must derive the SAME metadata key
        // (hence the same lock-record key) whether a process resolved the root
        // with or without the Windows `\\?\` prefix; otherwise `chan ps` keys
        // under one form and reads no PID under the other. Neither input is a
        // real path on the test host, so both take the normalized fallback and
        // must collapse to one key.
        let prefixed = Path::new(r"\\?\C:\Users\me\proj");
        let plain = Path::new(r"C:\Users\me\proj");
        assert_eq!(
            metadata_key_for_root(prefixed),
            metadata_key_for_root(plain)
        );
        assert_eq!(canonical_root_hash8(prefixed), canonical_root_hash8(plain));
    }

    #[test]
    fn workspace_paths_share_the_same_metadata_root() {
        let key = "-tmp-workspace-deadbeef";
        let p = workspace_paths_for_metadata_key(key);
        for path in [
            &p.sessions,
            &p.index,
            &p.lock,
            &p.tokens,
            &p.trash,
            &p.graph_dir,
        ] {
            assert!(path.starts_with(&p.root));
        }
        assert_eq!(p.root.file_name().and_then(|s| s.to_str()), Some(key));
    }

    #[test]
    fn workspace_subsystem_dirs_covers_each_sidecar_root() {
        let key = "-tmp-workspace-deadbeef";
        let p = workspace_paths_for_metadata_key(key);
        let dirs = workspace_subsystem_dirs();
        assert_eq!(dirs, vec![workspaces_dir()]);
        assert_eq!(p.root.parent(), Some(workspaces_dir().as_path()));
    }

    #[test]
    fn ensure_workspace_metadata_dirs_creates_expected_subdirs() {
        let key = format!("test-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap());
        let paths = ensure_workspace_metadata_dirs(&key).unwrap();
        for dir in [
            &paths.sessions,
            &paths.trash,
            paths.report.parent().unwrap(),
            &paths.lock,
            &paths.graph_dir,
            &paths.index,
            &paths.tokens,
        ] {
            assert!(dir.is_dir(), "metadata subdir missing: {dir:?}");
        }
        std::fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn detected_cloud_drives_returns_a_list() {
        // Smoke test: just exercises the probe paths. Result depends
        // on the test machine's actual cloud-drive setup so we only
        // assert structural invariants (each entry has a non-empty
        // provider and a suggested_root that ends in "Chan" sitting
        // directly under provider_root).
        let workspaces = detected_cloud_drives();
        for d in &workspaces {
            assert!(!d.provider.is_empty());
            assert_eq!(
                d.suggested_root.file_name().and_then(|s| s.to_str()),
                Some("Chan"),
                "suggested_root should end in Chan: {:?}",
                d.suggested_root,
            );
            assert_eq!(d.suggested_root.parent(), Some(d.provider_root.as_path()));
        }
    }
}
