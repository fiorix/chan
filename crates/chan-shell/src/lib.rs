//! `chan-shell`: the `cs` control-socket client, shared by the `chan`
//! binary and `chan-desktop` so desktop users get `cs` (and the MCP
//! discovery it carries) without a separate `chan` install.
//!
//! Two layers:
//!
//!   - The WIRE types ([`ControlRequest`] / [`ControlResponse`]) are
//!     always compiled (serde only). chan-server depends on chan-shell
//!     with `default-features = false` so the client and server use the same
//!     definitions.
//!   - The `client` feature (default) adds the clap surface
//!     ([`ShellAction`] / [`TerminalAction`]), the [`dispatch`] entry, the
//!     control transport, and the agent [`SubmitAgent`] submit map. The
//!     `chan` / `chan-desktop` binaries enable it; chan-server does not.

#[cfg(unix)]
mod control_dir;
mod window_title;
mod wire;
#[cfg(unix)]
pub use control_dir::{
    control_socket_fallback_dir_at, effective_uid, ensure_control_socket_dir,
    validate_control_socket_dir, validate_control_socket_node,
};
pub use window_title::captioned_window_title;
pub use wire::{
    ControlRequest, ControlResponse, Identity, PaneOp, PaneSide, PastePrefer, ServeKind, SplitDir,
    SurveyReply, SurveySpec, TabDestination, TeamOp, TermWriteSubmit, TunnelSpecRequest,
    GRAPH_LINK_PREFIX, MAX_CLIPBOARD_BYTES, MAX_CONTROL_REQUEST_BYTES, MAX_TERMINAL_WRITE_BYTES,
};

#[cfg(feature = "client")]
mod cli;
#[cfg(feature = "client")]
mod control;
// Long-form `cs` help, as consts. Client-gated with the clap surface it
// feeds, so chan-server does not link a few hundred KB of manual text.
#[cfg(feature = "client")]
mod help;
#[cfg(feature = "client")]
mod program_status;
#[cfg(feature = "client")]
pub use program_status::write_program_status;
// Named exit codes for the client (the `cs terminal survey --timeout` 124
// path) and the typed error that carries one. Client-only: the server links
// the wire types without it.
#[cfg(feature = "client")]
mod exit_code;
// The submit map is always compiled (serde-free, clap-free): chan-server's
// server-side team spawner reads the agent submit chords without pulling the
// `client` feature (clap). Only the `ValueEnum` parse impl for the
// `--submit` flag is `client`-gated, inside the module.
mod submit;

#[cfg(feature = "client")]
pub use cli::{
    dispatch, parse_cs, render_workspace_search_markdown, run_cs, CsCli, DumpSkillArgs,
    ShellAction, TabDestinationArgs, TerminalAction, WorkspaceSearchArgs,
};
#[cfg(feature = "client")]
pub use control::{
    absolutize, send_control_request, socket_identity, stable_control_socket_candidates, OpenEnv,
};
pub use submit::{
    apply_submit_chord, plan_submitted_input, set_chord_overrides, splits_submit_chord,
    submit_chord_bytes, submit_writes, submitted_body_bytes, PtyInputPlan, ResolvedSubmit,
    SubmitAgent, SubmitTemplateSource,
};

/// Whether this process was invoked through a `cs` name (a `cs -> chan`
/// symlink on PATH, or chan-desktop launched as `cs`). Both `chan`'s
/// `parse_cli` and chan-desktop's entry use this so the `cs` alias
/// detection is defined once; a match routes the argv into [`parse_cs`] /
/// [`run_cs`]. The file stem comparison ignores any directory and
/// extension, so `/usr/local/bin/cs` and a bare `cs` both match.
#[cfg(feature = "client")]
pub fn invoked_as_cs(arg0: &std::ffi::OsStr) -> bool {
    invoked_as(arg0, "cs")
}

/// Whether this process was invoked through a `chan` name. chan-desktop
/// dispatches the `chan` CLI in-process (`chan::run(.., Personality::Desktop)`)
/// when launched through a `~/.local/bin/chan` shim, exactly as it already
/// does for `cs`. The same file-stem rule as [`invoked_as_cs`] applies, so a
/// real symlink, an AppImage wrapper, and a bare `chan` all match.
#[cfg(feature = "client")]
pub fn invoked_as_chan(arg0: &std::ffi::OsStr) -> bool {
    invoked_as(arg0, "chan")
}

