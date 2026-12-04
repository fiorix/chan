//! First-run install of the `chan` and `cs` bin shims into `~/.local/bin`
//! (`$CHAN_HOME/.local/bin` when `CHAN_HOME` is set -- resolved via
//! `chan_workspace::paths::local_bin_dir`, so a smoke instance stays isolated),
//! so a chan-desktop install also gives you the `chan` / `cs` command line with
//! nothing extra to download, and on unix `chan-files` / `chan-edit`, which
//! open a path in a window, and `chan-term`, which opens a terminal window.
//! Every name resolves to the running chan-desktop binary; the `argv[0]`
//! dispatch (`chan_shell::invoked_as_chan` / `invoked_as_cs`,
//! `chan::invoked_as_opener`, `chan::term::invoked_as_term`) selects the CLI,
//! the control client or the terminal window before any GUI init.
//!
//! The shape of the shim depends on how chan-desktop was installed:
//!
//! - **macOS `.app`** and **Linux deb/rpm**: real symlinks to the installed
//!   binary (`current_exe()`). The path is stable across an in-place
//!   self-upgrade, and a symlink WE wrote is re-pointed on boot if the binary
//!   moved (e.g. the `.app` was dragged into /Applications).
//! - **Linux AppImage**: tiny wrapper scripts (`exec -a chan "$APPIMAGE" "$@"`),
//!   not symlinks. `std::env::current_exe()` inside an AppImage points into the
//!   ephemeral `/tmp/.mount_*` squashfs that vanishes on exit, and the `AppRun`
//!   shim can reset `argv[0]`; `exec -a <name> "$APPIMAGE"` pins both the stable
//!   path and the `argv[0]` the detection keys on. The wrapper also records the
//!   caller's working directory in `$CHAN_CALLER_PWD`: the AppImage's inner
//!   `AppRun` chdirs into the mounted `<AppDir>/usr` (and exports no `OWD`)
//!   before the binary runs, so without the record a relative CLI path
//!   (`chan serve .`, `cs upload .`) resolves inside the ephemeral mount.
//!   [`restore_caller_cwd`] undoes that chdir at boot, before any dispatch.
//! - **Nix store / dev build / `cargo run` / anything else**: no-op. Nix
//!   installs its output symlinks itself; unrecognized builds never pollute
//!   `~/.local/bin`.
//!
//! Posture: best-effort + idempotent + self-healing. A failure is logged, never
//! fatal. A shim WE wrote self-heals on the next launch when it goes stale (the
//! binary moved, the AppImage updated). A `chan` / `cs` the user installed
//! themselves is never clobbered. An AppImage install replaces a link only
//! when it resolves to our own wrapper in the same bin directory.

#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

/// The names we own. All point at the same chan-desktop binary; `argv[0]`
/// dispatch picks the behavior. The Linux desktop entries run `chan-files`,
/// `chan-edit` and `chan-term` by name, so an install the packages do not link
/// (an AppImage, a release deb or rpm) gets them here.
#[cfg(unix)]
const SHIM_NAMES: [&str; 5] = ["chan", "cs", "chan-files", "chan-edit", "chan-term"];

/// File stem of the chan-desktop binary. A symlink at `~/.local/bin/<name>`
/// whose target ends in this stem is recognized as OURS (so a moved/upgraded
/// install self-heals), while a user's own `cs -> chan` (stem "chan") is left
/// alone.
#[cfg(unix)]
const DESKTOP_BIN_STEM: &str = "chan-desktop";

/// Marker line written into a wrapper script so we only ever rewrite a wrapper
/// WE wrote.
#[cfg(unix)]
const WRAPPER_MARKER: &str = "# chan-desktop bin shim";

/// Ownership substring: any wrapper containing this was written by some version
/// of chan-desktop (the marker text has changed over time), so it is ours to
/// rewrite. A user's own script will not contain it.
#[cfg(unix)]
const WRAPPER_OWNS: &str = "# chan-desktop";

/// Environment variable the AppImage wrapper shims set to the caller's working
/// directory. The AppImage's inner `AppRun` chdirs into the mounted
/// `<AppDir>/usr` before exec'ing this binary and exports no `OWD`, so this
/// record is the only way back to the directory the user actually ran in.
#[cfg(unix)]
pub const CALLER_PWD_ENV: &str = "CHAN_CALLER_PWD";

/// The AppImage this process runs from, or `None` when not running from an
/// AppImage (macOS, `cargo run`, a deb/rpm install), including a deb's chan
/// started under another application's AppImage environment, whose
/// `$APPIMAGE` is not this process's ([`chan_server::own_appimage`]). Also
/// consumed by `linux_gui_stack` to gate the bundle-first loader fixups, and
/// by the New Window sibling and the shim install. Unix-only: the AppImage /
/// bundle-first loader concept does not exist on Windows.
#[cfg(unix)]
pub fn appimage_path() -> Option<PathBuf> {
    chan_server::own_appimage()
}

/// Undo the AppImage `AppRun` chdir: move back to the working directory the
/// wrapper shim recorded in `$CHAN_CALLER_PWD`, so a relative CLI path
/// resolves against the invoking shell's directory instead of the ephemeral
/// `/tmp/.mount_*` squashfs. Runs before any dispatch and consumes the
/// variable either way, so terminals spawned by the desktop never inherit a
/// stale caller directory. Best-effort, like the shim install itself: a
/// missing or unusable directory leaves the cwd alone. The pure decision is
/// [`caller_cwd_to_restore`].
#[cfg(unix)]
pub fn restore_caller_cwd() {
    let recorded = std::env::var_os(CALLER_PWD_ENV);
    std::env::remove_var(CALLER_PWD_ENV);
    if let Some(dir) = caller_cwd_to_restore(appimage_path(), recorded) {
        let _ = std::env::set_current_dir(dir);
    }
}

/// The directory [`restore_caller_cwd`] should move to, if any. Gated on the
/// AppImage env because only the AppImage `AppRun` moves the process; acting
/// on a leaked `$CHAN_CALLER_PWD` in any other install would chdir a process
/// nothing displaced. Relative values are refused: they could only resolve
/// against the very mount directory the record exists to escape.
#[cfg(unix)]
fn caller_cwd_to_restore(
    appimage: Option<PathBuf>,
    recorded: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    appimage?;
    let dir = PathBuf::from(recorded?);
    dir.is_absolute().then_some(dir)
}

/// How this chan-desktop was installed, which decides how the shims are made.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum InstallKind {
    /// Linux AppImage: write wrapper scripts re-execing this `$APPIMAGE`.
    AppImage(PathBuf),
    /// A stable on-disk binary we can symlink to directly -- a macOS `.app`
    /// bundle binary or a Linux deb/rpm `/usr/bin/chan-desktop`.
    Symlink(PathBuf),
    /// Dev build / unrecognized layout: do nothing.
    None,
}

/// Classify the install from the AppImage path and the (canonicalized) running
/// exe. Pure, so the precedence is unit-tested without the process env. The
/// `.app` and `/usr` checks are not `cfg`-gated because the two patterns are
/// mutually exclusive in practice (a Linux path never contains
/// `.app/Contents/MacOS/`, a macOS app binary is never under `/usr`), which
/// keeps both branches testable on any host.
#[cfg(unix)]
fn classify_install(appimage: Option<PathBuf>, exe: Option<PathBuf>) -> InstallKind {
    if let Some(appimage) = appimage {
        return InstallKind::AppImage(appimage);
    }
    let Some(exe) = exe else {
        return InstallKind::None;
    };
    let s = exe.to_string_lossy();
    // macOS .app bundle binary: …/Chan.app/Contents/MacOS/chan-desktop.
    if s.contains(".app/Contents/MacOS/") {
        return InstallKind::Symlink(exe);
    }
    // Linux deb/rpm: a system-installed /usr/bin/chan-desktop (or /usr/local).
    if s.starts_with("/usr/") && exe.file_name() == Some(OsStr::new(DESKTOP_BIN_STEM)) {
        return InstallKind::Symlink(exe);
    }
    InstallKind::None
}

/// Gather the env + exe and classify. The exe is canonicalized so the symlink
/// target is the real binary (stable across an in-place self-upgrade) and a
/// moved install re-points cleanly.
#[cfg(unix)]
fn detect_kind() -> InstallKind {
    let appimage = appimage_path();
    let exe = std::env::current_exe()
        .ok()
        .map(|e| e.canonicalize().unwrap_or(e));
    classify_install(appimage, exe)
}

/// The wrapper script that re-execs `target` as `name`. `exec -a` (a bash
/// builtin present on every AppImage-capable desktop) forces `argv[0]` regardless
/// of how the AppImage `AppRun` shim would otherwise rewrite it.
#[cfg(unix)]
fn wrapper_script(name: &str, target: &Path) -> String {
    format!(
        "#!/usr/bin/env bash\n\
         {WRAPPER_MARKER}\n\
         # Re-exec the chan-desktop AppImage as `{name}` so the right argv[0]\n\
         # dispatch fires (CLI / control client) instead of the GUI. Rewritten\n\
         # on launch when the AppImage path or this template changes; delete\n\
         # this file to opt out.\n\
         # The AppImage's AppRun chdirs into the mounted AppDir before the\n\
         # binary runs, so record the caller's directory for the CLI to\n\
         # restore; relative paths would otherwise resolve inside the mount.\n\
         export {CALLER_PWD_ENV}=\"$PWD\"\n\
         exec -a {name} {} \"$@\"\n",
        shell_single_quote(target),
    )
}

/// Single-quote a path for the wrapper so a space or shell metacharacter in the
/// AppImage path is safe. Embedded single quotes are escaped the POSIX way
/// (`'\''`).
#[cfg(unix)]
fn shell_single_quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
}

/// What to do with a wrapper-script shim given the current file contents.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum WrapperPlan {
    /// Leave it: a user's own file (no marker), or already current.
    Skip,
    /// Write this script (absent, or ours-but-stale).
    Write(String),
}

#[cfg(unix)]
fn plan_wrapper(name: &str, appimage: &Path, existing: Option<&str>) -> WrapperPlan {
    let desired = wrapper_script(name, appimage);
    match existing {
        // A file we did not write: never touch it.
        Some(content) if !content.contains(WRAPPER_OWNS) => WrapperPlan::Skip,
        // Our wrapper, already current.
        Some(content) if content == desired => WrapperPlan::Skip,
        // Absent, or our wrapper but stale -> (re)write.
        _ => WrapperPlan::Write(desired),
    }
}

