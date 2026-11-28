//! The `cs` alias: invoking the chan binary through a `cs` symlink routes
//! argv through chan-shell's own `cs` parser (the same parse chan-desktop
//! uses), then dispatches like `chan shell <action>`. One parse means one
//! help rendering: usage lines read `cs <cmd>`, never `cs shell <cmd>`.
//! Installs provide that name in several shapes; these tests create a
//! symlink in a tempdir and exercise dispatch and help.

#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::fs::symlink;
use std::process::Command;

// The library compiles its test harness for its own tests alone, so the
// file of it that scrubs a child's environment is mounted here by path.
#[path = "../src/test_env/child_env.rs"]
mod child_env;

/// Symlink `cs -> chan` in a fresh tempdir and return its path.
fn cs_symlink() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let cs = dir.path().join("cs");
    symlink(env!("CARGO_BIN_EXE_chan"), &cs).expect("symlink cs -> chan");
    (dir, cs)
}

/// A command over a scrubbed copy of the process environment: the whole
/// `CHAN_*` namespace is removed, so a test launched from inside a chan
/// terminal cannot inherit terminal-session state, handoff hints or
/// credentials, and the parse and dispatch under test see only what the
/// test itself sets.
fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    // Pin the child's one-line stderr; anyhow adds backtraces under either variable.
    cmd.env_clear()
        .envs(child_env::scrubbed_process_env())
        .env_remove("RUST_BACKTRACE")
        .env_remove("RUST_LIB_BACKTRACE");
    cmd
}

#[test]
fn cs_terminal_list_dispatches_to_shell() {
    let (_dir, cs) = cs_symlink();
    // Outside a chan terminal there is no control socket, so `cs terminal
    // list` errors for the missing $CHAN_CONTROL_SOCKET. That the
    // `terminal` subcommand parses AT ALL proves the `cs -> shell`
    // rewrite: plain `chan terminal list` would be an unknown subcommand.
    let output = command(&cs)
        .args(["terminal", "list"])
        .output()
        .expect("run cs terminal list");

    assert!(
        !output.status.success(),
        "cs terminal list should fail without a control socket"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CHAN_CONTROL_SOCKET"),
        "expected the missing-control-socket error, got: {stderr}"
    );
}