/// Shared file-stem comparison behind [`invoked_as_cs`] / [`invoked_as_chan`]:
/// ignore any directory and extension so `/usr/local/bin/<name>` and a bare
/// `<name>` both match.
#[cfg(feature = "client")]
fn invoked_as(arg0: &std::ffi::OsStr, name: &str) -> bool {
    std::path::Path::new(arg0)
        .file_stem()
        .map(|stem| stem == name)
        .unwrap_or(false)
}

/// The name this process was invoked as, for the `cs` / `chan` stem checks.
///
/// Prefers the `$ARGV0` that names this process ([`shim_argv0`]) over
/// `argv[0]`. On a packaged Linux AppImage, linuxdeploy's `AppRun` re-execs
/// the inner binary WITHOUT preserving `argv[0]`, so
/// `std::env::args_os().next()` is the inner binary path -- not the `cs` /
/// `chan` the user invoked through an `exec -a <name> "$APPIMAGE"` shim. The
/// type-2 AppImage runtime instead exports that `exec -a` name as `$ARGV0`, so
/// reading it recovers the intended stem. Everywhere else off Windows this is
/// just `argv[0]`.
///
/// Only the STEM matters to callers ([`invoked_as_cs`] / [`invoked_as_chan`]);
/// the args you actually parse should still come from `std::env::args_os()`
/// (clap ignores the program-name slot).
#[cfg(feature = "client")]
pub fn invoked_arg0() -> std::ffi::OsString {
    resolve_arg0(shim_argv0(), || {
        std::env::args_os().next().unwrap_or_default()
    })
}

/// The `$ARGV0` that names this process, or `None` when it names none.
///
/// `$ARGV0` carries a name on two routes. On Linux the type-2 AppImage
/// runtime exports the `argv[0]` it was run with, which the `exec -a <name>
/// "$APPIMAGE"` shims choose, because `AppRun` runs the inner binary without
/// it. On Windows the `.cmd` and POSIX shims set it, because Windows has no
/// `exec -a` and no symlink a shim could name the binary by.
///
/// Off Windows the runtime exports `$ARGV0` for every process it starts, and a
/// shell inside some other application's AppImage hands it to every command
/// run there, a chan installed from a package among them. So there a
/// non-empty value names this process only when this process runs from the
/// mount (or extract-and-run directory) of the AppImage that set it: `$APPDIR`
/// is set and non-empty and this executable lies under it, both compared
/// canonical. Anywhere else `argv[0]` names the process, as a package's
/// symlinks and bash's `exec -a` set it. On Windows any non-empty value names
/// it: the shims are the only route a name has there, and no AppImage runtime
/// exists to export another one. The decision is the pure `shim_argv0_of`.
#[cfg(feature = "client")]
pub fn shim_argv0() -> Option<std::ffi::OsString> {
    shim_argv0_of(
        std::env::var_os("ARGV0"),
        std::env::var_os("APPDIR"),
        std::env::current_exe().ok(),
        cfg!(windows),
    )
}

/// [`shim_argv0`] over the values it reads: `argv0`, the `$APPDIR` beside it,
/// the process's executable, and whether the process runs on Windows, an
/// argument so each platform's rule is tested on every host. Both paths are
/// canonicalised before the executable is matched under `appdir` by path
/// component, so neither a link nor a `..` in either spelling decides (the
/// runtime names its mount under `$TMPDIR` as given, so through a link when
/// `$TMPDIR` is one), and a mount whose name merely starts with `appdir`'s is
/// another mount. When either path cannot be canonicalised the value names
/// nothing: the mount a running executable lies under always can be.
#[cfg(feature = "client")]
fn shim_argv0_of(
    argv0: Option<std::ffi::OsString>,
    appdir: Option<std::ffi::OsString>,
    exe: Option<std::path::PathBuf>,
    windows: bool,
) -> Option<std::ffi::OsString> {
    let argv0 = argv0.filter(|value| !value.is_empty())?;
    if windows {
        return Some(argv0);
    }
    let appdir = appdir.filter(|value| !value.is_empty())?;
    let appdir = std::path::Path::new(&appdir).canonicalize().ok()?;
    let exe = exe?.canonicalize().ok()?;
    exe.starts_with(&appdir).then_some(argv0)
}

