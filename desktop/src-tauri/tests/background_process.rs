#![cfg(windows)]

use std::os::windows::process::CommandExt;

#[test]
fn background_commands_do_not_allocate_a_console() {
    // A detached parent has no console to inherit, even when the test runner
    // has a windowless console. It matches the GUI desktop's launch context.
    let exe = std::env::current_exe().expect("test executable");
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let output = std::process::Command::new(exe)
        .creation_flags(DETACHED_PROCESS)
        .args([
            "--exact",
            "detached_console_parent",
            "--ignored",
            "--nocapture",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run detached parent");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "detached parent: {output:?}");
    assert!(stdout.contains("1 passed"), "parent did not run: {stdout}");
    assert!(stdout.contains("detached parent checked both console states"));
}

#[test]
#[ignore = "detached child of background_commands_do_not_allocate_a_console"]
fn detached_console_parent() {
    // SAFETY: this query takes no pointers and changes no process state.
    assert_eq!(
        unsafe { windows_sys::Win32::System::Console::GetConsoleCP() },
        0
    );
    let exe = std::env::current_exe().expect("test executable");
    for console in [true, false] {
        let mut command = if console {
            // Without a parent's console or a suppressing flag, a console
            // executable allocates one. No forced-console flag masks this.
            std::process::Command::new(&exe)
        } else {
            chan_server::background_command(&exe)
        };
        let output = command
            .args(["--exact", "console_probe_child", "--ignored", "--nocapture"])
            .env("CHAN_TEST_CONSOLE_PRESENT", if console { "1" } else { "0" })
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run console probe");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "console={console}: {output:?}");
        assert!(stdout.contains("1 passed"), "probe did not run: {stdout}");
        assert!(stdout.contains("console probe observed its expected state"));
    }
    println!("detached parent checked both console states");
}

#[test]
#[ignore = "child of detached_console_parent"]
fn console_probe_child() {
    let expected = std::env::var("CHAN_TEST_CONSOLE_PRESENT").expect("parent armed probe");
    // SAFETY: this query takes no pointers and changes no process state.
    let window = unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() };
    assert_eq!(!window.is_null(), expected == "1");
    println!("console probe observed its expected state");
}