fn assert_chan_terminal_missing_socket(args: &[&str]) {
    let (_dir, cs) = cs_symlink();
    for socket in [None, Some(""), Some(" \t")] {
        let mut cmd = command(&cs);
        cmd.args(args)
            .env("CHAN", "1")
            .env("CHAN_WINDOW_ID", "w-test");
        if let Some(socket) = socket {
            cmd.env("CHAN_CONTROL_SOCKET", socket);
        }
        let output = cmd.output().expect("run cs without a usable socket");
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(String::from_utf8_lossy(&output.stderr).trim(),
            "Error: this chan terminal has no CHAN_CONTROL_SOCKET; its server may have started without a control socket; see its start-up log");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn cs_socket_only_action_reads_the_chan_marker() {
    assert_chan_terminal_missing_socket(&["terminal", "list"]);
}

#[test]
fn cs_window_action_reads_the_chan_marker() {
    assert_chan_terminal_missing_socket(&["upload", "."]);
}

#[test]
fn cs_tab_destination_reads_the_chan_marker() {
    assert_chan_terminal_missing_socket(&["dashboard"]);
}

#[test]
fn cs_help_shows_shell_subcommands() {
    let (_dir, cs) = cs_symlink();
    // `cs --help` is `chan shell --help`, so its usage lists the shell
    // actions (terminal / graph / dashboard), not the top-level commands.
    let output = command(&cs).arg("--help").output().expect("run cs --help");

    assert!(output.status.success(), "cs --help should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("terminal"),
        "shell help should list `terminal`: {stdout}"
    );
    assert!(
        stdout.contains("dashboard"),
        "shell help should list `dashboard`: {stdout}"
    );
    // A top-level-only command must not appear: this is the shell group.
    // `upgrade` is top-level-only and (unlike `open`) is not also a `cs`
    // action, so its absence proves this is the shell surface.
    assert!(
        !stdout.contains("upgrade"),
        "shell help should not list the top-level `upgrade`: {stdout}"
    );
}

/// Drop ANSI style sequences (`ESC [ ... <letter>`) so the help assertions
/// hold whether or not clap's color detection kicks in.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c2 in chars.by_ref() {
                if c2.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[test]
fn cs_help_usage_is_cs_not_cs_shell() {
    let (_dir, cs) = cs_symlink();
    // `cs --help` parses through chan-shell's `cs` parser, so the usage
    // line names `cs` itself -- no `shell` level anywhere in the path.
    // (The word "shell" alone still appears in command prose, e.g. "the
    // shell's own reach"; the forbidden string is the `cs shell` path.)
    let output = command(&cs).arg("--help").output().expect("run cs --help");

    assert!(output.status.success(), "cs --help should succeed");
    let stdout = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    assert!(
        stdout.contains("Usage: cs [OPTIONS] <COMMAND>"),
        "cs --help usage must be `cs`, got: {stdout}"
    );
    assert!(
        !stdout.contains("cs shell"),
        "cs --help must not render a `cs shell` path: {stdout}"
    );
}

#[test]
fn cs_terminal_help_usage_is_cs_terminal() {
    let (_dir, cs) = cs_symlink();
    let output = command(&cs)
        .args(["terminal", "--help"])
        .output()
        .expect("run cs terminal --help");

    assert!(output.status.success(), "cs terminal --help should succeed");
    let stdout = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    assert!(
        stdout.contains("Usage: cs terminal [OPTIONS] <COMMAND>"),
        "cs terminal --help usage must be `cs terminal`, got: {stdout}"
    );
    assert!(
        !stdout.contains("cs shell"),
        "cs terminal --help must not render a `cs shell` path: {stdout}"
    );
}

#[test]
fn chan_shell_help_keeps_its_own_usage() {
    // Explicit `chan shell` (no alias) still renders its own two-level
    // usage; the shared-parser routing applies only to a `cs` argv0.
    let output = command(env!("CARGO_BIN_EXE_chan"))
        .args(["shell", "--help"])
        .output()
        .expect("run chan shell --help");

    assert!(output.status.success(), "chan shell --help should succeed");
    let stdout = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    assert!(
        stdout.contains("Usage: chan shell [OPTIONS] <COMMAND>"),
        "chan shell --help usage must be `chan shell`, got: {stdout}"
    );
}

#[test]
fn cs_verbose_flag_parses_under_the_shared_parser() {
    let (_dir, cs) = cs_symlink();
    // The `cs` parser carries the same global `-v` the `chan` CLI has, so
    // `cs -v terminal list` parses and fails on the missing control
    // socket -- not on a clap usage error.
    let output = command(&cs)
        .args(["-v", "terminal", "list"])
        .output()
        .expect("run cs -v terminal list");

    assert!(
        !output.status.success(),
        "cs -v terminal list should fail without a control socket"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CHAN_CONTROL_SOCKET"),
        "expected the missing-control-socket error (proving -v parses), got: {stderr}"
    );
}

#[test]
fn cs_session_self_bare_is_a_query_not_a_usage_error() {
    let (_dir, cs) = cs_symlink();
    // Bare `cs session self` is the whoami query, so with no chan terminal
    // env it fails on the missing $CHAN_WINDOW_ID -- NOT on a clap usage
    // error demanding --name/--reset.
    let output = command(&cs)
        .args(["session", "self"])
        .output()
        .expect("run cs session self");

    assert!(
        !output.status.success(),
        "cs session self should fail outside a chan session"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CHAN_WINDOW_ID") || stderr.contains("CHAN_CONTROL_SOCKET"),
        "expected the missing-session-env error (proving the bare form parses), got: {stderr}"
    );
    assert!(
        !stderr.contains("required"),
        "bare `cs session self` must not be a clap usage error: {stderr}"
    );
}

#[test]
fn plain_chan_rejects_terminal_subcommand() {
    // Control: WITHOUT the `cs` rewrite, `chan terminal` is unknown. This
    // is what makes the rewrite load-bearing.
    let output = command(env!("CARGO_BIN_EXE_chan"))
        .args(["terminal", "list"])
        .output()
        .expect("run chan terminal list");

    assert!(!output.status.success(), "chan terminal list should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unrecognized subcommand") || stderr.contains("unexpected"),
        "expected an unknown-subcommand error, got: {stderr}"
    );
}

#[test]
fn cs_prefix_match_resolves_terminal_list() {
    let (_dir, cs) = cs_symlink();
    // iproute2-style prefix matching: `cs te l` == `cs terminal list` via
    // clap infer_subcommands (te -> terminal, l -> list). That it resolves
    // far enough to fail on the missing control socket (rather than an
    // unknown-subcommand error) proves the prefix dispatch. A bare `t` is
    // deliberately NOT used: it matches both terminal and tunnel, so clap
    // refuses it, and a test pinned to an ambiguous prefix would break
    // every time a command joined that letter.
    let output = command(&cs)
        .args(["te", "l"])
        .output()
        .expect("run cs te l");

    assert!(
        !output.status.success(),
        "cs te l should fail without a control socket"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CHAN_CONTROL_SOCKET"),
        "expected the missing-control-socket error (proving te->terminal, l->list), got: {stderr}"
    );
}

#[test]
fn inherited_argv0_does_not_steer_the_alias() {
    // Off Windows the invoked name arrives in argv[0], and `$ARGV0` names a
    // process only when it runs from the mount `$APPDIR` names. A packaged
    // Linux AppImage exports the variable and every process it starts
    // inherits it, so an inherited value must not be able to turn `chan`
    // into `cs` or the reverse.
    //
    // `chan` invoked as `chan` with ARGV0=cs stays the chan CLI: `terminal`
    // is not one of its subcommands.
    let output = command(env!("CARGO_BIN_EXE_chan"))
        .args(["terminal", "list"])
        .env("ARGV0", "cs")
        .output()
        .expect("run chan terminal list with ARGV0=cs");

    assert!(!output.status.success(), "chan terminal list should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unrecognized subcommand"),
        "ARGV0 must not alias chan to cs off Windows, got: {stderr}"
    );

    // And the symlink keeps winning: `cs` invoked as `cs` with ARGV0=chan
    // still dispatches the cs client, failing on the missing control socket
    // rather than on an unknown subcommand.
    let (_dir, cs) = cs_symlink();
    let output = command(&cs)
        .args(["terminal", "list"])
        .env("ARGV0", "chan")
        .output()
        .expect("run cs terminal list with ARGV0=chan");

    assert!(!output.status.success(), "cs terminal list should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CHAN_CONTROL_SOCKET"),
        "ARGV0 must not un-alias cs off Windows, got: {stderr}"
    );
}

