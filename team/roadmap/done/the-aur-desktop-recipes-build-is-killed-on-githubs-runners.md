# The AUR desktop recipe's build is killed on GitHub's runners

Status: shipped in v0.137.0: the AUR desktop recipe builds without a separate debug-symbol package (`!debug`, the owner's choice), merged at `8ce30fda5`; read by a 16 GiB, 4-CPU guest measurement (the base's `check()` OOM-killed at the limit, the candidate's `check()` peak 11.70 GiB with no kill), two consecutive `ci.yml` runs with all three AUR jobs green (46492247295 and 46504206794) and a `publish-downstream.yml` branch dry run (46502979031) with the three AUR validators green; the AUR publication itself is the GA's downstream run, not recorded here; closed at [v0.137.0](../../release/release-v0.137.0.md). Record before the close: accepted for v0.137.0 by the owner on 2026-11-29, after the v0.136.0 release ("create them too, all of them"); local memory measurement done, `!debug` selected by the owner on 2026-11-30, CI acceptance pending.

Record: found at the v0.136.0 release ([release-v0.136.0](../../release/release-v0.136.0.md), "The AUR desktop packages"): its downstream run and that run's one retry could not validate either desktop package, so v0.136.0 is not on the AUR. The AUR carries `chan` and `chan-desktop` at 0.135.0-1 and `chan-desktop-bin` at 0.134.0-1. [The AUR check's earlier kill](../done/the-aur-check-is-killed-with-its-hosted-runner.md) bounded the CI recipe's cargo to two jobs in v0.101.0; that bound is in place and the kills continue.

## Baseline before the change

Read at `a66aa5b7d`, by reading, and in the jobs' logs.

- The `chan-desktop` recipe's `build()` runs `cargo build --frozen --release -p chan-desktop` and its `check()` runs `cargo test --frozen --release -p chan-desktop`, so `check()` compiles the test binary in the release profile too (`packaging/distros/arch/aur/chan-desktop/PKGBUILD.in:49-59`, `:61-71`). It sets `options=(!lto)` against makepkg's C LTO (`:33-35`) and leaves makepkg's `debug` option on.
- The release profile is `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"` (`Cargo.toml:179-182`), and chan-desktop's is `opt-level = "s"`, `strip = true` (`:184-186`).
- The killed `rustc` lines in the logs carry `-C opt-level=s -C lto=thin -C codegen-units=1`, `-C strip=symbols`, and makepkg's `-C force-frame-pointers=yes -C debuginfo=2`, and the log shows `chan` compiling beside it. Cargo strips the binary at link, so the debug information the build pays for is, by reading, not what the package keeps; not measured.
- The CI wrapper sets `CARGO_BUILD_JOBS` from `AUR_CARGO_JOBS`, default 2 (`packaging/distros/arch/build-in-ci.sh:20-23`, `:31`, `:82`), and the container logs its resources before `makepkg` (`packaging/distros/arch/build-in-container.sh:150-156`). Every log read here prints `CPUs=4`, `MemTotal` of about 16 GB, no cgroup memory limit and `CARGO_BUILD_JOBS=2`.
- Three jobs run the recipe, all on `ubuntu-latest`: `ci.yml`'s `aur` (`.github/workflows/ci.yml:236-275`), and `publish-downstream.yml`'s `aur-validate` (`.github/workflows/publish-downstream.yml:519-544`) and `aur-bin-validate` (`:616-667`), the last building the `chan-desktop` recipe on an Arch Linux Archive snapshot to make the `chan-desktop-bin` asset (`packaging/distros/arch/build-in-ci.sh:108-124`).
- The kills, from the release record and the job logs: at the release's last integration tip and on every `ci.yml` run on the release branches after it, at least one of the two desktop jobs was killed: `rustc` ended by `SIGKILL` with no `error[E...]` line, an empty `Caused by:`, exit 137, or the job lost with "The hosted runner lost communication with the server ... starves it for CPU/Memory". `chan-desktop` was green on one run and on one rerun; `chan-desktop-bin` was green on none. In the downstream run 46260268176 `aur-validate (chan-desktop)` died in `build()` (`could not compile chan-desktop (bin "chan-desktop")`, empty `Caused by:`), and in its retry 46267657553 in `check()`'s test binary, with `aur-bin-validate` lost to the runner. Both publish jobs were skipped, so nothing was pushed. The `chan` recipe, the same profile on a smaller binary, passed every time.
- Runner memory was the inferred cause from those signs before the local cgroup measurement below.

