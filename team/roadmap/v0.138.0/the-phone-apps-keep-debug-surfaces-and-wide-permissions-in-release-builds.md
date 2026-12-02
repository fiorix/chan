# The phone apps keep debug surfaces and wide permissions in release builds

Status: accepted for v0.138.0 by the owner on 2026-12-02 (question 6 of the v0.137.0 list, "taking yur recommendations for the open items": "a v0.138 row"); not started.

## What is asked

Harden the phone apps beyond v0.137.0's refusal of local folders and terminals, as Fable's reading of the phone listed it: WebView inspection off in release builds; the IPC grant narrowed to the exact origins that need each command; events scoped to the windows that should receive them; an Origin check on the embedded loopback server; the WireGuard key kept out of iPhone backups; a one-time clean-up of cached state from older builds; and the proxy credential (B's item, private to the round until it is built).

Next: design (one list with an owner for each item, A or B).