#[test]
fn argv0_steers_the_alias_from_its_own_appdir() {
    // chan's AppImage shim, `exec -a cs "$APPIMAGE"`: the runtime exports
    // ARGV0=cs and names its mount in APPDIR, and the inner binary runs from
    // that mount with argv[0] its own path. With APPDIR the built binary's
    // own directory, `chan` invoked as `chan` with ARGV0=cs is the cs client:
    // `terminal list` parses and fails on the missing control socket, where
    // the same run with no APPDIR above is an unknown subcommand.
    let chan = std::path::Path::new(env!("CARGO_BIN_EXE_chan"));
    let appdir = chan.parent().expect("the built binary has a directory");
    let output = command(chan)
        .args(["terminal", "list"])
        .env("ARGV0", "cs")
        .env("APPDIR", appdir)
        .output()
        .expect("run chan terminal list with ARGV0=cs from its APPDIR");

    assert!(
        !output.status.success(),
        "cs terminal list should fail without a control socket"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CHAN_CONTROL_SOCKET"),
        "ARGV0 from the binary's own APPDIR must alias chan to cs, got: {stderr}"
    );
}

const GENERIC_SOCKET_ERROR: &str = "Error: this chan terminal has no CHAN_CONTROL_SOCKET; its server may have started without a control socket; see its start-up log\n";

