use std::ffi::OsStr;
use std::process::Command;

/// Build a background child without allocating a Windows console window.
///
/// Capturing stdout alone does not prevent a console application started by
/// the desktop from opening a console. This applies to background helpers,
/// not to interactive shells, which the terminal registry starts in a PTY.
/// Other platforms keep the ordinary [`Command`] behavior.
/// On Windows, calling `CommandExt::creation_flags` afterward replaces the
/// flags, so callers must preserve `CREATE_NO_WINDOW` if they add any.
pub fn background_command(program: impl AsRef<OsStr>) -> Command {
    let command = Command::new(program);
    #[cfg(windows)]
    let command = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = command;
        command.creation_flags(CREATE_NO_WINDOW);
        command
    };
    command
}
