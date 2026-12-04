# The Windows handoff's account check reads the pipe's PID

Status: pipe-owner authentication and a real process-account comparison regression are built on `v0138/win-handoffsid`; chan-winpipe's Linux tests, Linux and Windows cross-clippy, and Windows rustdoc pass. Native Windows readings and mutation proofs, server and desktop checks, full gate, CI and independent review remain pending. `ConnectDevserver` keeps its current foreground behavior pending the owner's decision. The item was named by Fable's reading of the v0.137.0 foreground grant (ReviewA2 41, ReviewA8 043).

## What exists

Before it writes to the running Chan's handoff pipe, and before it grants that process the right to come to the front, the second instance checks that the pipe's server runs under the same account. In v0.137.0 the grant opens the process once, checks its account and grants that same process while the handle is held. The check proves the account of whatever process now carries the PID the pipe recorded for its server; the pipe object's owner SID would be the stronger check.

## To do

- Check the pipe object's owner SID (or another identity bound to the pipe itself) instead of, or beside, the PID's process.
- Pin the account comparison with a test that can fail (today a mutant that compares nothing passes).
- Decide whether a `ConnectDevserver` request, which can open the devserver's control terminal window, should also pass the foreground right.

Next: run the native owner-lifetime and account-comparison regressions with their mutations, finish the server, desktop and full gates and independent review, and obtain the owner's decision on the `ConnectDevserver` foreground right.