/// What we observe at a shim path, enough to plan a symlink without clobbering
/// anything foreign.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum Observed {
    /// Nothing there.
    Absent,
    /// A symlink, with the literal path it points at.
    SymlinkTo(PathBuf),
    /// A regular file (or anything that is not a symlink we can read): foreign.
    NonSymlink,
}

#[cfg(unix)]
fn observe(path: &Path) -> Observed {
    match std::fs::symlink_metadata(path) {
        Err(_) => Observed::Absent,
        Ok(meta) if meta.file_type().is_symlink() => match std::fs::read_link(path) {
            Ok(target) => Observed::SymlinkTo(target),
            Err(_) => Observed::NonSymlink,
        },
        Ok(_) => Observed::NonSymlink,
    }
}

/// What to do with a symlink shim.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum SymAction {
    /// Leave it: already current, or foreign.
    Skip,
    /// Create the symlink (nothing there).
    Link,
    /// Replace our own stale symlink (the binary moved / self-upgraded).
    Relink,
}

#[cfg(unix)]
fn plan_symlink(target: &Path, observed: &Observed) -> SymAction {
    match observed {
        Observed::Absent => SymAction::Link,
        // Never clobber a real file (a user's standalone `chan` binary, etc.).
        Observed::NonSymlink => SymAction::Skip,
        Observed::SymlinkTo(current) => {
            if current == target {
                SymAction::Skip
            } else if current.file_name() == Some(OsStr::new(DESKTOP_BIN_STEM)) {
                // A symlink pointing at a (different) chan-desktop binary is one
                // of ours that went stale -> re-point. A user's `cs -> chan`
                // (stem "chan") falls through to Skip.
                SymAction::Relink
            } else {
                SymAction::Skip
            }
        }
    }
}

/// Install (or refresh) one shim. Returns `Ok(true)` when it wrote/updated the
/// shim, `Ok(false)` when nothing was needed (foreign entry, already current).
#[cfg(unix)]
fn install_one(kind: &InstallKind, bin_dir: &Path, name: &str) -> std::io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;

    let path = bin_dir.join(name);
    match kind {
        InstallKind::None => Ok(false),
        InstallKind::AppImage(appimage) => {
            let (existing, executable) = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let Ok(target) = path.canonicalize() else {
                        return Ok(false);
                    };
                    let bin = bin_dir.canonicalize()?;
                    if target.parent() != Some(bin.as_path()) || !target.is_file() {
                        return Ok(false);
                    }
                    if !std::fs::read_to_string(&target)
                        .is_ok_and(|content| content.contains(WRAPPER_OWNS))
                    {
                        return Ok(false);
                    }
                    // Replace the directory entry, even if the target's script
                    // is current. Writing through it would clobber its argv[0].
                    (None, false)
                }
                Ok(meta) if meta.is_file() => {
                    let Ok(content) = std::fs::read_to_string(&path) else {
                        return Ok(false);
                    };
                    (Some(content), meta.permissions().mode() & 0o777 == 0o755)
                }
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, false),
                Err(e) => return Err(e),
            };
            let plan = match plan_wrapper(name, appimage, existing.as_deref()) {
                WrapperPlan::Skip
                    if !executable
                        && existing.as_ref().is_some_and(|s| s.contains(WRAPPER_OWNS)) =>
                {
                    WrapperPlan::Write(wrapper_script(name, appimage))
                }
                plan => plan,
            };
            match plan {
                WrapperPlan::Skip => Ok(false),
                WrapperPlan::Write(script) => {
                    write_shim(&path, &script)?;
                    Ok(true)
                }
            }
        }
        InstallKind::Symlink(target) => match plan_symlink(target, &observe(&path)) {
            SymAction::Skip => Ok(false),
            SymAction::Link => {
                std::fs::create_dir_all(bin_dir)?;
                std::os::unix::fs::symlink(target, &path)?;
                Ok(true)
            }
            SymAction::Relink => {
                std::fs::create_dir_all(bin_dir)?;
                std::fs::remove_file(&path)?;
                std::os::unix::fs::symlink(target, &path)?;
                Ok(true)
            }
        },
    }
}

