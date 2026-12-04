#![cfg(windows)]

use std::os::windows::process::CommandExt;

#[test]
fn background_commands_do_not_allocate_a_console() {
    // An integration-test executable has the console subsystem even when the
    // desktop's release binary uses the GUI subsystem.
    let exe = std::env::current_exe().expect("test executable");
    for console in [true, false] {
        let mut command = if console {
            let mut command = std::process::Command::new(&exe);
            // The control proves the child can observe a real console even
            // when the test runner itself has none.
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            command.creation_flags(CREATE_NEW_CONSOLE);
            command
        } else {
            chan_library::background_command(&exe)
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
}

#[test]
#[ignore = "child of background_commands_do_not_allocate_a_console"]
fn console_probe_child() {
    let expected = std::env::var("CHAN_TEST_CONSOLE_PRESENT").expect("parent armed probe");
    // SAFETY: this query takes no pointers and changes no process state.
    let window = unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() };
    assert_eq!(!window.is_null(), expected == "1");
    println!("console probe observed its expected state");
}