fn assert_socket_error(output: std::process::Output, expected: &str) {
    assert_eq!(
        output.status.code(),
        Some(1),
        "cs must refuse the missing socket"
    );
    assert!(output.stdout.is_empty(), "diagnostics belong on stderr");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        expected,
        "missing-socket diagnostic"
    );
}

fn assert_bind_report(args: &[&str]) {
    let (_dir, cs) = cs_symlink();
    for detail in [
        "control socket bind failed at /run/socket: control socket directory /run is owned by uid 1106, expected uid 1000",
        "control socket bind failed at /long/socket (120 bytes; maximum 107 pathname bytes): path must be shorter than SUN_LEN",
        "control socket bind failed at /link/socket: control socket directory /link is a symbolic link",
        "control socket bind failed at /file/socket: control socket directory /file is not a directory",
        "control socket bind failed at /mode/socket: control socket directory /mode has mode 0755, expected 0700",
        "edited by the shell",
    ] {
        for socket in [None, Some(""), Some(" \t")] {
            let mut cmd = command(&cs);
            cmd.args(args).env("CHAN", "1").env("CHAN_WINDOW_ID", "w-test").env("CHAN_CONTROL_SOCKET_ERROR", detail);
            if let Some(socket) = socket { cmd.env("CHAN_CONTROL_SOCKET", socket); }
            assert_socket_error(cmd.output().unwrap(), &format!("Error: this chan terminal has no CHAN_CONTROL_SOCKET; its spawn environment reports a server bind failure: \"{detail}\"; see its start-up log\n"));
        }
    }
}

#[test]
fn cs_socket_only_action_reads_the_bind_report() {
    assert_bind_report(&["terminal", "list"]);
}

#[test]
fn cs_window_action_reads_the_bind_report() {
    assert_bind_report(&["upload", "."]);
}

#[test]
fn cs_explicit_destination_reads_the_bind_report() {
    assert_bind_report(&["dashboard", "--window", "w-explicit"]);
}

#[test]
fn cs_unusable_bind_reports_keep_the_generic_sentence() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let (_dir, cs) = cs_symlink();
    for args in [
        &["terminal", "list"][..],
        &["upload", "."][..],
        &["dashboard", "--window", "w-explicit"][..],
    ] {
        for detail in [
            None,
            Some(OsString::new()),
            Some(OsString::from(" \t\n")),
            Some(OsString::from_vec(vec![0xff])),
        ] {
            let mut cmd = command(&cs);
            cmd.args(args)
                .env("CHAN", "1")
                .env("CHAN_WINDOW_ID", "w-test");
            if let Some(detail) = detail {
                cmd.env("CHAN_CONTROL_SOCKET_ERROR", detail);
            }
            assert_socket_error(cmd.output().unwrap(), GENERIC_SOCKET_ERROR);
        }
    }
}

#[test]
fn cs_bind_report_quotes_controls_and_edited_text() {
    let (_dir, cs) = cs_symlink();
    let detail = "edited \"quote\" \\ \u{1b}\n\u{7f}\u{85}\u{202e}";
    let quoted = r#""edited \"quote\" \\ \u{1b}\n\u{7f}\u{85}\u{202e}""#;
    for args in [
        &["terminal", "list"][..],
        &["upload", "."][..],
        &["dashboard", "--window", "w-explicit"][..],
    ] {
        let output = command(&cs)
            .args(args)
            .env("CHAN", "1")
            .env("CHAN_WINDOW_ID", "w-test")
            .env("CHAN_CONTROL_SOCKET_ERROR", detail)
            .output()
            .unwrap();
        assert_socket_error(output, &format!("Error: this chan terminal has no CHAN_CONTROL_SOCKET; its spawn environment reports a server bind failure: {quoted}; see its start-up log\n"));
    }
}