/// Publish a complete shim without truncating a live file or following the
/// destination link. Set executable mode before the rename, so a failed chmod
/// leaves the previous shim usable.
fn write_shim(path: &std::path::Path, script: &str) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("shim has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".chan-shim-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = (|| {
        file.write_all(script.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// The directory the unix shim install resolves to -- `local_bin_dir()`, which is
/// CHAN_HOME-aware (`$CHAN_HOME/.local/bin` when set, else `$HOME/.local/bin`) -- so
/// the boot install log can name the path it ACTUALLY wrote to instead of a hardcoded
/// `~/.local/bin` (which misleads under a `CHAN_HOME` smoke instance). `None` off unix:
/// the Windows shims live under a different `%LOCALAPPDATA%` dir, so the log omits the
/// path there rather than naming the wrong one (no behavioural change, just logging).
#[cfg(unix)]
pub(crate) fn shim_install_dir() -> Option<std::path::PathBuf> {
    chan_workspace::paths::local_bin_dir()
}

/// Off unix the boot log omits the install dir (see the unix variant).
#[cfg(not(unix))]
pub(crate) fn shim_install_dir() -> Option<std::path::PathBuf> {
    None
}

/// Install the `~/.local/bin` shims ([`SHIM_NAMES`]) for this install,
/// self-healing any stale shim WE wrote. No-op for a dev build / unrecognized
/// layout or when there is no home dir. Returns the number of shims
/// written/updated.
///
/// Best-effort: a per-shim failure is logged and the other shims are still
/// attempted; nothing here is fatal to boot.
#[cfg(unix)]
pub fn install_bin_shims() -> std::io::Result<u32> {
    let kind = detect_kind();
    if matches!(kind, InstallKind::None) {
        return Ok(0);
    }
    // CHAN_HOME-aware: `$CHAN_HOME/.local/bin` when CHAN_HOME is set, else
    // `$HOME/.local/bin`. `None` only when neither base resolves -- then there's
    // nowhere to install, so no-op.
    let Some(bin_dir) = chan_workspace::paths::local_bin_dir() else {
        return Ok(0);
    };

    let mut changed = 0u32;
    for name in SHIM_NAMES {
        match install_one(&kind, &bin_dir, name) {
            Ok(true) => changed += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, shim = name, "installing bin shim failed"),
        }
    }
    Ok(changed)
}

/// Windows: there is no `exec -a` to force `argv[0]` and no POSIX symlink, so the
/// shims are `.cmd` wrappers in a per-user bin dir (`%LOCALAPPDATA%\chan\bin`)
/// that set `ARGV0=<name>` before re-execing the installed chan-desktop.exe.
/// `chan_shell::invoked_arg0()` reads `$ARGV0` ahead of `argv[0]`, so the
/// `chan` / `cs` stem dispatch fires (CLI / control client) instead of the GUI
/// -- the same mechanism the Linux AppImage uses via `exec -a` exporting
/// `$ARGV0`. Best-effort: also append the bin dir to the per-user `Path` so a
/// fresh shell resolves `chan` / `cs`.
#[cfg(windows)]
pub fn install_bin_shims() -> std::io::Result<u32> {
    use windows_shim::{
        ensure_on_user_path, install_one, install_roots, resolve_cli_target, shim_bin_dir,
        write_path_record, SHIM_NAMES,
    };

    // Stable install path only: a dev `cargo run` from target\{debug,release}\
    // is left alone (never pollute the user's PATH from an un-packaged build),
    // mirroring the unix `InstallKind::None` short-circuit.
    let Some(exe) = std::env::current_exe().ok() else {
        tracing::debug!("chan/cs shim install skipped: current_exe() unavailable");
        return Ok(0);
    };
    if !windows_shim::is_installed_exe(&exe, &install_roots()) {
        tracing::debug!(
            exe = %exe.display(),
            "chan/cs shim install skipped: not an installed chan-desktop.exe (dev build)",
        );
        return Ok(0);
    }
    let Some(bin_dir) = shim_bin_dir() else {
        tracing::warn!("chan/cs shim install skipped: %LOCALAPPDATA% bin dir unavailable");
        return Ok(0);
    };

    // Point the shims at the bundled console `chan.exe` when present (real CLI
    // semantics: foreground + Ctrl-C), else fall back to the GUI
    // chan-desktop.exe.
    let target = resolve_cli_target(&exe);

    let mut changed = 0u32;
    for name in SHIM_NAMES {
        match install_one(&target, &bin_dir, name) {
            Ok(true) => changed += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, shim = name, "installing bin shim failed"),
        }
    }
    // Put the bin dir on PATH so a new shell finds `chan` / `cs`. Best-effort:
    // a registry failure is logged, never fatal, and the written shims still
    // work via an absolute path or a manually-extended PATH. What an append
    // changed is recorded for the uninstaller, which removes the entry again;
    // a lost record costs only its emptied-value decision, so it is not fatal
    // either.
    if changed > 0 {
        match ensure_on_user_path(&bin_dir) {
            Ok(Some(record)) => {
                if let Err(e) = write_path_record(&record) {
                    tracing::warn!(error = %e, "recording the user PATH entry failed");
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "adding chan bin dir to user PATH failed"),
        }
    }
    Ok(changed)
}

/// Whether this process is an installed chan-desktop.exe (an NSIS install
/// under a known root) rather than a `cargo run` binary. The desktop updater
/// is gated on it: a dev build must never run the installer over itself.
#[cfg(windows)]
pub fn is_installed_desktop_exe() -> bool {
    std::env::current_exe()
        .map(|exe| windows_shim::is_installed_exe(&exe, &windows_shim::install_roots()))
        .unwrap_or(false)
}

/// Windows shim mechanics: `.cmd` wrappers (no `exec -a` / symlinks on Windows),
/// plus a best-effort per-user `Path` registration. Split into pure helpers so
/// the wrapper text, the install-vs-dev classification, and the PATH-append
/// string surgery are unit-testable without touching the registry or the FS.
#[cfg(windows)]
mod windows_shim {
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    use super::user_path::{path_record, path_with_dir_appended, RegWrite, CREATED_PATH_KIND};

    /// The two names we own. Both re-exec the same chan-desktop.exe; the
    /// `ARGV0` the wrapper sets picks the behavior. `chan-files` and
    /// `chan-edit` are not among them: a standalone window has no file
    /// surface on Windows, so they would only fail. Neither is `chan-term`,
    /// whose launch grammar serves Linux's xdg-terminal-exec.
    pub(super) const SHIM_NAMES: [&str; 2] = ["chan", "cs"];

    /// File stem of the chan-desktop binary an installed exe must match (the
    /// dev-build guard rejects anything else).
    const DESKTOP_BIN_STEM: &str = "chan-desktop";

    /// Marker line so we only ever rewrite a wrapper WE wrote; `::` is a batch
    /// comment. A user's own `chan.cmd` will not contain it.
    const WRAPPER_MARKER: &str = ":: chan-desktop bin shim";

    /// Ownership substring: any wrapper containing this was written by some
    /// version of chan-desktop, so it is ours to rewrite.
    const WRAPPER_OWNS: &str = ":: chan-desktop";

    /// Marker line for the extensionless POSIX shim (Git BASH runs a bare
    /// `chan` / `cs`, not `chan.cmd`). `#` is an sh comment; a user's own
    /// `chan` will not contain it.
    const POSIX_MARKER: &str = "# chan-desktop bin shim";

    /// Ownership substring for the POSIX shim, analogous to `WRAPPER_OWNS`.
    const POSIX_OWNS: &str = "# chan-desktop";

    /// Per-user bin dir for the `.cmd` shims: `%LOCALAPPDATA%\chan\bin`, the
    /// Windows analogue of the unix `~/.local/bin`.
    pub(super) fn shim_bin_dir() -> Option<PathBuf> {
        dirs::data_local_dir().map(|d| d.join("chan").join("bin"))
    }

    /// Roots a packaged chan-desktop.exe can legitimately live under: the NSIS
    /// `currentUser` install lands beneath `%LOCALAPPDATA%` by default, a
    /// `perMachine` install beneath one of the Program Files dirs, and an
    /// install the user pointed elsewhere on the directory page lives where
    /// the installer recorded it.
    pub(super) fn install_roots() -> Vec<PathBuf> {
        install_roots_with(nsis_install_location())
    }

    /// The known roots plus the installer-recorded directory, when it has
    /// one. Pure for testing.
    pub(super) fn install_roots_with(recorded: Option<PathBuf>) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        if let Some(d) = dirs::data_local_dir() {
            roots.push(d);
        }
        for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            if let Some(v) = std::env::var_os(var) {
                roots.push(PathBuf::from(v));
            }
        }
        if let Some(dir) = recorded {
            roots.push(dir);
        }
        roots
    }

    /// The directory the NSIS installer recorded for this product: the
    /// `InstallLocation` value it writes under its Uninstall key (quoted),
    /// HKCU for the current-user install and HKLM for a per-machine one.
    /// `None` when neither hive answers (a dev build, or an install that
    /// predates the value).
    fn nsis_install_location() -> Option<PathBuf> {
        for hive in ["HKCU", "HKLM"] {
            let key = format!(r"{hive}\Software\Microsoft\Windows\CurrentVersion\Uninstall\Chan");
            let Ok(out) = chan_server::background_command("reg")
                .args(["query", &key, "/v", "InstallLocation"])
                .output()
            else {
                continue;
            };
            if !out.status.success() {
                continue;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some((dir, _)) = parse_reg_query_value(&text, "InstallLocation") {
                if !dir.is_empty() {
                    return Some(PathBuf::from(dir));
                }
            }
        }
        None
    }

    /// Resolve the binary the `chan` / `cs` shims should re-exec. Prefer a
    /// bundled console-subsystem `chan.exe` (a real CLI: `chan devserver` from a
    /// terminal then BLOCKS and takes Ctrl-C, unlike the GUI-subsystem
    /// chan-desktop.exe, which detaches when launched from PowerShell). Probe
    /// the layouts the Windows bundle may place it in -- a sibling of
    /// chan-desktop.exe, or a `resources\` subdir -- and fall back to the desktop
    /// exe itself when absent (a desktop-only build / older install), so the
    /// shims always point at SOMETHING that dispatches the CLI via `$ARGV0`.
    pub(super) fn resolve_cli_target(desktop_exe: &Path) -> PathBuf {
        let Some(dir) = desktop_exe.parent() else {
            return desktop_exe.to_path_buf();
        };
        for candidate in [dir.join("chan.exe"), dir.join("resources").join("chan.exe")] {
            if candidate.is_file() {
                return candidate;
            }
        }
        desktop_exe.to_path_buf()
    }

    /// Whether `exe` is an installed chan-desktop (the right stem, under a known
    /// install root) versus a `cargo run` from `target\`. Pure for testing.
    pub(super) fn is_installed_exe(exe: &Path, roots: &[PathBuf]) -> bool {
        if exe.file_stem() != Some(OsStr::new(DESKTOP_BIN_STEM)) {
            return false;
        }
        roots.iter().any(|root| path_starts_with_ci(exe, root))
    }

    /// Case-insensitive, boundary-aware path prefix test (Windows paths are
    /// case-insensitive). `C:\Foo\bar` starts with `c:\foo` but not `C:\foobar`.
    fn path_starts_with_ci(path: &Path, prefix: &Path) -> bool {
        let p = path.to_string_lossy().to_lowercase();
        let pre = prefix.to_string_lossy().to_lowercase();
        let pre = pre.trim_end_matches(['\\', '/']);
        if !p.starts_with(pre) {
            return false;
        }
        match p[pre.len()..].chars().next() {
            None => true,
            Some(c) => c == '\\' || c == '/',
        }
    }

    /// The `.cmd` wrapper that re-execs `target` as `name`. `set "ARGV0=<name>"`
    /// makes `chan_shell::invoked_arg0()` report `<name>` so the CLI / control
    /// client dispatch fires before any GUI init. `set "CHAN_DESKTOP_HANDOFF=1"`
    /// opts the bundled console `chan.exe` (a `Standalone`-personality binary)
    /// into the CLI-to-desktop handoff, so `chan serve <ws>` hands off to the
    /// running desktop instead of binding its own port -- matching the
    /// macOS/Linux desktop shim (which re-execs the desktop binary directly).
    /// `%*` forwards the args; `exit /b` propagates the child's exit code. CRLF
    /// endings for `cmd.exe`.
    pub(super) fn wrapper_script(name: &str, target: &Path) -> String {
        format!(
            "@echo off\r\n\
             {WRAPPER_MARKER}\r\n\
             setlocal\r\n\
             set \"ARGV0={name}\"\r\n\
             set \"CHAN_DESKTOP_HANDOFF=1\"\r\n\
             \"{target}\" %*\r\n\
             exit /b %errorlevel%\r\n",
            target = target.display(),
        )
    }

    /// The extensionless POSIX shim that a POSIX shell (a user's own
    /// `bash`/`sh`) runs for a bare `chan` / `cs`, since such shells do not
    /// consult `PATHEXT` and so will not run `chan.cmd` as `chan`. Exports
    /// `ARGV0=<name>` -- `chan_shell::invoked_arg0()` reads it ahead of
    /// `argv[0]` -- and `CHAN_DESKTOP_HANDOFF=1` so `chan serve` hands off to the
    /// running desktop (see [`wrapper_script`]), then execs the target. Same
    /// ARGV0 mechanism as the Linux AppImage wrapper. Forward-slash target so
    /// MSYS parses the path (backslashes are sh escapes); LF endings.
    pub(super) fn posix_wrapper_script(name: &str, target: &Path) -> String {
        let target = target.display().to_string().replace('\\', "/");
        format!(
            "#!/bin/sh\n\
             {POSIX_MARKER}\n\
             export ARGV0={name}\n\
             export CHAN_DESKTOP_HANDOFF=1\n\
             exec \"{target}\" \"$@\"\n",
        )
    }

    /// What to do with a `.cmd` shim given the current file contents.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum WrapperPlan {
        /// Leave it: a user's own file (no marker), or already current.
        Skip,
        /// Write this script (absent, or ours-but-stale).
        Write(String),
    }

    /// Decide whether to (re)write a shim file given its current contents:
    /// write when absent or ours-but-stale; skip a foreign file (no `owns`
    /// marker) or one already current. Pure for testing -- shared by the
    /// `.cmd` and POSIX shims.
    pub(super) fn plan_shim(desired: &str, owns: &str, existing: Option<&str>) -> WrapperPlan {
        match existing {
            Some(content) if !content.contains(owns) => WrapperPlan::Skip,
            Some(content) if content == desired => WrapperPlan::Skip,
            _ => WrapperPlan::Write(desired.to_string()),
        }
    }

    /// Install (or refresh) BOTH shims for `name`: the `.cmd` (cmd.exe /
    /// PowerShell) and the extensionless POSIX script (Git BASH). `Ok(true)`
    /// when either was written/updated, `Ok(false)` when both were left alone
    /// (foreign entry, already current).
    pub(super) fn install_one(target: &Path, bin_dir: &Path, name: &str) -> std::io::Result<bool> {
        let cmd = install_shim_file(
            &bin_dir.join(format!("{name}.cmd")),
            &wrapper_script(name, target),
            WRAPPER_OWNS,
        )?;
        let posix = install_shim_file(
            &bin_dir.join(name),
            &posix_wrapper_script(name, target),
            POSIX_OWNS,
        )?;
        Ok(cmd || posix)
    }

    /// Write `desired` to `path` when `plan_shim` says so, creating the bin
    /// dir on demand. An entry that exists but is not readable UTF-8 is
    /// foreign -> skip.
    fn install_shim_file(path: &Path, desired: &str, owns: &str) -> std::io::Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if !meta.is_file() => return Ok(false),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let existing = match std::fs::read_to_string(path) {
            Ok(content) => Some(content),
            Err(_) if path.symlink_metadata().is_ok() => return Ok(false),
            Err(_) => None,
        };
        match plan_shim(desired, owns, existing.as_deref()) {
            WrapperPlan::Skip => Ok(false),
            WrapperPlan::Write(script) => {
                super::write_shim(path, &script)?;
                Ok(true)
            }
        }
    }

    /// Best-effort append of `dir` to the per-user `Path` (HKCU\Environment) via
    /// `reg.exe` -- no extra crate dependency for the write itself, mirroring how
    /// `linux_gui_stack` shells out to `ldconfig`. Reads the current value +
    /// type, appends only when missing, and writes it back preserving the
    /// registry type. After a successful write it broadcasts `WM_SETTINGCHANGE`
    /// ("Environment") so processes spawned afterward (Explorer, new shells)
    /// inherit the new PATH without a logout; an already-open shell still needs
    /// a relaunch. Any failure is returned for the caller to log.
    ///
    /// An append returns the record of what it changed, for the caller to
    /// store with [`write_path_record`]; `None` means `dir` was already on the
    /// `Path` and nothing was written. The store is the caller's so this
    /// function's registry proof leaves an installed desktop's record alone.
    pub(super) fn ensure_on_user_path(dir: &Path) -> std::io::Result<Option<[RegWrite; 3]>> {
        let dir = dir.to_string_lossy().into_owned();
        let read = read_user_path()?;
        let Some(new_value) = path_with_dir_appended(&read.value, &dir) else {
            return Ok(None); // already on PATH
        };
        let status = chan_server::background_command("reg")
            .args([
                "add",
                "HKCU\\Environment",
                "/v",
                "Path",
                "/t",
                &read.kind,
                "/d",
                &new_value,
                "/f",
            ])
            .status()?;
        if !status.success() {
            return Err(std::io::Error::other(format!(
                "reg add HKCU\\Environment Path exited with {status}"
            )));
        }
        broadcast_environment_change();
        Ok(Some(path_record(
            &dir,
            read.existed.then_some(read.kind.as_str()),
        )))
    }

    /// Store an append's record under the installer's key through `reg add`,
    /// the same mechanism as the `Path` write. The first failed value stops
    /// the store and is returned for the caller to log.
    pub(super) fn write_path_record(record: &[RegWrite]) -> std::io::Result<()> {
        for write in record {
            let status = chan_server::background_command("reg")
                .args(write.reg_add_args())
                .status()?;
            if !status.success() {
                return Err(std::io::Error::other(format!(
                    "reg add {} {} exited with {status}",
                    super::user_path::INSTALLER_KEY,
                    write.name,
                )));
            }
        }
        Ok(())
    }

    /// Tell top-level windows (Explorer, and thus processes it spawns) that the
    /// environment changed, so a fresh shell picks up the new PATH without a
    /// logout. Best-effort and time-bounded: a hung listener cannot stall the
    /// caller (`SMTO_ABORTIFHUNG` + a 5s timeout), and the result is ignored.
    fn broadcast_environment_change() {
        use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
        };
        // "Environment" as a NUL-terminated UTF-16 buffer for lParam.
        let env: Vec<u16> = "Environment"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut result: usize = 0;
        // SAFETY: a standard WM_SETTINGCHANGE broadcast. `env` is a valid
        // NUL-terminated UTF-16 buffer that outlives this synchronous, timed
        // call; the out-param is a live stack `usize`.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0 as WPARAM,
                env.as_ptr() as LPARAM,
                SMTO_ABORTIFHUNG,
                5000,
                &mut result,
            );
        }
    }

    /// The per-user `Path` as `reg query` reported it.
    struct UserPathValue {
        value: String,
        kind: String,
        /// False when the user has no `Path` value; an append then creates it.
        existed: bool,
    }

    /// Current per-user `Path` value and its registry type (`REG_EXPAND_SZ` /
    /// `REG_SZ`). A fresh user with no `Path` value yields an empty string typed
    /// `REG_EXPAND_SZ` (the default for an env var that may contain `%VAR%`).
    fn read_user_path() -> std::io::Result<UserPathValue> {
        let out = chan_server::background_command("reg")
            .args(["query", "HKCU\\Environment", "/v", "Path"])
            .output()?;
        let existed = out.status.success();
        let (value, kind) = decode_user_path(existed, &out.stdout)?;
        Ok(UserPathValue {
            value,
            kind,
            existed,
        })
    }

    /// Decide what `reg query HKCU\Environment /v Path` actually reported.
    /// Pure, so the fail-closed rules below are testable.
    ///
    /// Only a NON-ZERO exit means "this user has no `Path` value"; everything
    /// the caller does afterwards rests on that, because an empty `current`
    /// makes `ensure_on_user_path` write `Path = <our bin dir>` with `/f`,
    /// replacing the user's entire per-user PATH. So the two ways a successful
    /// query can still fail to produce a value are errors, not emptiness:
    ///
    ///   - stdout that is not valid UTF-8. `reg.exe` writes its output in the
    ///     console code page, so a non-ASCII PATH entry is not UTF-8 at all.
    ///     Decoding it lossily turned every such byte into U+FFFD and wrote
    ///     the replacement characters straight back, corrupting the entry even
    ///     when the parse succeeded. There is no dependency-free way to decode
    ///     the right code page here that could be verified on this host, so the
    ///     lossy decode is removed rather than replaced: unreadable bytes are
    ///     refused instead of guessed at.
    ///   - a zero exit whose output the parser does not recognize. That is the
    ///     parser failing, not the value being absent.
    fn decode_user_path(query_succeeded: bool, stdout: &[u8]) -> std::io::Result<(String, String)> {
        if !query_succeeded {
            // No Path value yet: create it as REG_EXPAND_SZ.
            return Ok((String::new(), CREATED_PATH_KIND.to_string()));
        }
        let text = std::str::from_utf8(stdout).map_err(|e| {
            std::io::Error::other(format!(
                "reg query HKCU\\Environment Path returned output this build cannot \
                 decode ({e}); refusing to rewrite the user PATH from it"
            ))
        })?;
        parse_reg_query_path(text).ok_or_else(|| {
            std::io::Error::other(
                "reg query HKCU\\Environment Path succeeded but its output could not be \
                 parsed; refusing to rewrite the user PATH from it",
            )
        })
    }

    /// Parse `reg query HKCU\Environment /v Path` output into (value, type).
    /// The data line is `    Path    REG_EXPAND_SZ    <value>` (value may
    /// contain spaces and `;`). Pure for testing.
    fn parse_reg_query_path(text: &str) -> Option<(String, String)> {
        parse_reg_query_value(text, "Path")
    }

    /// Parse `reg query <key> /v <name>` output into (value, type) for any
    /// value name. The NSIS `InstallLocation` is written with surrounding
    /// double quotes; those are stripped so the value is a bare path. Pure
    /// for testing.
    fn parse_reg_query_value(text: &str, name: &str) -> Option<(String, String)> {
        for line in text.lines() {
            let trimmed = line.trim_start();
            // The data line is `<name>    REG_TYPE    <value>`; skip every
            // other line (header, blank). The char after the name must be
            // whitespace so `Path` does not match `PathExt`. Registry value
            // names are case-insensitive, and `reg query` echoes back the
            // spelling on disk, so a user whose value is stored as `PATH`
            // must match too -- a case-sensitive compare read that as "no
            // value" and the caller then overwrote the whole PATH.
            let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, name) else {
                continue;
            };
            if !rest.starts_with(char::is_whitespace) {
                continue;
            }
            let rest = rest.trim_start();
            let mut it = rest.splitn(2, char::is_whitespace);
            let Some(kind) = it.next() else {
                continue;
            };
            if !kind.starts_with("REG_") {
                continue;
            }
            let value = it.next().unwrap_or("").trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value)
                .to_string();
            return Some((value, kind.to_string()));
        }
        None
    }

    /// `str::strip_prefix`, matching ASCII case-insensitively. Registry value
    /// names are ASCII, so ASCII folding is the whole job.
    fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
        let head = text.get(..prefix.len())?;
        head.eq_ignore_ascii_case(prefix)
            .then(|| &text[prefix.len()..])
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn resolve_cli_target_prefers_bundled_chan_then_falls_back() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let desktop = dir.join("chan-desktop.exe");
            std::fs::write(&desktop, b"").unwrap();

            // No chan.exe anywhere: fall back to the desktop exe.
            assert_eq!(resolve_cli_target(&desktop), desktop);

            // chan.exe in a `resources\` subdir is used.
            let res_dir = dir.join("resources");
            std::fs::create_dir_all(&res_dir).unwrap();
            let res_cli = res_dir.join("chan.exe");
            std::fs::write(&res_cli, b"").unwrap();
            assert_eq!(resolve_cli_target(&desktop), res_cli);

            // A sibling chan.exe wins (first candidate probed).
            let sibling = dir.join("chan.exe");
            std::fs::write(&sibling, b"").unwrap();
            assert_eq!(resolve_cli_target(&desktop), sibling);
        }

        #[test]
        fn installed_exe_accepts_localappdata_rejects_target() {
            let roots = vec![PathBuf::from("C:\\Users\\me\\AppData\\Local")];
            assert!(is_installed_exe(
                Path::new("C:\\Users\\me\\AppData\\Local\\chan\\chan-desktop.exe"),
                &roots,
            ));
            // Case-insensitive root match.
            assert!(is_installed_exe(
                Path::new("c:\\users\\me\\appdata\\local\\Chan\\chan-desktop.exe"),
                &roots,
            ));
            // A dev cargo build is left alone.
            assert!(!is_installed_exe(
                Path::new("C:\\src\\chan\\target\\release\\chan-desktop.exe"),
                &roots,
            ));
            // Boundary-aware: a sibling dir sharing a prefix is not "under" it.
            assert!(!is_installed_exe(
                Path::new("C:\\Users\\me\\AppData\\Localx\\chan-desktop.exe"),
                &roots,
            ));
            // Wrong stem under a valid root.
            assert!(!is_installed_exe(
                Path::new("C:\\Users\\me\\AppData\\Local\\chan\\notepad.exe"),
                &roots,
            ));
        }

        #[test]
        fn installed_exe_accepts_the_installer_recorded_directory() {
            // An install the user pointed at `D:\Apps\Chan` is an install:
            // the recorded directory joins the roots, and the classification
            // is still boundary-aware and stem-checked there.
            let roots = install_roots_with(Some(PathBuf::from("D:\\Apps\\Chan")));
            assert!(roots.iter().any(|r| r == Path::new("D:\\Apps\\Chan")));
            assert!(is_installed_exe(
                Path::new("D:\\Apps\\Chan\\chan-desktop.exe"),
                &roots,
            ));
            assert!(!is_installed_exe(
                Path::new("D:\\Apps\\Chanx\\chan-desktop.exe"),
                &roots,
            ));
            // Without a recorded directory the known roots are unchanged.
            let plain = install_roots_with(None);
            assert!(!plain.iter().any(|r| r == Path::new("D:\\Apps\\Chan")));
        }

        #[test]
        fn reg_query_value_parses_the_quoted_install_location() {
            let out = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Chan\r\n    \
                       DisplayName    REG_SZ    Chan\r\n    \
                       InstallLocation    REG_SZ    \"D:\\Apps\\Chan\"\r\n\r\n";
            assert_eq!(
                parse_reg_query_value(out, "InstallLocation"),
                Some(("D:\\Apps\\Chan".to_string(), "REG_SZ".to_string()))
            );
            // A different value on the same key is not mistaken for it.
            assert_eq!(parse_reg_query_value(out, "Publisher"), None);
        }

        #[test]
        fn wrapper_sets_argv0_and_quotes_target() {
            let s = wrapper_script(
                "chan",
                Path::new("C:\\Program Files\\Chan\\chan-desktop.exe"),
            );
            assert!(s.starts_with("@echo off\r\n"));
            assert!(s.contains(WRAPPER_MARKER));
            assert!(s.contains("set \"ARGV0=chan\"\r\n"));
            // Opts the bundled console chan.exe into the desktop handoff.
            assert!(s.contains("set \"CHAN_DESKTOP_HANDOFF=1\"\r\n"));
            assert!(s.contains("\"C:\\Program Files\\Chan\\chan-desktop.exe\" %*\r\n"));
            assert!(s.contains("exit /b %errorlevel%\r\n"));
            // Distinct script per name.
            let cs = wrapper_script("cs", Path::new("C:\\Program Files\\Chan\\chan-desktop.exe"));
            assert!(cs.contains("set \"ARGV0=cs\"\r\n"));
            assert_ne!(s, cs);
        }

        #[test]
        fn posix_shim_sets_argv0_and_execs_forward_slash_target() {
            let s = posix_wrapper_script(
                "chan",
                Path::new("C:\\Program Files\\Chan\\chan-desktop.exe"),
            );
            assert!(s.starts_with("#!/bin/sh\n"));
            assert!(s.contains(POSIX_MARKER));
            assert!(s.contains("export ARGV0=chan\n"));
            assert!(s.contains("export CHAN_DESKTOP_HANDOFF=1\n"));
            // Backslashes become forward slashes so MSYS/Git BASH parses the
            // path; the whole script stays backslash-free.
            assert!(s.contains("exec \"C:/Program Files/Chan/chan-desktop.exe\" \"$@\"\n"));
            assert!(!s.contains('\\'));
            // LF endings (not the `.cmd`'s CRLF).
            assert!(!s.contains('\r'));
            // Distinct script per name.
            let cs = posix_wrapper_script("cs", Path::new("C:\\app\\chan-desktop.exe"));
            assert!(cs.contains("export ARGV0=cs\n"));
            assert_ne!(s, cs);
        }

        #[test]
        fn plan_shim_skips_foreign_posix_file() {
            let desired = posix_wrapper_script("chan", Path::new("C:\\app\\chan-desktop.exe"));
            // A user's own `chan` (no ownership marker) is never clobbered.
            assert_eq!(
                plan_shim(
                    &desired,
                    POSIX_OWNS,
                    Some("#!/bin/sh\nexec /usr/bin/chan \"$@\"\n")
                ),
                WrapperPlan::Skip,
            );
            // Absent -> write; ours-and-current -> skip.
            assert!(matches!(
                plan_shim(&desired, POSIX_OWNS, None),
                WrapperPlan::Write(_)
            ));
            assert_eq!(
                plan_shim(&desired, POSIX_OWNS, Some(&desired)),
                WrapperPlan::Skip
            );
        }

        #[test]
        fn plan_writes_when_absent_skips_foreign_rewrites_stale() {
            let target = Path::new("C:\\app\\chan-desktop.exe");
            let desired = wrapper_script("cs", target);
            assert!(matches!(
                plan_shim(&desired, WRAPPER_OWNS, None),
                WrapperPlan::Write(_)
            ));
            // No marker -> someone else's cs.cmd. Hands off.
            let foreign = "@echo off\r\nC:\\other\\cs.exe %*\r\n";
            assert_eq!(
                plan_shim(&desired, WRAPPER_OWNS, Some(foreign)),
                WrapperPlan::Skip
            );
            // Our wrapper, current -> skip.
            assert_eq!(
                plan_shim(&desired, WRAPPER_OWNS, Some(&desired)),
                WrapperPlan::Skip
            );
            // Our wrapper, but the exe moved (self-upgrade) -> rewrite.
            let stale = wrapper_script("cs", Path::new("C:\\old\\chan-desktop.exe"));
            assert!(matches!(
                plan_shim(&desired, WRAPPER_OWNS, Some(&stale)),
                WrapperPlan::Write(_)
            ));
        }

        #[test]
        fn reg_query_parse_extracts_value_and_type() {
            let out = "\r\nHKEY_CURRENT_USER\\Environment\r\n    \
                Path    REG_EXPAND_SZ    %USERPROFILE%\\bin;C:\\tools\r\n\r\n";
            assert_eq!(
                parse_reg_query_path(out),
                Some((
                    "%USERPROFILE%\\bin;C:\\tools".to_string(),
                    "REG_EXPAND_SZ".to_string()
                ))
            );
            // No Path value present.
            assert_eq!(
                parse_reg_query_path("HKEY_CURRENT_USER\\Environment\r\n"),
                None
            );
        }

        #[test]
        fn reg_query_parse_matches_the_value_name_case_insensitively() {
            // Registry value names are case-insensitive and `reg query` echoes
            // the spelling on disk, so a user whose value is stored as `PATH`
            // (or `path`) must parse. A case-sensitive match read those as "no
            // value", and `ensure_on_user_path` then replaced the whole PATH.
            for name in ["PATH", "path", "PaTh"] {
                let out = format!(
                    "\r\nHKEY_CURRENT_USER\\Environment\r\n    \
                     {name}    REG_EXPAND_SZ    C:\\tools\r\n\r\n"
                );
                assert_eq!(
                    parse_reg_query_path(&out),
                    Some(("C:\\tools".to_string(), "REG_EXPAND_SZ".to_string())),
                    "{name} must parse as the Path value",
                );
            }
            // Folding the case must not start matching a different value:
            // `PathExt` still fails the "name ends the token" rule.
            let path_ext = "\r\nHKEY_CURRENT_USER\\Environment\r\n    \
                PathExt    REG_SZ    .COM;.EXE\r\n\r\n";
            assert_eq!(parse_reg_query_path(path_ext), None);
        }

        struct UserPathRestore {
            existed: bool,
            value: String,
            kind: String,
            active: bool,
        }

        impl UserPathRestore {
            fn restore(&mut self) -> std::io::Result<()> {
                use std::process::Command;

                let status = if self.existed {
                    Command::new("reg")
                        .args([
                            "add",
                            "HKCU\\Environment",
                            "/v",
                            "Path",
                            "/t",
                            &self.kind,
                            "/d",
                            &self.value,
                            "/f",
                        ])
                        .status()?
                } else {
                    Command::new("reg")
                        .args(["delete", "HKCU\\Environment", "/v", "Path", "/f"])
                        .status()?
                };
                if !status.success() {
                    return Err(std::io::Error::other(format!(
                        "restoring HKCU\\Environment Path exited with {status}"
                    )));
                }
                self.active = false;
                Ok(())
            }
        }

        impl Drop for UserPathRestore {
            fn drop(&mut self) {
                if self.active {
                    if let Err(error) = self.restore() {
                        eprintln!("ERROR: restoring HKCU\\Environment Path failed: {error}");
                    }
                }
            }
        }

        #[test]
        fn ensure_on_user_path_writes_and_restores_the_registry_value() {
            const RUN_REAL_REGISTRY_TEST: &str = "CHAN_TEST_REAL_USER_PATH";
            if std::env::var_os(RUN_REAL_REGISTRY_TEST).as_deref()
                != Some(std::ffi::OsStr::new("1"))
            {
                assert!(
                    std::env::var_os("GITHUB_ACTIONS").is_none(),
                    "{RUN_REAL_REGISTRY_TEST}=1 is required on GitHub Actions"
                );
                eprintln!("SKIP {RUN_REAL_REGISTRY_TEST} is not enabled");
                return;
            }

            use std::process::Command;

            let original = Command::new("reg")
                .args(["query", "HKCU\\Environment", "/v", "Path"])
                .output()
                .expect("query the user PATH");
            let existed = original.status.success();
            let (value, kind) =
                decode_user_path(existed, &original.stdout).expect("decode the original user PATH");
            let mut restore = UserPathRestore {
                existed,
                value,
                kind,
                active: true,
            };

            let dir =
                std::env::temp_dir().join(format!("chan-user-path-proof-{}", uuid::Uuid::new_v4()));
            let dir = dir.to_string_lossy().into_owned();
            assert!(
                path_with_dir_appended(&restore.value, &dir).is_some(),
                "the unique test directory must not already be on PATH"
            );

            let record = ensure_on_user_path(Path::new(&dir))
                .expect("write the user PATH")
                .expect("an append returns its record");
            // The record describes the append against the value read before
            // it; storing it is the caller's, so nothing reaches the
            // installer's key here.
            assert_eq!(
                record,
                path_record(&dir, restore.existed.then_some(restore.kind.as_str())),
            );
            let written = read_user_path().expect("read back the user PATH");
            let normalized = dir.trim_end_matches(['\\', '/']).to_lowercase();
            assert!(
                written
                    .value
                    .split(';')
                    .map(|entry| entry.trim().trim_end_matches(['\\', '/']).to_lowercase())
                    .any(|entry| entry == normalized),
                "the registry PATH must contain the test directory: {}",
                written.value,
            );
            assert_eq!(written.kind, restore.kind);

            restore.restore().expect("restore the original user PATH");
            let restored = Command::new("reg")
                .args(["query", "HKCU\\Environment", "/v", "Path"])
                .output()
                .expect("query the restored user PATH");
            assert_eq!(restored.status.success(), restore.existed);
            if restore.existed {
                let (restored_value, restored_kind) =
                    decode_user_path(true, &restored.stdout).expect("decode restored user PATH");
                assert_eq!(restored_value, restore.value);
                assert_eq!(restored_kind, restore.kind);
            }
        }

        #[test]
        fn reading_the_user_path_fails_closed_instead_of_reporting_empty() {
            // A non-zero exit is the ONLY "this user has no Path value".
            assert_eq!(
                decode_user_path(false, b"").unwrap(),
                (String::new(), "REG_EXPAND_SZ".to_string()),
            );

            // A successful query the parser cannot read is a parser failure,
            // not an empty PATH. Reporting it as empty made the caller write
            // `Path = <our bin dir>` with /f over the user's whole PATH.
            let unparseable = b"\r\nHKEY_CURRENT_USER\\Environment\r\n\r\n";
            let error = decode_user_path(true, unparseable)
                .expect_err("a zero-exit unparseable query must be an error");
            assert!(error.to_string().contains("could not be parsed"), "{error}",);

            // `reg.exe` writes the console code page, so a non-ASCII PATH
            // entry is not UTF-8. Refuse those bytes because lossy decoding
            // would write U+FFFD back to the user's PATH. (0x82 is `e-acute`
            // in CP437 and a lone continuation byte in UTF-8.)
            let mut oem = Vec::new();
            oem.extend_from_slice(
                b"\r\nHKEY_CURRENT_USER\\Environment\r\n    Path    REG_EXPAND_SZ    C:\\caf",
            );
            oem.push(0x82);
            oem.extend_from_slice(b";C:\\tools\r\n\r\n");
            let error = decode_user_path(true, &oem)
                .expect_err("non-UTF-8 reg output must be an error, not U+FFFD");
            assert!(error.to_string().contains("cannot decode"), "{error}");

            // A UTF-8 console (chcp 65001) still reads through unchanged, and
            // the non-ASCII entry survives verbatim.
            let utf8 = "\r\nHKEY_CURRENT_USER\\Environment\r\n    \
                Path    REG_EXPAND_SZ    C:\\caf\u{e9};C:\\tools\r\n\r\n";
            assert_eq!(
                decode_user_path(true, utf8.as_bytes()).unwrap(),
                (
                    "C:\\caf\u{e9};C:\\tools".to_string(),
                    "REG_EXPAND_SZ".to_string()
                ),
            );
            // And nothing in that value is a replacement character, which is
            // what would have been written back before.
            let (value, _) = decode_user_path(true, utf8.as_bytes()).unwrap();
            assert!(!value.contains('\u{fffd}'), "{value}");
        }
    }
}

