# Starting the Windows desktop opens console windows for where.exe

Status: shipped in v0.138.0: shell discovery searches the current directory and `PATH` itself in place of `where.exe`, and background programs run without a console (`2f8eefb9a`, `88595757f`, `74934e153`), on `main` at `48380cf07`; read natively on the Windows test VM against a 45-case `where.exe` reference matrix, in core session 6 (54 of 54 wrapper comparisons) and installed (session 54: no `where.exe` process and no console window in 167 samples); closed at [v0.138.0](../../release/release-v0.138.0.md). Record before the close: reviewed; direct shell lookup and shared background-command suppression have scoped regression and mutation proof. Native Windows production-wrapper and console controls, installed launch screenshots and process traces, and normal cleanup are recorded. The independent review's native verification conditions are satisfied; its original verdict is retained in the journal.

## What exists

About a second after the installed 0.137.0 desktop starts, the screen shows Windows Terminal windows titled `C:\WINDOWS\system32\where.exe` over Chan's window. The process tree has `where.exe` children of `chan-desktop.exe` (and a `git.exe` child with its `conhost`). Shell discovery runs `where pwsh` (`crates/chan-library/src/terminal_sessions/platform.rs`) and `where <shell>` (`shell_profiles.rs`, `command_stdout`) through `std::process::Command` without `CREATE_NO_WINDOW`, so a GUI process starting a console program gets a console, and with Windows Terminal as the default terminal that console is a visible window. The code dates from 2026-06 and 2026-08 and v0.137.0 did not change it, so earlier releases very likely show the same. Evidence: `smoke\desktop.png` and `smoke\stop.json` in the round's 342 native evidence.

## To do

- Start every console child of the desktop (and of an in-process server) with `CREATE_NO_WINDOW` on Windows, or resolve shells without spawning `where` at all (search `PATH` directly).
- Find the other console children the desktop starts (the `git.exe` one) and treat them the same.
- Read a launch on the VM with a screenshot before and after.

Next: land after the full gate and standard CI pass on the final commit, with the owner's landing authorization.