#[test]
fn cs_bind_report_preserves_outside_caller_precedence() {
    let (_dir, cs) = cs_symlink();
    for (args, outside) in [
        (&["terminal", "list"][..], "terminal"),
        (&["upload", "."][..], "session"),
        (&["dashboard", "--window", "w-explicit"][..], "session"),
    ] {
        for marker in [None, Some(""), Some("0"), Some(" 1 ")] {
            let mut cmd = command(&cs);
            cmd.args(args)
                .env("CHAN_WINDOW_ID", "w-test")
                .env("CHAN_CONTROL_SOCKET_ERROR", "bind failed");
            if let Some(marker) = marker {
                cmd.env("CHAN", marker);
            }
            assert_socket_error(
                cmd.output().unwrap(),
                &format!(
                    "Error: not running inside a chan {outside}; this needs $CHAN_CONTROL_SOCKET\n"
                ),
            );
        }
    }
}

#[test]
fn cs_bind_report_preserves_missing_window_precedence() {
    let (_dir, cs) = cs_symlink();
    for args in [&["upload", "."][..], &["dashboard"][..]] {
        for window in [None, Some(""), Some(" \t")] {
            let mut cmd = command(&cs);
            cmd.args(args)
                .env("CHAN", "1")
                .env("CHAN_CONTROL_SOCKET_ERROR", "bind failed");
            if let Some(window) = window {
                cmd.env("CHAN_WINDOW_ID", window);
            }
            assert_socket_error(
                cmd.output().unwrap(),
                "Error: not running inside a chan session; this needs $CHAN_WINDOW_ID\n",
            );
        }
    }
}

#[tokio::test]
async fn cs_usable_socket_ignores_the_bind_report() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (_dir, cs) = cs_symlink();
    let runtime = tempfile::Builder::new()
        .prefix("cs-report-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = runtime.path().join("control.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    for args in [
        &["terminal", "list"][..],
        &["upload", "."][..],
        &["dashboard", "--window", "w-explicit"][..],
    ] {
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            BufReader::new(&mut socket)
                .read_line(&mut request)
                .await
                .unwrap();
            let request: chan_shell::ControlRequest =
                serde_json::from_str(&request).expect("real cs request");
            let message = if matches!(request, chan_shell::ControlRequest::TermList) {
                r#"{"groups":{}}"#
            } else {
                "socket accepted"
            };
            let mut reply = serde_json::to_vec(&chan_shell::ControlResponse::Ok {
                message: message.into(),
            })
            .unwrap();
            reply.push(b'\n');
            socket.write_all(&reply).await.unwrap();
        };
        let mut cmd = tokio::process::Command::from(command(&cs));
        cmd.args(args)
            .env("CHAN", "1")
            .env("CHAN_WINDOW_ID", "w-test")
            .env("CHAN_CONTROL_SOCKET", &path)
            .env("CHAN_CONTROL_SOCKET_ERROR", "ignored report")
            .kill_on_drop(true);
        let run = async {
            let output = cmd.output().await.unwrap();
            assert_eq!(
                output.status.code(),
                Some(0),
                "usable socket must ignore the bind report: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            output
        };
        let (_, output) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(serve, run)
        })
        .await
        .expect("supplied socket command timed out");
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let expected = if args[0] == "terminal" {
            "No live terminal sessions.\n"
        } else {
            "socket accepted\n"
        };
        assert_eq!(all, expected, "socket response, no spawn report");
    }
}
