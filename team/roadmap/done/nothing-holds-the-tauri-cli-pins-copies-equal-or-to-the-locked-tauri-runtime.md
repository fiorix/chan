# Nothing holds the tauri-cli pin's copies equal or to the locked tauri runtime

Status: shipped in v0.137.0: `scripts/check-build-matrix.py` holds the Makefile's pin, every workflow copy and `Cargo.lock`'s tauri major.minor in lockstep, in the owner's baseline commit `f0dba0b10` and hardened against bypasses at `5e7508dd2` (merged at `e87b29b75`); read by its contract cases, each red without the contract (acceptance 1), and `make build-matrix-check` green on every gate of the round (acceptance 2); closed at [v0.137.0](../../release/release-v0.137.0.md). Record before the close: accepted for v0.137.0 by the owner on 2026-11-29, after the v0.136.0 release ("create them too, all of them"); not started.

Record: found at the v0.136.0 release, in the review of the tauri-cli pin, as one of its candidate rows ([release-v0.136.0](../../release/release-v0.136.0.md), "Candidate rows for the owner"). Until that release every copy read `^2` or `tauri-cli@2`, so a fresh install took whatever was newest; [an earlier row](../done/a-candidates-release-dry-run-cannot-bundle-the-linux-desktop-packages-under-the-unpinned-tauri-cli.md) met the same float in v0.109.0 and chose not to pin.

## What is there now

Read at `a66aa5b7d`, by reading.

- The pin has ten copies: `TAURI_CLI_VERSION ?= 2.12.6` in `desktop/Makefile:10`, and `tool: tauri-cli@2.12.6` on nine `taiki-e/install-action@v2` steps: `.github/workflows/ci.yml:80`, `:123`, `:162`; `.github/workflows/release-desktop.yml:79`; `.github/workflows/release.yml:186`, `:608`, `:735`, `:830`, `:977`.
- The locked runtime is `tauri` 2.12.4 (`Cargo.lock:7634-7635`); the CLI's 2.12 line matches it.
- `scripts/check-build-matrix.py`, run by `make build-matrix-check` (`Makefile:417-420`, part of `make pre-push`), runs ten contracts (`main`, `:1927-1958`), none of which reads `TAURI_CLI_VERSION`, an install-action `tool:` or the locked `tauri`. No script under `scripts/` names the pin.
- So an edit that moves one copy and misses another, or that puts back `tauri-cli@2`, a bare `tauri-cli` or `^2`, passes the gate, and so does a `Cargo.lock` bump of `tauri` to 2.13 with the CLI left at 2.12. The review's mutants of one workflow copy back to `tauri-cli@2` and of the Makefile back to `^2` both passed the gate.
- The same file already holds one pin across every workflow: `check_node_major_contract` (`:1669`) holds every `setup-node` step to `.nvmrc`, through `workflow_steps` (`:1586`), with its cases in `scripts/test-check-build-matrix.py`.

## Desired contract

1. `make build-matrix-check` fails, naming the file and line, when `desktop/Makefile`'s `TAURI_CLI_VERSION` is not an exact `X.Y.Z`, or when any `taiki-e/install-action` step in `.github/workflows/` that installs `tauri-cli` names anything but `tauri-cli@` that version.
2. It fails when the pin's major and minor differ from the locked `tauri` package's in `Cargo.lock`.
3. With the tree as it is, it passes.

## Boundaries

- A new contract in `scripts/check-build-matrix.py`, reusing its workflow readers, and its cases in `scripts/test-check-build-matrix.py`.
- Not changed: the pinned version or any install step. Per-job coverage of CLI installation before bundling is out of scope for this pin-equality reader; checking that ordering needs a job-level workflow contract.

The text reader catches global assignments in `desktop/Makefile`, with any operator including `:::=`, and the named workflow install bypasses. Target-specific or pattern-specific assignments, included files, Make `define`/`eval`, an altered `--version` argument on the Makefile's own install command, and alternate installer spellings (`cargo +stable install`, multiline or `--git` installs, a separate `cargo-binstall` binary, or npm CLI) remain an open class. A job-level executable check is needed if the contract expands beyond pin equality.

## Acceptance

1. Cases in `scripts/test-check-build-matrix.py`, each red without the contract: one workflow copy moved to `tauri-cli@2`; one moved to another exact version; `TAURI_CLI_VERSION ?= ^2`; and a `Cargo.lock` fixture with `tauri` at 2.13.0 against a 2.12 pin.
2. `make build-matrix-check` green on the tree.