/// Resolve the effective invocation name from an optional name and a
/// caller-provided fallback.
///
/// `argv0_env` is the `$ARGV0` that names the process, as [`shim_argv0`]
/// reads it, or a name the caller already resolved. A non-empty one is
/// authoritative and the fallback is not evaluated.
/// An absent or empty value evaluates `fallback` once. Keeping the fallback in
/// the caller lets parsers honor their own argument source instead of reaching
/// into the process environment.
#[cfg(feature = "client")]
pub fn resolve_arg0<F>(argv0_env: Option<std::ffi::OsString>, fallback: F) -> std::ffi::OsString
where
    F: FnOnce() -> std::ffi::OsString,
{
    match argv0_env {
        Some(v) if !v.is_empty() => v,
        _ => fallback(),
    }
}

#[cfg(all(test, feature = "client"))]
mod arg0_tests {
    use super::{invoked_as_chan, invoked_as_cs, resolve_arg0, shim_argv0_of};
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};

    /// Real directories under the temp dir, because the rule compares
    /// canonical paths; removed when the test ends.
    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("chan-shell-argv0-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("create the test tree");
            Self(root)
        }

        /// The directory `rel` under the tree, created.
        fn dir(&self, rel: &str) -> PathBuf {
            let dir = self.0.join(rel);
            std::fs::create_dir_all(&dir).expect("create a test directory");
            dir
        }

        /// An empty file `rel` under the tree, created with its parents.
        fn file(&self, rel: &str) -> PathBuf {
            let file = self.0.join(rel);
            let parent = file.parent().expect("a test file has a parent");
            std::fs::create_dir_all(parent).expect("create a test file's parent");
            std::fs::write(&file, b"").expect("create a test file");
            file
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The name [`super::invoked_arg0`] resolves off Windows for a process
    /// with this `ARGV0`, this `APPDIR`, this executable and this `argv[0]`.
    fn resolved(argv0: &str, appdir: Option<&Path>, exe: &Path, fallback: &str) -> OsString {
        resolved_on(false, argv0, appdir, exe, fallback)
    }

    /// [`resolved`] on Windows (`windows`) or off it.
    fn resolved_on(
        windows: bool,
        argv0: &str,
        appdir: Option<&Path>,
        exe: &Path,
        fallback: &str,
    ) -> OsString {
        resolve_arg0(
            shim_argv0_of(
                Some(OsString::from(argv0)),
                appdir.map(|dir| dir.as_os_str().to_os_string()),
                Some(exe.to_path_buf()),
                windows,
            ),
            || OsString::from(fallback),
        )
    }

    /// The deb's `chan-term` run in another AppImage's shell: that image's
    /// runtime exported `ARGV0` and `APPDIR` for its own process, and this
    /// executable runs from outside that mount, so `argv[0]` names it.
    #[cfg(not(windows))]
    #[test]
    fn another_appimages_argv0_does_not_name_a_process_off_its_mount() {
        let tree = Tree::new("other");
        let appdir = tree.dir("tmp/.mount_OtherXYZ");
        let exe = tree.file("usr/bin/chan-desktop");
        assert_eq!(
            resolved("/x/Other.AppImage", Some(&appdir), &exe, "chan-term"),
            "chan-term"
        );
    }

    /// chan's own shim, `exec -a chan "$APPIMAGE"`: the runtime exports
    /// `ARGV0=chan` and names its mount in `APPDIR`, and `AppRun` runs the
    /// inner binary from that mount without the shim's `argv[0]`.
    #[cfg(not(windows))]
    #[test]
    fn argv0_names_a_process_that_runs_from_appdir() {
        let tree = Tree::new("own");
        let appdir = tree.dir("tmp/.mount_ChanXYZ");
        let exe = tree.file("tmp/.mount_ChanXYZ/usr/bin/chan-desktop");
        let inner = exe.to_str().expect("a UTF-8 test path");
        assert_eq!(resolved("chan", Some(&appdir), &exe, inner), "chan");
    }

    /// No AppImage runs a process whose `APPDIR` is absent or empty, so an
    /// `ARGV0` there names nothing: a package's own `chan-term`, given one
    /// some shell left behind, is named by `argv[0]`.
    #[cfg(not(windows))]
    #[test]
    fn argv0_without_appdir_names_nothing() {
        let tree = Tree::new("noappdir");
        let exe = tree.file("usr/bin/chan-desktop");
        for appdir in [None, Some(Path::new(""))] {
            assert_eq!(
                resolved("chan-term", appdir, &exe, "/usr/bin/chan-desktop"),
                "/usr/bin/chan-desktop",
                "APPDIR {appdir:?}"
            );
        }
    }

    /// A mount whose name only starts with `APPDIR`'s is another mount: the
    /// executable is matched against `APPDIR` by path component.
    #[cfg(not(windows))]
    #[test]
    fn a_mount_named_with_appdirs_prefix_is_another_mount() {
        let tree = Tree::new("prefix");
        let appdir = tree.dir("tmp/.mount_ChanXYZ");
        let exe = tree.file("tmp/.mount_ChanXYZ2/usr/bin/chan-desktop");
        assert_eq!(
            resolved("chan", Some(&appdir), &exe, "chan-term"),
            "chan-term"
        );
    }

    /// Neither spelling decides. `APPDIR` through a link or a `..` still
    /// names the mount the executable runs from, as the runtime names one
    /// under a `TMPDIR` that is a link; an executable spelled inside the mount
    /// through a link or a `..` that leaves it runs from outside.
    #[cfg(unix)]
    #[test]
    fn appdir_and_the_executable_compare_canonical() {
        let tree = Tree::new("spelling");
        let appdir = tree.dir("tmp/.mount_ChanXYZ");
        let exe = tree.file("tmp/.mount_ChanXYZ/usr/bin/chan-desktop");
        std::os::unix::fs::symlink(tree.0.join("tmp"), tree.0.join("tmplink"))
            .expect("link the temp dir");
        tree.dir("tmp/.mount_ChanXYZ2");
        for spelling in [
            tree.0.join("tmplink/.mount_ChanXYZ"),
            tree.0.join("tmp/.mount_ChanXYZ2/../.mount_ChanXYZ"),
        ] {
            assert_eq!(
                resolved("chan", Some(&spelling), &exe, "chan-term"),
                "chan",
                "APPDIR {}",
                spelling.display()
            );
        }
        let outside = tree.file("usr/bin/chan-desktop");
        let escape = appdir.join("usr/bin/escape");
        std::os::unix::fs::symlink(&outside, &escape).expect("link out of the mount");
        let dotted = appdir.join("../../usr/bin/chan-desktop");
        for spelling in [escape, dotted] {
            assert_eq!(
                resolved("chan", Some(&appdir), &spelling, "chan-term"),
                "chan-term",
                "executable {}",
                spelling.display()
            );
        }
    }

    /// An `APPDIR` that does not exist names no mount, so the value names
    /// nothing for an executable elsewhere.
    #[cfg(not(windows))]
    #[test]
    fn a_missing_appdir_names_nothing() {
        let tree = Tree::new("goneappdir");
        let appdir = tree.0.join("tmp/.mount_ChanGone");
        let exe = tree.file("usr/bin/chan-desktop");
        assert_eq!(
            resolved("chan", Some(&appdir), &exe, "chan-term"),
            "chan-term"
        );
    }

    /// An executable that does not exist cannot be canonicalised, so the
    /// value names nothing for it even when it is spelled under `APPDIR`:
    /// under an `APPDIR` that exists, spelled under its canonical path so
    /// only the executable's own canonicalisation can refuse it, and under
    /// one that does not exist either.
    #[cfg(not(windows))]
    #[test]
    fn a_missing_executable_names_nothing() {
        let tree = Tree::new("goneexe");
        let mount = tree.dir("tmp/.mount_ChanXYZ");
        let canonical = mount.canonicalize().expect("canonicalise the mount");
        let gone = tree.0.join("tmp/.mount_ChanGone");
        for (appdir, exe) in [
            (&mount, canonical.join("usr/bin/chan-desktop")),
            (&gone, gone.join("usr/bin/chan-desktop")),
        ] {
            assert_eq!(
                resolved("chan", Some(appdir), &exe, "chan-term"),
                "chan-term",
                "APPDIR {} executable {}",
                appdir.display(),
                exe.display()
            );
        }
    }

    /// With no executable to place, the value names nothing, even beside an
    /// `APPDIR` that exists.
    #[cfg(not(windows))]
    #[test]
    fn no_executable_names_nothing() {
        let tree = Tree::new("noexe");
        let appdir = tree.dir("tmp/.mount_ChanXYZ");
        assert_eq!(
            shim_argv0_of(
                Some(OsString::from("chan")),
                Some(appdir.into_os_string()),
                None,
                false
            ),
            None
        );
    }

    /// An absent or empty `ARGV0` names nothing on either platform, even from
    /// the mount.
    #[test]
    fn an_absent_or_empty_argv0_names_nothing() {
        let tree = Tree::new("empty");
        let appdir = tree.dir("tmp/.mount_ChanXYZ");
        let exe = tree.file("tmp/.mount_ChanXYZ/usr/bin/chan-desktop");
        for argv0 in [None, Some(OsString::new())] {
            for windows in [false, true] {
                assert_eq!(
                    shim_argv0_of(
                        argv0.clone(),
                        Some(appdir.clone().into()),
                        Some(exe.clone()),
                        windows
                    ),
                    None,
                    "windows {windows}"
                );
            }
        }
    }

    /// Windows: the `.cmd` and POSIX shims name the process in `ARGV0`,
    /// since Windows has no `exec -a` and no symlink a shim could name it
    /// by, and no AppImage exists there to export one; any `APPDIR` and the
    /// executable's place are not consulted.
    #[test]
    fn a_windows_shims_argv0_names_the_process() {
        let exe = Path::new(r"C:\Program Files\Chan\chan-desktop.exe");
        let elsewhere = Path::new(r"C:\Users\u\AppData\Local\Temp\.mount_OtherXYZ");
        for appdir in [None, Some(elsewhere)] {
            assert_eq!(
                resolved_on(true, "cs", appdir, exe, r"C:\x\chan-desktop.exe"),
                "cs"
            );
        }
    }

    #[test]
    fn resolve_arg0_prefers_nonempty_argv0_env() {
        // AppImage `exec -a cs "$APPIMAGE"`: the runtime exports $ARGV0=cs even
        // though argv[0] is the inner binary path. The stem must resolve to cs.
        let resolved = resolve_arg0(Some(OsString::from("cs")), || {
            OsString::from("/tmp/.mount_ChanXX/usr/bin/chan-desktop")
        });
        assert_eq!(resolved, OsString::from("cs"));
        assert!(invoked_as_cs(&resolved));
        assert!(!invoked_as_chan(&resolved));

        let resolved = resolve_arg0(Some(OsString::from("chan")), || {
            OsString::from("/tmp/.mount_ChanXX/usr/bin/chan-desktop")
        });
        assert!(invoked_as_chan(&resolved));
    }

    #[test]
    fn resolve_arg0_falls_back_when_argv0_env_absent_or_empty() {
        // Off an AppImage: $ARGV0 unset → argv[0] (here a `cs` symlink).
        assert_eq!(
            resolve_arg0(None, || OsString::from("/usr/local/bin/cs")),
            OsString::from("/usr/local/bin/cs")
        );
        // Empty $ARGV0 is treated as unset.
        assert_eq!(
            resolve_arg0(Some(OsString::new()), || OsString::from(
                "/usr/bin/chan-desktop"
            )),
            OsString::from("/usr/bin/chan-desktop")
        );
    }

    #[test]
    fn cs_matches_bare_path_and_extension() {
        assert!(invoked_as_cs(OsStr::new("cs")));
        assert!(invoked_as_cs(OsStr::new("/usr/local/bin/cs")));
        assert!(invoked_as_cs(OsStr::new("cs.exe")));
        assert!(!invoked_as_cs(OsStr::new("chan")));
        assert!(!invoked_as_cs(OsStr::new("/opt/chan-desktop")));
    }

    #[test]
    fn chan_matches_bare_path_and_appimage_wrapper() {
        assert!(invoked_as_chan(OsStr::new("chan")));
        assert!(invoked_as_chan(OsStr::new("/home/u/.local/bin/chan")));
        assert!(invoked_as_chan(OsStr::new("chan.exe")));
        // The desktop binary's own name must NOT be seen as `chan`, or a
        // normal GUI launch would re-dispatch into the CLI forever.
        assert!(!invoked_as_chan(OsStr::new("chan-desktop")));
        assert!(!invoked_as_chan(OsStr::new(
            "/Applications/Chan.app/Contents/MacOS/chan-desktop"
        )));
        assert!(!invoked_as_chan(OsStr::new("cs")));
    }
}