/// The per-user `Path` rules the Windows desktop shares with its NSIS
/// uninstaller (`windows/installer-hooks.nsh`), and the record the desktop
/// leaves for it. Pure, so the suite runs them on every host; outside the
/// tests only the Windows shim code calls them.
#[cfg(any(windows, test))]
mod user_path {
    /// The NSIS installer's own key (`${MANUPRODUCTKEY}` under HKCU). Every
    /// uninstall that is not an update deletes it whole, so a record kept
    /// here lives exactly as long as the install it describes.
    pub(super) const INSTALLER_KEY: &str = r"HKCU\Software\chan\Chan";

    /// The type the desktop gives a `Path` value it creates: an environment
    /// value that may hold `%VAR%` references.
    pub(super) const CREATED_PATH_KIND: &str = "REG_EXPAND_SZ";

    /// Whether one `Path` entry names `dir`: trimmed, a trailing `\` or `/`
    /// ignored, case folded. The uninstaller matches the entries it removes
    /// the same way.
    pub(super) fn entry_names_dir(entry: &str, dir: &str) -> bool {
        entry.trim().trim_end_matches(['\\', '/']).to_lowercase()
            == dir.trim_end_matches(['\\', '/']).to_lowercase()
    }

    /// The new per-user `Path` value once `dir` is appended, or `None` when
    /// `dir` is already present. A value that ends in `;` keeps that last
    /// separator after `dir`: the uninstaller drops every entry naming `dir`
    /// and joins the rest with `;`, which then gives back the value exactly
    /// as it was.
    pub(super) fn path_with_dir_appended(current: &str, dir: &str) -> Option<String> {
        if current.split(';').any(|entry| entry_names_dir(entry, dir)) {
            return None;
        }
        if current.is_empty() {
            Some(dir.to_string())
        } else if current.ends_with(';') {
            Some(format!("{current}{dir};"))
        } else {
            Some(format!("{current};{dir}"))
        }
    }

