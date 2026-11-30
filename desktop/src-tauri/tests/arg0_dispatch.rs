//! The name chan-desktop dispatches by, read from the built binary.
//!
//! A shell inside some other application's AppImage carries the `ARGV0` and
//! `APPDIR` that image's runtime exported for its own process, and every
//! command run there inherits them. chan-desktop installed from a package and
//! run there as `chan-term` must still dispatch as `chan-term`, while chan's
//! own AppImage, whose runtime names the process in `ARGV0`, must still be
//! named by it. `--version` shows the dispatch with no display: `chan-term`
//! prints its own version line, the desktop prints `chan-desktop`. AppImages
//! exist only on Linux.

#![cfg(target_os = "linux")]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DESKTOP: &str = env!("CARGO_BIN_EXE_chan-desktop");

/// A directory of one test's own, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("chan-desktop-arg0-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test's directory");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run `program --version` with nothing of this
/// process's environment but `vars` and private home and runtime
/// directories under `scratch`.
fn version_output(program: &Path, vars: &[(&str, &OsStr)], scratch: &Path) -> Output {
    let home = scratch.join("home");
    let runtime = scratch.join("runtime");
    let tmp = scratch.join("tmp");
    for dir in [&home, &runtime, &tmp] {
        std::fs::create_dir_all(dir).expect("create a private directory");
    }
    Command::new(program)
        .arg("--version")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("CHAN_HOME", home.join(".chan"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("TMPDIR", &tmp)
        .envs(vars.iter().copied())
        .output()
        .expect("run the built chan-desktop")
}

fn version_line(program: &Path, vars: &[(&str, &OsStr)], scratch: &Path) -> String {
    let output = version_output(program, vars, scratch);
    assert!(
        output.status.success(),
        "{} --version exited {:?}: {}",
        program.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

/// The deb's `chan-term`, a link to chan-desktop, run in another AppImage's
/// shell: that image's `ARGV0` and `APPDIR` do not name it, since it does not
/// run from that mount.
#[test]
fn chan_term_in_another_appimages_shell_runs_as_chan_term() {
    let scratch = Scratch::new("foreign");
    let link = scratch.0.join("chan-term");
    std::os::unix::fs::symlink(DESKTOP, &link).expect("link chan-term to chan-desktop");
    let mount = scratch.0.join(".mount_OtherXYZ");
    std::fs::create_dir(&mount).expect("create the other image's mount");
    let line = version_line(
        &link,
        &[
            ("ARGV0", OsStr::new("/x/Other.AppImage")),
            ("APPDIR", mount.as_os_str()),
        ],
        &scratch.0,
    );
    assert!(
        line.starts_with("chan-term "),
        "chan-term in another AppImage's shell must dispatch as chan-term, \
         printed {line:?}"
    );
}

/// chan's own AppImage: the binary runs from the directory `APPDIR` names,
/// so the `ARGV0` its runtime exported names it, whatever its `argv[0]`.
#[test]
fn argv0_names_a_binary_that_runs_from_appdir() {
    let scratch = Scratch::new("own");
    let exe = Path::new(DESKTOP);
    let mount = exe.parent().expect("the binary's directory");
    let line = version_line(
        exe,
        &[
            ("ARGV0", OsStr::new("chan-term")),
            ("APPDIR", mount.as_os_str()),
        ],
        &scratch.0,
    );
    assert!(
        line.starts_with("chan-term "),
        "ARGV0 from the binary's own APPDIR must name it, printed {line:?}"
    );
}

/// A CLI alias keeps argv[0] and --version through the loader re-exec.
#[test]
fn cs_version_survives_own_appimage_loader_reexec() {
    let scratch = Scratch::new("cs-loader");
    let link = scratch.0.join("cs");
    std::os::unix::fs::symlink(DESKTOP, &link).expect("link cs to chan-desktop");
    let mount = Path::new(DESKTOP).parent().expect("the binary's directory");
    let loader = format!("{}/usr/lib:", mount.display());
    let image = mount.join("Chan.AppImage");
    let output = version_output(
        &link,
        &[
            ("APPDIR", mount.as_os_str()),
            ("APPIMAGE", image.as_os_str()),
            ("LD_LIBRARY_PATH", OsStr::new(&loader)),
        ],
        &scratch.0,
    );
    // cs has no --version flag; its parser's refusal proves both the alias
    // dispatch and the argument survived, without contacting a devserver.
    assert_eq!(output.status.code(), Some(2));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("unexpected argument '--version'"), "{error}");
    assert!(error.contains("Usage: cs"), "{error}");
}
