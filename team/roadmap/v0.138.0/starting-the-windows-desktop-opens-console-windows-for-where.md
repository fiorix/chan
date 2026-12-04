# Starting the Windows desktop opens console windows for where.exe

Status: built on `v0138/win-where`; direct shell lookup and shared background-command suppression have Linux library tests and mutation proofs. Native `where` readings establish current-directory and extensionless matches, absent/empty PATHEXT behavior, and the empty and quoted PATH cases corrected in the resolver. The correction passes scoped Linux tests, clippy and the canonical Windows compile check. The expanded native production-wrapper comparison, console readings, full gate, CI and independent re-review remain pending. The original symptom was seen in the v0.137.0 release smoke's screenshot on the Windows VM (PlatformA 342, 2026-12-03).

## What exists

About a second after the installed 0.137.0 desktop starts, the screen shows Windows Terminal windows titled `C:\WINDOWS\system32\where.exe` over Chan's window. The process tree has `where.exe` children of `chan-desktop.exe` (and a `git.exe` child with its `conhost`). Shell discovery runs `where pwsh` (`crates/chan-library/src/terminal_sessions/platform.rs`) and `where <shell>` (`shell_profiles.rs`, `command_stdout`) through `std::process::Command` without `CREATE_NO_WINDOW`, so a GUI process starting a console program gets a console, and with Windows Terminal as the default terminal that console is a visible window. The code dates from 2026-06 and 2026-08 and v0.137.0 did not change it, so earlier releases very likely show the same. Evidence: `smoke\desktop.png` and `smoke\stop.json` in the round's 342 native evidence.

## To do

- Start every console child of the desktop (and of an in-process server) with `CREATE_NO_WINDOW` on Windows, or resolve shells without spawning `where` at all (search `PATH` directly).
- Find the other console children the desktop starts (the `git.exe` one) and treat them the same.
- Read a launch on the VM with a screenshot before and after.

Next: verify the Windows shell-lookup and console-allocation regressions on the corrected commit, read the before/after installed-desktop launch on the VM, complete the full gate and CI, and review before landing.