A second, separate cause: in the downstream run 46260268176, `aur-bin-validate` failed one minute in, before any compile. On the archive snapshot, `pacman -Su ... base-devel curl namcap sudo` (`packaging/distros/arch/build-in-container.sh:40-53`) gave up on `archive.archlinux.org` with "Operation too slow. Less than 1 bytes/sec transferred the last 10 seconds" for two signature files, and nothing retries it. The release record names earlier failures of that job at the archive's downgrade.

## Measurement and selected change

On the same `5e7508dd2` source tar in fresh Arch guests with four CPUs, a 16 GiB cgroup and swap disabled, the baseline `options=(!lto)` build() passed at a 14,385,655,808-byte peak (13.40 GiB), but check() reached the full 17,179,869,184-byte limit and OOM-killed the release `chan-desktop` compile. The `options=(!lto !debug)` candidate's build() peaked at 11,848,949,760 bytes (11.03 GiB), and check() compiled and ran the release test binary at a 12,563,079,168-byte peak (11.70 GiB), leaving 4,616,790,016 bytes (4.30 GiB, 26.9%) of headroom with no OOM event or swap use. The candidate check() then failed one unrelated ACL test in that pinned source revision; its memory result is valid, but that package check was not green. The full phase log and cgroup samples are in the round's packaging evidence.

The owner selected `options=(!lto !debug)` on 2026-11-30. It removes makepkg's `-C debuginfo=2` and the `chan-desktop-debug` split package; Cargo already strips the release binary. The desktop recipe and the AUR recipe contract now pin that option. The CI and downstream runs below are still required to establish the hosted-runner result.

## Desired contract

1. The `chan-desktop` recipe's `build()` and `check()` finish on a hosted `ubuntu-latest` runner on every run, in CI and in the downstream validation, with `check()` still testing a release build.
2. What changes in the recipe or the CI wrapper, and what it costs in time, is written where it is set.

## Boundaries

- A measurement first: the peak resident memory of `build()` and `check()` in an Arch container under a 16 GB cgroup limit and four CPUs, at the base and with each candidate.
- Candidates, cheapest first: `options=(!lto !debug)` in the recipe, which drops makepkg's `-C debuginfo=2` (the published recipe changes, so an AUR user's build changes too, and the `-debug` split package goes away); `AUR_CARGO_JOBS=1` in the wrapper; in CI only, a lighter profile override for `check()`, which changes what it proves; a larger runner (an owner decision).
- The archive stall is not this row's: it is a bounded retry of the base tools install in `build-in-container.sh`, a row of its own if wanted.
- Not changed: the chan recipe, the bin recipe's packaging, the release profile shipped by other channels.

## Acceptance

1. The measurement recorded: at the base, the guest run under the 16 GB limit is killed or peaks within a stated margin of it; with the chosen change, it finishes with the peak recorded.
2. Whatever the change sets in the recipe or the wrapper is held by a case in `scripts/check-build-matrix.py` or `packaging/distros/arch/test-build-in-ci.sh`, red without it; the AUR recipe contracts (`scripts/check-build-matrix.py:1374`) read no `options` today.
3. Two consecutive `ci.yml` runs with both AUR desktop jobs green, and a downstream dry run (`publish-downstream.yml`, publish off, targets `aur`) with `aur-validate (chan-desktop)` and `aur-bin-validate` green.

## Open points for the owner

- Whether to give the archive stall its own row now. Recommended: yes, small: a retry around the snapshot's `pacman` steps.
- Publishing v0.136.0 to the AUR once this lands, or waiting for v0.137.0. Recommended: wait; the next release publishes all three.
