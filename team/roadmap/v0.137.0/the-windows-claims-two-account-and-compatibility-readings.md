# The Windows claim's two-account and compatibility readings

Status: moved to v0.133.0 by the owner on 2026-11-19 ("move them and cut"); its VM kit sealed at r4 and not run: its pre-read (job J39p) found both VM test accounts holding earlier installs, which the readings would delete, and the job waited for the owner's word on those two folders, which he gave on 2026-11-27 (the last section). Moved to v0.134.0 by the owner on 2026-11-20 ("the carry items and the current items in v0.133 move to v0.134 roadmap"). Moved to v0.135.0 by the owner on 2026-11-23 ("all other roadmap items will move to next version"). Moved to v0.136.0 at the v0.135.0 GA on 2026-11-27, not built in v0.135.0. Read in part on 2026-11-28 on the Windows VM (the last section): the two installed folders recorded and removed, and the packaging stage read; the build stage stopped on a fault in the kit's VM clone script before anything was built, so the matrix and the uninstall reading are not read; Chan 0.135.0 put back and verified. Moved to v0.137.0 at the v0.136.0 GA on 2026-11-29, read in part: the build stage, the matrix and the uninstall reading wait for a fix to the kit's clone script, a new kit revision and its review, and go to a later round by the owner's answer of 2026-11-28 to the lead's list, "1-4 arent real blockers" (D342); nothing was built in this row.

Record before the move: carried from v0.131.0 on 2026-11-16 under the owner's release-first ruling ("if things get more complicated we move to next version"); not started.

Record: [the Windows claim row](../done/the-windows-claim-is-a-name-another-account-can-hold.md) merged in v0.131.0 on its native tests (acceptance 1) and documents (acceptance 4). Its acceptances 2 and 3, the installed-build readings, did not run: the test kit's matrix and uninstall reading stopped on two defects of the kit itself (job J234, `dev/v0131-team/evidence/Ops131/J234/`).

## What is there now

The kit (sealed as `native89`, with a corrected copy `input-r10c` on the Windows test VM) drives a second local account (`ch.an`) and the installed package through interactive scheduled tasks. Found when it ran: the installer was passed `"/S"` through the kit's quoting helper, which NSIS does not read as its silent switch (fixed in `input-r10c` by a bare-`/S` launcher); then the kit's artifact records the desktop executable's hash before Tauri's bundler writes the bundle type into it (`__TAURI_BUNDLE_TYPE_VAR_UNK` becomes `..._NSS`, three bytes), so every install fails its hash check. The VM's client default execution policy (Restricted) also blocks the kit's interactive tasks, which run without `-ExecutionPolicy Bypass`.

## Desired contract

The claim row's acceptances 2 and 3, read on the Windows test VM with the installed build of the release under test: a second local account holds each shape of the claim's name and this account's launches still behave as one desktop; a v0.130.0 desktop beside a launch of this build, and the reverse, each end in one desktop; the uninstall removes the profile's claim files and leaves a junction's target untouched.

## Acceptance

1. The kit records the installed executable's hash from the package it installs, passes the silent switch bare, and runs its interactive tasks under an explicit execution policy; each fix shown by a control.
2. The matrix and the uninstall reading run to their verdicts, with their raw records kept.

## Decided, 2026-11-27: the two installs may go

The question open since the pre-read of 2026-11-18, put to the owner on 2026-11-27: may the readings delete `C:\Users\chan\AppData\Local\chan\` and `C:\Users\ch.an\AppData\Local\chan\` whole, install, uninstall and re-register Chan for those accounts, and delete what is needed on the VM's disk for space. He answered: "5. of course, you can do anything with that windows vm - it's for our development and testing". Nothing on the Windows test VM waits for his word any more. By the preparation's reading the newest kit pins paths that no longer exist and builds its two packages on the VM, so a respelled kit, reviewed, comes before the reading.

## Read in part on the Windows VM, 2026-11-28

One session on the Windows test VM, holding the host's heavy lock from 19:50Z to 20:13Z, with the reading kit sealed after its review (draft revision 6 and session revision 7, both accepted). Before the first stage, ch.an was signed in by fast user switching (chan stayed signed in, so both accounts held a session), PowerShell 5.1.26100 parsed the session's five VM scripts as they are sent with no errors, and `cargo-tauri` was found on neither PATH the build would use.

- Phase C, the two installs the owner allowed to go (2026-11-27): `C:\Users\chan\AppData\Local\chan` (397 entries) and `C:\Users\ch.an\AppData\Local\chan` (8 entries) were recorded whole with their attributes, none read-only, then removed, and read absent afterwards.
- R2p, the packaging stage: passed; chan's account holds Modify on the run's scratch directory. Its after-check and the host secret scan read clean.
- R2b, the build stage: stopped incomplete before anything was built. The kit's VM clone script returns its own log lines along with the exit code, so the script exited 0 after cloning the release tree and never cloned the older one; the stage then read the older tree as missing. This is a fault in the kit, not in chan: a fix returns the code alone, and the stages after it need a new kit revision and a fresh chain.
- R2c, R2m and R2u: not read.

Chan 0.135.0 was then reinstalled for chan from the release installer and verified against the release's installed state (executables, uninstaller, the uninstall key and the Start Menu shortcut), and the VM was stopped. Left on the VM: the two stages' scheduled tasks and their run directory. Acceptance 1 holds for the kit's revisions as reviewed; acceptance 2 is not met: the matrix and the uninstall reading wait for the clone fix.