    /// One value the desktop stores under [`INSTALLER_KEY`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct RegWrite {
        pub(super) name: &'static str,
        pub(super) kind: &'static str,
        pub(super) data: String,
    }

    impl RegWrite {
        /// The `reg add` arguments that store this value, replacing any value
        /// of the same name.
        pub(super) fn reg_add_args(&self) -> [&str; 9] {
            [
                "add",
                INSTALLER_KEY,
                "/v",
                self.name,
                "/t",
                self.kind,
                "/d",
                &self.data,
                "/f",
            ]
        }
    }

    /// The record of one append to the user `Path`, given the directory as
    /// appended and the type `reg query` read (`None` when there was no
    /// value): `PathEntry`, the directory exactly as appended; `PathType`,
    /// the type the value was written with; `PathCreated`, 1 when the append
    /// created the value, else 0. The uninstaller removes entries by name with
    /// or without a record; it reads `PathCreated` to decide whether a value
    /// its removal leaves empty is deleted (created) or kept (it existed).
    pub(super) fn path_record(appended: &str, read_kind: Option<&str>) -> [RegWrite; 3] {
        let (path_kind, created) = match read_kind {
            Some(kind) => (kind, "0"),
            None => (CREATED_PATH_KIND, "1"),
        };
        [
            RegWrite {
                name: "PathEntry",
                kind: "REG_SZ",
                data: appended.to_string(),
            },
            RegWrite {
                name: "PathType",
                kind: "REG_SZ",
                data: path_kind.to_string(),
            },
            RegWrite {
                name: "PathCreated",
                kind: "REG_DWORD",
                data: created.to_string(),
            },
        ]
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const DIR: &str = r"C:\Users\me\AppData\Local\chan\bin";

        /// The uninstaller's removal (`un.chanPathWithout` in
        /// `windows/installer-hooks.nsh`): every entry naming `dir` dropped,
        /// the rest joined with `;`.
        fn path_with_dir_removed(value: &str, dir: &str) -> String {
            value
                .split(';')
                .filter(|entry| !entry_names_dir(entry, dir))
                .collect::<Vec<_>>()
                .join(";")
        }

        #[test]
        fn path_append_is_idempotent_and_boundary_aware() {
            // Absent -> appended with a separator.
            assert_eq!(
                path_with_dir_appended(r"C:\Windows;C:\Windows\System32", DIR),
                Some(format!(r"C:\Windows;C:\Windows\System32;{DIR}"))
            );
            // Empty PATH -> just the dir.
            assert_eq!(path_with_dir_appended("", DIR), Some(DIR.to_string()));
            // Trailing ';' -> no doubled separator, and the value keeps its
            // trailing separator.
            assert_eq!(
                path_with_dir_appended(r"C:\Windows;", DIR),
                Some(format!(r"C:\Windows;{DIR};"))
            );
            // Already present (case-insensitive, trailing-slash tolerant) -> None.
            assert_eq!(
                path_with_dir_appended(r"c:\users\me\appdata\local\chan\bin\;C:\Windows", DIR),
                None
            );
        }

        #[test]
        fn an_entry_names_the_dir_in_the_spellings_the_append_accepts() {
            assert!(entry_names_dir(DIR, DIR));
            assert!(entry_names_dir(
                r"  c:\users\me\appdata\local\chan\bin\ ",
                DIR
            ));
            assert!(entry_names_dir(r"C:\Users\me\AppData\Local\chan\bin/", DIR));
            assert!(!entry_names_dir(
                r"C:\Users\me\AppData\Local\chan\bin2",
                DIR
            ));
            assert!(!entry_names_dir(r"C:\Users\me\AppData\Local\chan", DIR));
            assert!(!entry_names_dir("", DIR));
        }

        #[test]
        fn the_uninstallers_removal_gives_back_the_value_before_the_append() {
            for before in [
                "",
                ";",
                r"C:\Windows",
                r"C:\Windows;",
                "A;B",
                "A;;B",
                r"%USERPROFILE%\AppData\Local\Microsoft\WindowsApps;",
            ] {
                let after = path_with_dir_appended(before, DIR).expect("dir is absent");
                assert_eq!(path_with_dir_removed(&after, DIR), before, "after: {after}");
                // An entry the user adds behind the desktop's stays, and so
                // does the separator in front of it.
                if !before.is_empty() {
                    let edited = format!(r"{after};C:\keep-me");
                    assert_eq!(
                        path_with_dir_removed(&edited, DIR),
                        format!(r"{before};C:\keep-me"),
                        "edited: {edited}",
                    );
                }
            }
        }

        #[test]
        fn the_path_record_says_what_the_append_changed() {
            // No value before: the append created it, as REG_EXPAND_SZ.
            assert_eq!(
                path_record(DIR, None),
                [
                    RegWrite {
                        name: "PathEntry",
                        kind: "REG_SZ",
                        data: DIR.to_string(),
                    },
                    RegWrite {
                        name: "PathType",
                        kind: "REG_SZ",
                        data: "REG_EXPAND_SZ".to_string(),
                    },
                    RegWrite {
                        name: "PathCreated",
                        kind: "REG_DWORD",
                        data: "1".to_string(),
                    },
                ]
            );
            // A REG_SZ value before: it existed, and the append kept its type.
            let existed = path_record(DIR, Some("REG_SZ"));
            assert_eq!(existed[1].data, "REG_SZ");
            assert_eq!(existed[2].data, "0");
            // The entry is the directory exactly as appended.
            let spelled = r"C:\Users\Me\AppData\Local\chan\bin\";
            assert_eq!(path_record(spelled, Some("REG_EXPAND_SZ"))[0].data, spelled);
            // Each value replaces its namesake under the installer's key.
            assert_eq!(
                path_record(DIR, None)[2].reg_add_args(),
                [
                    "add",
                    r"HKCU\Software\chan\Chan",
                    "/v",
                    "PathCreated",
                    "/t",
                    "REG_DWORD",
                    "/d",
                    "1",
                    "/f"
                ],
            );
        }
    }
}

