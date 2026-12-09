# The Windows handoff's account check reads the pipe's PID

Status: shipped in v0.138.0: the handoff client reads the owner from the connected pipe's own security descriptor, and `ConnectDevserver` passes the foreground right on the owner's word (`56649e377`, `13eea6538`, with `335f1c5b6`), on `main` at `48380cf07`; read natively on the Windows test VM (core session 7 with six mutants; installed session 54, where an external CLI connect came to the front); closed at [v0.138.0](../../release/release-v0.138.0.md). Record before the close: reviewed; pipe-owner authentication, the failing account-comparison controls and the owner's requested ConnectDevserver foreground grant are built and independently accepted. Native Windows owner/handle/account readings and mutation proofs, and actual control-terminal foreground after external CLI input, are recorded with normal cleanup.

## What exists

Before it writes to the running Chan's handoff pipe, and before it grants that process the right to come to the front, the second instance checks that the pipe's server runs under the same account. In v0.137.0 the grant opens the process once, checks its account and grants that same process while the handle is held. The check proves the account of whatever process now carries the PID the pipe recorded for its server; the pipe object's owner SID would be the stronger check.

## To do

- Check the pipe object's owner SID (or another identity bound to the pipe itself) instead of, or beside, the PID's process.
- Pin the account comparison with a test that can fail (today a mutant that compares nothing passes).
- Decide whether a `ConnectDevserver` request, which can open the devserver's control terminal window, should also pass the foreground right.

Next: land after the full gate and standard CI pass on the final commit, with the owner's landing authorization.