/// The NSIS uninstall hooks compile only in the Windows bundler, so their
/// shape is pinned here, on every host, from the files the bundle reads.
#[cfg(test)]
mod installer_hook_tests {
    use std::path::Path;

    #[test]
    fn registry_helpers_use_background_commands() {
        let shim = include_str!("cs_install.rs")
            .split_once("mod windows_shim {")
            .unwrap()
            .1
            .split_once("    #[cfg(test)]\n    mod tests {")
            .unwrap()
            .0;
        assert_eq!(
            shim.matches("chan_server::background_command(\"reg\")")
                .count(),
            4
        );
        assert!(!shim.contains("Command::new("));
        assert!(!shim.contains(".creation_flags("));
    }

    fn manifest_file(relative: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    }

    fn configured_hooks(config: &str) -> String {
        let value: serde_json::Value =
            serde_json::from_str(&manifest_file(config)).expect("parse the config");
        value["bundle"]["windows"]["nsis"]["installerHooks"]
            .as_str()
            .unwrap_or_else(|| panic!("{config} names no bundle.windows.nsis.installerHooks"))
            .to_string()
    }

    fn hooks() -> String {
        manifest_file(&configured_hooks("tauri.windows.conf.json"))
    }

    /// Each `!macro NAME ... !macroend` block: the name and the body lines.
    fn macros(nsh: &str) -> Vec<(String, Vec<String>)> {
        let mut found = Vec::new();
        let mut open: Option<(String, Vec<String>)> = None;
        for line in nsh.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("!macro ") {
                let name = rest.split_whitespace().next().unwrap_or_default();
                open = Some((name.to_string(), Vec::new()));
            } else if line == "!macroend" {
                found.extend(open.take());
            } else if let Some((_, body)) = open.as_mut() {
                body.push(line.to_string());
            }
        }
        found
    }

    /// The statements of a body: blank lines and whole-line comments dropped.
    fn statements(body: &[String]) -> Vec<&str> {
        body.iter()
            .map(String::as_str)
            .filter(|line| !line.is_empty() && !line.starts_with(';') && !line.starts_with('#'))
            .collect()
    }

    /// The conditions the line containing `needle` runs under, outermost
    /// first: each open `${If}` block's condition joined with its `${AndIf}`
    /// terms. A block past `${Else}`, widened by `${OrIf}`, or opened by a
    /// negation counts as no condition.
    fn conditions_at(body: &[String], needle: &str) -> Vec<String> {
        let mut open: Vec<Option<String>> = Vec::new();
        for line in statements(body) {
            if line.contains(needle) {
                return open.into_iter().flatten().collect();
            }
            if let Some(condition) = line.strip_prefix("${If}") {
                open.push(Some(condition.trim().to_string()));
            } else if line.starts_with("${IfNot}") || line.starts_with("${Unless}") {
                open.push(None);
            } else if let Some(term) = line.strip_prefix("${AndIf}") {
                if let Some(Some(condition)) = open.last_mut() {
                    condition.push_str(" && ");
                    condition.push_str(term.trim());
                }
            } else if line.starts_with("${OrIf}") || line.starts_with("${Else") {
                if let Some(top) = open.last_mut() {
                    *top = None;
                }
            } else if line.starts_with("${EndIf}") || line.starts_with("${EndUnless}") {
                open.pop();
            }
        }
        panic!("no statement contains {needle}");
    }

    #[test]
    fn both_windows_configs_name_the_same_hook_file() {
        let release = configured_hooks("tauri.windows.conf.json");
        let ci = configured_hooks("tauri.ci.windows.conf.json");
        assert_eq!(release, ci);
        // The bundler resolves the path against desktop/src-tauri.
        assert!(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(&release)
                .is_file(),
            "{release} is not a file"
        );
    }

    #[test]
    fn the_hooks_are_uninstall_macros_that_do_nothing_on_an_update() {
        let nsh = hooks();
        let all = macros(&nsh);
        let mut hooks: Vec<&str> = all
            .iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| name.starts_with("NSIS_HOOK_"))
            .collect();
        hooks.sort_unstable();
        assert_eq!(hooks, ["NSIS_HOOK_POSTUNINSTALL", "NSIS_HOOK_PREUNINSTALL"]);
        for (name, body) in all
            .iter()
            .filter(|(name, _)| name.starts_with("NSIS_HOOK_"))
        {
            // Every statement sits inside one `${If} $UpdateMode <> 1` block:
            // the self-updater's `/UPDATE` uninstall keeps everything.
            let statements = statements(body);
            assert_eq!(
                statements.first(),
                Some(&"${If} $UpdateMode <> 1"),
                "{name}"
            );
            assert_eq!(statements.last(), Some(&"${EndIf}"), "{name}");
            let mut depth = 0usize;
            for (i, line) in statements.iter().enumerate() {
                if line.starts_with("${If}") || line.starts_with("${IfNot}") {
                    depth += 1;
                } else if line.starts_with("${EndIf}") {
                    depth = depth
                        .checked_sub(1)
                        .unwrap_or_else(|| panic!("{name}: an unmatched EndIf at line {i}"));
                    assert!(
                        depth > 0 || i == statements.len() - 1,
                        "{name}: a statement after line {i} runs outside the update guard"
                    );
                }
            }
        }
    }

    #[test]
    fn run_locks_are_removed_only_from_a_plain_directory() {
        let nsh = hooks();
        let (_, post) = macros(&nsh)
            .into_iter()
            .find(|(name, _)| name == "NSIS_HOOK_POSTUNINSTALL")
            .expect("the post-uninstall hook");
        let statements = statements(&post);
        let guarded_cleanup = [
            r#"System::Call 'kernel32::GetFileAttributesW(w "$LOCALAPPDATA\chan\run") i .R0'"#,
            "IntOp $R1 $R0 & 0x410",
            "${If} $R0 <> -1",
            "${AndIf} $R1 = 0x10",
            r#"Delete "$LOCALAPPDATA\chan\run\*.lock""#,
            r#"RMDir "$LOCALAPPDATA\chan\run""#,
            "${EndIf}",
        ];
        assert!(
            statements
                .windows(guarded_cleanup.len())
                .any(|lines| lines == guarded_cleanup),
            "the run directory cleanup must reject missing paths, files and reparse points"
        );
        for statement in &guarded_cleanup[4..6] {
            assert_eq!(
                statements.iter().filter(|line| *line == statement).count(),
                1,
                "{statement} must occur only inside the directory guard"
            );
            assert!(
                conditions_at(&post, statement)
                    .iter()
                    .any(|condition| condition == "$UpdateMode <> 1"),
                "{statement} must not run during an update"
            );
        }
    }

    #[test]
    fn the_hooks_remove_state_only_with_the_state_choice_and_show_nothing() {
        let nsh = hooks();
        let (_, post) = macros(&nsh)
            .into_iter()
            .find(|(name, _)| name == "NSIS_HOOK_POSTUNINSTALL")
            .expect("the post-uninstall hook");
        let conditions = conditions_at(&post, r"$PROFILE\.chan");
        assert!(
            conditions.iter().any(|c| c == "$UpdateMode <> 1"),
            "{conditions:?}"
        );
        assert!(
            conditions
                .iter()
                .any(|c| c == "$DeleteAppDataCheckboxState = 1"),
            "the chan home is removed outside the state choice: {conditions:?}"
        );
        // `/PURGE` makes the state choice, and only outside an update.
        let (_, pre) = macros(&nsh)
            .into_iter()
            .find(|(name, _)| name == "NSIS_HOOK_PREUNINSTALL")
            .expect("the pre-uninstall hook");
        assert!(
            statements(&pre).contains(&r#"${GetOptions} $CMDLINE "/PURGE" $R0"#),
            "{pre:?}"
        );
        let conditions = conditions_at(&pre, "StrCpy $DeleteAppDataCheckboxState 1");
        assert!(
            conditions.iter().any(|c| c == "$UpdateMode <> 1"),
            "{conditions:?}"
        );
        // A silent uninstall stays silent and exits 0, and the hooks stay in
        // the current user's hive.
        assert!(!nsh.to_lowercase().contains("messagebox"));
        assert!(!nsh.contains("HKLM"));
    }
}

/// Other non-unix platforms (none ship today): no shim mechanism, nothing to
/// install.
#[cfg(not(any(unix, windows)))]
pub fn install_bin_shims() -> std::io::Result<u32> {
    Ok(0)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The Linux desktop entries run `chan-files`, `chan-edit` and
    /// `chan-term` by name, so an install the packages do not link gets each
    /// name beside `chan` and `cs`, as a wrapper pinning its `argv[0]` or a
    /// link to the binary.
    #[test]
    fn every_install_writes_the_entry_names_beside_chan_and_cs() {
        assert_eq!(
            &SHIM_NAMES[..],
            &["chan", "cs", "chan-files", "chan-edit", "chan-term"][..]
        );
        let wrappers = tempfile::tempdir().unwrap();
        let appimage = InstallKind::AppImage(PathBuf::from("/opt/Chan.AppImage"));
        let links = tempfile::tempdir().unwrap();
        let target = PathBuf::from("/usr/bin/chan-desktop");
        let system = InstallKind::Symlink(target.clone());
        for name in SHIM_NAMES {
            assert!(
                install_one(&appimage, wrappers.path(), name).unwrap(),
                "{name}"
            );
            assert!(
                std::fs::read_to_string(wrappers.path().join(name))
                    .unwrap()
                    .contains(&format!("exec -a {name} '/opt/Chan.AppImage' \"$@\"")),
                "{name}"
            );
            assert!(install_one(&system, links.path(), name).unwrap(), "{name}");
            assert_eq!(std::fs::read_link(links.path().join(name)).unwrap(), target);
        }
    }

    #[test]
    fn appimage_install_replaces_sibling_wrapper_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let kind = InstallKind::AppImage(PathBuf::from("/opt/Chan.AppImage"));
        assert!(install_one(&kind, dir.path(), "chan").unwrap());
        std::os::unix::fs::symlink("chan", dir.path().join("cs")).unwrap();
        assert!(install_one(&kind, dir.path(), "cs").unwrap());
        assert!(std::fs::read_to_string(dir.path().join("chan"))
            .unwrap()
            .contains("exec -a chan "));
        assert!(dir.path().join("cs").symlink_metadata().unwrap().is_file());
        assert!(std::fs::read_to_string(dir.path().join("cs"))
            .unwrap()
            .contains("exec -a cs "));
    }

    #[test]
    fn appimage_install_preserves_foreign_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let kind = InstallKind::AppImage(PathBuf::from("/opt/Chan.AppImage"));
        for (target, content) in [
            (
                dir.path().join("foreign"),
                "#!/bin/sh\necho foreign\n".to_string(),
            ),
            (
                outside.path().join("wrapper"),
                wrapper_script("chan", Path::new("/old.AppImage")),
            ),
        ] {
            std::fs::write(&target, &content).unwrap();
            let link = dir.path().join("cs");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(!install_one(&kind, dir.path(), "cs").unwrap());
            assert_eq!(std::fs::read_link(&link).unwrap(), target);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
            std::fs::remove_file(link).unwrap();
        }
    }

    #[test]
    fn appimage_install_replaces_live_wrapper_with_executable_file() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chan");
        let old = wrapper_script("chan", Path::new("/old.AppImage"));
        std::fs::write(&path, &old).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut live = std::fs::File::open(&path).unwrap();
        let kind = InstallKind::AppImage(PathBuf::from("/new.AppImage"));
        assert!(install_one(&kind, dir.path(), "chan").unwrap());
        let mut still_old = String::new();
        live.read_to_string(&mut still_old).unwrap();
        assert_eq!(still_old, old);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            wrapper_script("chan", Path::new("/new.AppImage"))
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(install_one(&kind, dir.path(), "chan").unwrap());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!install_one(&kind, dir.path(), "chan").unwrap());
    }

    #[test]
    fn classify_appimage_takes_precedence() {
        let appimage = PathBuf::from("/home/u/Chan.AppImage");
        // Even with a plausible exe, $APPIMAGE wins.
        assert_eq!(
            classify_install(
                Some(appimage.clone()),
                Some(PathBuf::from("/usr/bin/chan-desktop"))
            ),
            InstallKind::AppImage(appimage)
        );
    }

    #[test]
    fn classify_macos_app_bundle_is_symlink() {
        let exe = PathBuf::from("/Applications/Chan.app/Contents/MacOS/chan-desktop");
        assert_eq!(
            classify_install(None, Some(exe.clone())),
            InstallKind::Symlink(exe)
        );
    }

    #[test]
    fn classify_linux_system_install_is_symlink() {
        let exe = PathBuf::from("/usr/bin/chan-desktop");
        assert_eq!(
            classify_install(None, Some(exe.clone())),
            InstallKind::Symlink(exe)
        );
    }

    #[test]
    fn classify_dev_build_is_none() {
        // A cargo target dir is neither an .app bundle nor a /usr install.
        assert_eq!(
            classify_install(
                None,
                Some(PathBuf::from("/home/u/chan/target/debug/chan-desktop"))
            ),
            InstallKind::None
        );
        assert_eq!(classify_install(None, None), InstallKind::None);
    }

    #[test]
    fn classify_nix_store_install_is_none() {
        // The package output already contains chan/cs symlinks. Never create
        // mutable ~/.local/bin shims pointing into a particular store path.
        assert_eq!(
            classify_install(
                None,
                Some(PathBuf::from(
                    "/nix/store/abc123-chan-desktop-0.81.0/bin/chan-desktop"
                ))
            ),
            InstallKind::None
        );
    }

    #[test]
    fn wrapper_script_pins_argv0_and_quotes_path() {
        let s = wrapper_script("chan", Path::new("/home/u/Apps/Chan x86_64.AppImage"));
        assert!(s.starts_with("#!/usr/bin/env bash\n"));
        assert!(s.contains(WRAPPER_MARKER));
        // argv[0] forced to the name, AppImage path single-quoted (space-safe).
        assert!(s.contains("exec -a chan '/home/u/Apps/Chan x86_64.AppImage' \"$@\""));
        // The caller's directory is recorded before the exec: the AppImage's
        // AppRun chdirs the process into the mount, and this record is what
        // `restore_caller_cwd` moves back to.
        assert!(s.contains(&format!("export {CALLER_PWD_ENV}=\"$PWD\"\n")));
        // And before the exec, or it never runs.
        assert!(
            s.find("export CHAN_CALLER_PWD").unwrap() < s.find("exec -a").unwrap(),
            "the export must precede the exec"
        );
        // The same target produces a distinct script per name.
        let cs = wrapper_script("cs", Path::new("/home/u/Apps/Chan x86_64.AppImage"));
        assert!(cs.contains("exec -a cs '/home/u/Apps/Chan x86_64.AppImage' \"$@\""));
        assert_ne!(s, cs);
    }

    #[test]
    fn caller_cwd_restores_only_absolute_records_inside_an_appimage() {
        let appimage = Some(PathBuf::from("/home/u/Chan.AppImage"));
        // The normal case: shim recorded an absolute caller directory.
        assert_eq!(
            caller_cwd_to_restore(appimage.clone(), Some("/home/u/project".into())),
            Some(PathBuf::from("/home/u/project"))
        );
        // Outside an AppImage nothing displaced the process; a leaked record
        // (e.g. inherited through a desktop-spawned terminal on a deb/rpm
        // install) must not chdir anything.
        assert_eq!(
            caller_cwd_to_restore(None, Some("/home/u/project".into())),
            None
        );
        // No record: the AppImage was launched directly, not through a shim.
        assert_eq!(caller_cwd_to_restore(appimage.clone(), None), None);
        // A relative record could only re-resolve against the mount.
        assert_eq!(
            caller_cwd_to_restore(appimage, Some("project".into())),
            None
        );
    }

    #[test]
    fn shell_single_quote_escapes_embedded_quote() {
        assert_eq!(shell_single_quote(Path::new("/a/b")), "'/a/b'");
        assert_eq!(
            shell_single_quote(Path::new("/it's/here")),
            "'/it'\\''s/here'"
        );
    }

    #[test]
    fn wrapper_plan_writes_when_absent_and_skips_foreign() {
        let appimage = Path::new("/home/u/Chan.AppImage");
        assert!(matches!(
            plan_wrapper("cs", appimage, None),
            WrapperPlan::Write(_)
        ));
        // No marker -> someone else's cs. Hands off.
        let foreign = "#!/bin/sh\nexec /usr/local/bin/chan shell \"$@\"\n";
        assert_eq!(
            plan_wrapper("cs", appimage, Some(foreign)),
            WrapperPlan::Skip
        );
    }

    #[test]
    fn wrapper_plan_skips_current_and_rewrites_stale() {
        let appimage = Path::new("/home/u/Chan.AppImage");
        let current = wrapper_script("cs", appimage);
        assert_eq!(
            plan_wrapper("cs", appimage, Some(&current)),
            WrapperPlan::Skip
        );
        // Our wrapper, but the AppImage moved -> rewrite.
        let stale = wrapper_script("cs", Path::new("/old/Chan.AppImage"));
        assert!(matches!(
            plan_wrapper("cs", appimage, Some(&stale)),
            WrapperPlan::Write(_)
        ));
        // Our wrapper at the SAME path, but an older template without the
        // caller-cwd export -> rewrite, so an existing install picks the
        // export up on the next launch.
        let older_template = format!(
            "#!/usr/bin/env bash\n{WRAPPER_MARKER}\n# Re-exec the chan-desktop AppImage as `cs`.\nexec -a cs '/home/u/Chan.AppImage' \"$@\"\n"
        );
        assert!(matches!(
            plan_wrapper("cs", appimage, Some(&older_template)),
            WrapperPlan::Write(_)
        ));
    }

    #[test]
    fn wrapper_plan_recognizes_an_older_marker_as_ours() {
        // A wrapper written by an earlier chan-desktop (different marker text)
        // is still ours to refresh, not orphaned as foreign.
        let appimage = Path::new("/home/u/Chan.AppImage");
        let old = "#!/usr/bin/env bash\n# chan-desktop cs wrapper\nexec -a cs '/old/Chan.AppImage' \"$@\"\n";
        assert!(matches!(
            plan_wrapper("cs", appimage, Some(old)),
            WrapperPlan::Write(_)
        ));
    }

    #[test]
    fn symlink_plan_links_when_absent() {
        let target = Path::new("/Applications/Chan.app/Contents/MacOS/chan-desktop");
        assert_eq!(plan_symlink(target, &Observed::Absent), SymAction::Link);
    }

    #[test]
    fn symlink_plan_skips_current_and_foreign_file() {
        let target = Path::new("/usr/bin/chan-desktop");
        assert_eq!(
            plan_symlink(target, &Observed::SymlinkTo(target.to_path_buf())),
            SymAction::Skip
        );
        // A real file (a user's standalone `chan` binary) is never clobbered.
        assert_eq!(plan_symlink(target, &Observed::NonSymlink), SymAction::Skip);
    }

    #[test]
    fn symlink_plan_relinks_our_stale_link_but_leaves_a_user_link() {
        let target = Path::new("/Applications/Chan.app/Contents/MacOS/chan-desktop");
        // Our own link, now stale (the .app moved) -> re-point.
        let stale = Observed::SymlinkTo(PathBuf::from("/old/Chan.app/Contents/MacOS/chan-desktop"));
        assert_eq!(plan_symlink(target, &stale), SymAction::Relink);
        // A user's `cs -> chan` (a standalone install) is foreign -> leave it.
        let user = Observed::SymlinkTo(PathBuf::from("/home/u/.local/bin/chan"));
        assert_eq!(plan_symlink(target, &user), SymAction::Skip);
    }
}
