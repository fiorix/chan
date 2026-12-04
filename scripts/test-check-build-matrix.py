#!/usr/bin/env python3
"""Contract test for AUR package selection and saved-binary ownership, and
for the prebuilt chan-desktop-bin recipe's agreement with chan-desktop.

Each case writes a throwaway recipe whose check() holds one shape, most of
them beside the pinned `cargo test -p <pkgname>` call, and runs it through the
checker's `aur-recipe` entry point, which applies the rule build-matrix-check
applies to the real recipes. A refusal has to name the line the shape starts
on; a shape that selects nothing beyond the package has to pass. Nothing here
reads or writes the real recipes except the last case, which only reads them.

Python rather than shell like the Nix hash contract test beside it, because
build-matrix-check also runs on the Windows runner, where a native interpreter
would be handed MSYS paths.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path


CHECKER = Path(__file__).resolve().with_name("check-build-matrix.py")
ROOT = CHECKER.parents[1]
REAL_RECIPES = (
    "packaging/distros/arch/aur/chan/PKGBUILD.in",
    "packaging/distros/arch/aur/chan-desktop/PKGBUILD.in",
)
REAL_BIN_RECIPE = "packaging/distros/arch/aur/chan-desktop-bin/PKGBUILD.in"
FIXTURE = "PKGBUILD.in"
BIN_FIXTURE = "bin-PKGBUILD.in"
# Each prebuilt case is one edit to the real chan-desktop-bin recipe, checked
# against the real chan-desktop recipe; the refusal must say the text given,
# or None when the edited recipe must still pass.
BIN_CASES = (
    ("the real recipe passes", None, None),
    ("a dropped runtime dependency", ("    'systemd'\n", ""), "missing systemd"),
    ("an added runtime dependency", ("    'xdg-utils'\n", "    'xdg-utils'\n    'zlib'\n"), "extra zlib"),
    ("a reordered dependency list passes", ("    'gcc-libs'\n    'glibc'\n", "    'glibc'\n    'gcc-libs'\n"), None),
    ("no provides for chan-desktop", (' "chan-desktop=$pkgver")', ")"), "provides lacks 'chan-desktop=$pkgver'"),
    ("no conflict with chan", ("conflicts=('chan' ", "conflicts=("), "conflicts lacks 'chan'"),
    ("an architecture with no asset", ("arch=('x86_64')", "arch=('x86_64' 'aarch64')"), "arch must be ('x86_64')"),
)
# check() opens on line 3 and its commands follow cd and three exports.
REPLACED = 8
BESIDE = 9
# A refusal that names the recipe but no line, such as a check() with no
# cargo call left in it.
NO_LINE = 0


@dataclass(frozen=True)
class Case:
    name: str
    body: tuple[str, ...]
    # The line a refusal must name, NO_LINE for the file alone, or None when
    # the recipe must pass.
    line: int | None
    pkgname: str = "chan"
    # Text the refusal must also contain.
    says: str = ""
    # A single edit to the otherwise valid recipe, for artifact ownership.
    edit: tuple[str, str] | None = None
    at: str = ""


def pinned(pkgname: str = "chan") -> str:
    return f"    cargo test --frozen --release -p {pkgname}"


def beside(name: str, *shape: str, says: str = "") -> Case:
    return Case(name, (pinned(), *shape), BESIDE, says=says)


def replaced(name: str, shape: str, pkgname: str = "chan", says: str = "") -> Case:
    return Case(name, (shape,), REPLACED, pkgname, says)


def passes(name: str, *body: str, pkgname: str = "chan") -> Case:
    return Case(name, body, None, pkgname)


def desktop_option_override(name: str, extra: str) -> Case:
    option = "options=(!lto !debug)"
    return Case(
        name, (pinned("chan-desktop"),), NO_LINE,
        pkgname="chan-desktop", says=f"must set `{option}` once",
        edit=(option, f"{option}\n{extra}"),
    )


CASES = (
    passes("the pinned call alone", pinned()),
    passes("the pinned desktop call alone", pinned("chan-desktop"), pkgname="chan-desktop"),
    Case(
        "desktop debug option removed", (pinned("chan-desktop"),), NO_LINE,
        pkgname="chan-desktop", says="must set `options=(!lto !debug)` once",
        edit=("options=(!lto !debug)", "options=(!lto)"),
    ),
    Case(
        "desktop debug option overridden", (pinned("chan-desktop"),), NO_LINE,
        pkgname="chan-desktop", says="must set `options=(!lto !debug)` once",
        edit=("options=(!lto !debug)", "options=(!lto !debug)\noptions+=(debug)"),
    ),
    desktop_option_override("conditional indented debug append", "if [[ $CARCH == x86_64 ]]; then\n    options+=(debug)\nfi"),
    desktop_option_override("same-line debug append", 'pkgdesc="$pkgdesc"; options+=(debug)'),
    desktop_option_override("indexed debug assignment", "options[1]=debug"),
    desktop_option_override("declare replaces options", "declare -a options=(!lto)"),
    desktop_option_override("indented options replacement", " options=(!lto)"),
    desktop_option_override("unset options", "unset options"),
    # Words after `--` go to the test binaries, not to cargo.
    passes("test-binary arguments after --", pinned() + " -- --workspace"),
    passes("a whole-line comment", pinned(), "    # cargo test --frozen --release --workspace"),
    passes("a trailing comment", pinned() + " # --workspace"),
    passes("a quoted mention of cargo is not a call", pinned(), '    echo "cargo test --workspace"'),
    passes("a subcommand that builds nothing", "    cargo fetch --locked", pinned()),
    # makepkg defines pkgname in the recipe, so an expansion of it selects
    # the installed package however it is quoted.
    passes('-p "$pkgname"', '    cargo test --frozen --release -p "$pkgname"'),
    passes("-p ${pkgname}", "    cargo test --frozen --release -p ${pkgname}"),
    passes(
        '--package="$pkgname" in the desktop recipe',
        '    cargo test --frozen --release --package="$pkgname"',
        pkgname="chan-desktop",
    ),
    # Any other expansion could hold any selection, and the refusal names it.
    replaced(
        "a package named by another variable",
        '    cargo test --frozen --release -p "$p"',
        says="'$p' is a shell expansion",
    ),
    beside(
        "a variable beside the pinned selection",
        "    cargo test --frozen --release -p chan $EXTRA",
        says="'$EXTRA' is a shell expansion",
    ),
    beside(
        "a substitution inside a cargo call",
        "    cargo test --frozen --release -p chan `echo --workspace`",
        says="is a shell expansion",
    ),
    # A feature flag is how a test-only feature would reach the relinked
    # binary without widening the selection, so check() selects none.
    replaced(
        "--features",
        "    cargo test --frozen --release -p chan --features chan-workspace/test-hooks",
        says="--features",
    ),
    replaced(
        "--features=",
        "    cargo test --frozen --release -p chan --features=chan-workspace/test-hooks",
        says="--features",
    ),
    replaced("-F", "    cargo test --frozen --release -p chan -F chan-workspace/test-hooks", says="-F"),
    replaced("-FX", "    cargo test --frozen --release -p chan -Fchan-workspace/test-hooks", says="-F"),
    replaced("--all-features", "    cargo test --frozen --release -p chan --all-features", says="--all-features"),
    # cargo reads clustered short flags, so `-rp` is `--release -p`.
    replaced(
        "-p inside a short-flag cluster",
        "    cargo test --frozen -p chan -rp chan-server",
        says="chan-server",
    ),
    replaced(
        "-F inside a short-flag cluster",
        "    cargo test --frozen -p chan -rF chan-workspace/test-hooks",
        says="-F",
    ),
    # The pinned call widened in place.
    replaced("--workspace", "    cargo test --frozen --release --workspace", says="--workspace"),
    replaced(
        "--workspace in the desktop recipe",
        "    cargo test --frozen --release --workspace",
        pkgname="chan-desktop",
        says="--workspace",
    ),
    replaced("--all", "    cargo test --frozen --release --all", says="--all"),
    replaced(
        "a second -p",
        "    cargo test --frozen --release -p chan -p chan-server",
        says="chan-server",
    ),
    replaced(
        "no -p",
        "    cargo test --frozen --release",
        pkgname="chan-desktop",
        says="no `-p`",
    ),
    replaced("--package=", "    cargo test --frozen --release --package=chan-server"),
    replaced("-pX", "    cargo test --frozen --release -pchan-server"),
    replaced("--manifest-path", "    cargo test --manifest-path crates/chan-server/Cargo.toml"),
    replaced("make", "    make test"),
    replaced("a program named by a variable", '    "$CARGO" test --frozen --release -p chan'),
    Case("no cargo call left", ("    true",), NO_LINE, says="runs no cargo"),
    beside("a chained call", "    true && cargo test --frozen --release --workspace"),
    beside("a subshell", "    (cargo test --frozen --release --workspace)"),
    beside("a command substitution", "    x=$(cargo test --frozen --release --workspace)"),
    beside("behind command", "    command cargo test --frozen --release --workspace"),
    # A widened call beside the pinned one, hidden behind a word the
    # contract does not read.
    beside("behind timeout", "    timeout 60m cargo test --frozen --release --workspace"),
    beside("behind env with an assignment", "    env RUSTFLAGS=x cargo test --frozen --release --workspace"),
    beside("behind time -p", "    time -p cargo test --frozen --release --workspace"),
    beside("behind nice -n", "    nice -n 10 cargo test --frozen --release --workspace"),
    beside("behind sudo -u", "    sudo -u builder cargo test --frozen --release --workspace"),
    beside("behind !", "    ! cargo test --frozen --release --workspace"),
    beside("in a brace group", "    { cargo test --frozen --release --workspace; }"),
    beside("in a one-line if", "    if true; then cargo test --frozen --release --workspace; fi"),
    beside(
        "in a one-line for",
        '    for p in chan chan-server; do cargo test --frozen --release -p "$p"; done',
    ),
    beside("in backticks", "    : `cargo test --frozen --release --workspace`"),
    # bash starts a comment only at the beginning of a word.
    beside("a # inside a word", "    cargo test --frozen --release -p chan#x --workspace"),
    # An escaped space is part of the word, so the `#` after it is too and
    # the `;` still ends the command.
    beside(
        "an escaped space before #",
        "    cargo test --frozen --release -p chan -- x\\ #; cargo test --frozen --release --workspace",
    ),
    # A backslash inside a comment continues nothing, so the next line is a
    # command of its own.
    Case(
        "a backslash at the end of a comment",
        (pinned() + " # the next line is not this one's \\", "    cargo test --frozen --release --workspace"),
        BESIDE,
    ),
    # bash removes a backslash-newline outright, so a flag split across two
    # lines is one word.
    beside(
        "a flag split by a continuation",
        "    cargo test --frozen --release -p chan --work\\",
        "space",
    ),
)


def artifact(name: str, before: str, after: str, *, at: str = "", says: str) -> Case:
    return Case(name, (pinned(),), NO_LINE, says=says, edit=(before, after), at=at)


BUILD = "    cargo build --frozen --release -p chan"
COPY = "    install -Dm755 target/release/chan package-bin/chan"
INSTALL = '    install -Dm755 package-bin/chan "$pkgdir/usr/bin/chan"'
ARTIFACT_CASES = (
    artifact("installing the test build", INSTALL, INSTALL.replace("package-bin", "target/release"),
             at="install -Dm755 target/release/chan", says="must install the saved binary"),
    artifact("copy before the build", BUILD + "\n" + COPY, COPY + "\n" + BUILD,
             at=COPY, says="after the last cargo build"),
    artifact("a second build after the copy", COPY, COPY + "\n" + BUILD,
             at=COPY, says="after the last cargo build"),
    artifact("no saved copy", COPY + "\n", "", says="must save its release binary"),
    artifact("no binary install", INSTALL + "\n", "", says="must install the saved binary"),
    artifact("check overwrites the copy", pinned(), pinned() + "\n" + COPY,
             at=COPY, says="cannot prove this command preserves"),
    artifact("package overwrites the copy", INSTALL, COPY + "\n" + INSTALL,
             at=COPY, says="must install the saved binary"),
    artifact("copy to an unreadable variable", COPY, COPY.replace("package-bin/chan", '"$saved"'),
             at='install -Dm755 target/release/chan "$saved"', says="cannot prove this command preserves"),
    artifact("install from an unreadable variable", INSTALL, INSTALL.replace("package-bin/chan", '"$saved"'),
             at='install -Dm755 "$saved"', says="must install the saved binary"),
    artifact("check writes through a redirect", pinned(), pinned() + "\n    echo broken > package-bin/chan",
             at="echo broken", says="without shell control operators or redirections"),
    artifact("package writes through a redirect", INSTALL, INSTALL + "\n    echo broken >> package-bin/chan",
             at="echo broken", says="without shell control operators or redirections"),
    artifact("conditional copy after a failed build", BUILD + "\n" + COPY, BUILD + " || " + COPY.strip(),
             at=BUILD, says="without shell control operators or redirections"),
    artifact("check replaces the target directory", pinned(), "    CARGO_TARGET_DIR=package-bin " + pinned().strip(),
             at="CARGO_TARGET_DIR=package-bin cargo", says="cannot prove this command preserves"),
    artifact("cargo writes in the saved directory", pinned(), pinned() + " --target-dir package-bin",
             at=pinned(), says="cannot prove this command preserves"),
    artifact("cargo vendor writes the saved directory", pinned(), pinned() + "\n    cargo vendor package-bin",
             at="cargo vendor", says="cannot prove this command preserves"),
    artifact("check invokes an unreadable writer", pinned(), pinned() + "\n    python3 overwrite.py",
             at="python3 overwrite.py", says="cannot prove this command preserves"),
    artifact("package escapes its destination", INSTALL,
             INSTALL + '\n    install -Dm644 LICENSE "$pkgdir/../src/chan-$pkgver/package-bin/chan"',
             at="install -Dm644", says="cannot prove this command preserves"),
    artifact("copy without a build", BUILD + "\n", "",
             at=COPY, says="after the last cargo build"),
    artifact("two saved copies", COPY, COPY + "\n" + COPY + " # second copy",
             at=COPY + " # second copy", says="writes the saved binary twice"),
    artifact("two binary installs", INSTALL, INSTALL + "\n" + INSTALL + " # second install",
             at=INSTALL + " # second install", says="installs its binary twice"),
    artifact("build in another source directory", 'build() {\n    cd "chan-$pkgver"',
             'build() {\n    cd elsewhere', says="build() must start in chan-$pkgver"),
    artifact("build without its pinned target", 'build() {\n    cd "chan-$pkgver"\n    export RUSTUP_TOOLCHAIN=stable\n    export CARGO_TARGET_DIR=target',
             'build() {\n    cd "chan-$pkgver"\n    export RUSTUP_TOOLCHAIN=stable',
             says="build() must export"),
    artifact("a second build function", "build() {", "build() {\n}\nbuild() {",
             says="expected one `build() {` line"),
    artifact("metadata overwrites the installed binary", INSTALL,
             INSTALL + '\n    install -Dm644 LICENSE "$pkgdir/usr/bin/chan"',
             at="install -Dm644", says="cannot prove this command preserves"),
    artifact("metadata uses the binary directory", INSTALL,
             INSTALL + '\n    install -Dm644 chan -t "$pkgdir/usr/bin/"',
             at="install -Dm644", says="cannot prove this command preserves"),
    artifact("an entry-point link replaces the binary", INSTALL,
             '    ln -s chan "$pkgdir/usr/bin/chan"\n' + INSTALL,
             at="ln -s chan", says="cannot prove this command preserves"),
    Case("the name links pass", (pinned(),), None, edit=(
        INSTALL,
        INSTALL + '\n    ln -s chan "$pkgdir/usr/bin/chan-files"'
        '\n    ln -s chan "$pkgdir/usr/bin/chan-edit"'
        '\n    ln -s chan "$pkgdir/usr/bin/chan-term"',
    )),
    artifact("a link no entry point is named", INSTALL,
             INSTALL + '\n    ln -s chan "$pkgdir/usr/bin/chan-filez"',
             at="ln -s chan", says="cannot prove this command preserves"),
    Case("validating the name entries passes", (
        pinned(),
        "    desktop-file-validate packaging/distros/shared/chan-files.desktop",
        "    desktop-file-validate packaging/distros/shared/chan-edit.desktop",
        "    desktop-file-validate packaging/distros/shared/chan-term.desktop",
    ), None),
    artifact("validating another file is refused", pinned(),
             pinned() + "\n    desktop-file-validate packaging/distros/shared/other.desktop",
             at="other.desktop", says="cannot prove this command preserves"),
)


def recipe(case: Case) -> str:
    lines = (
        f"pkgname={case.pkgname}",
        "",
        "check() {",
        '    cd "chan-$pkgver"',
        "    export RUSTUP_TOOLCHAIN=stable",
        "    export CARGO_TARGET_DIR=target",
        "    export CHAN_PACKAGED=aur",
        *case.body,
        "}",
        "",
        "package() {",
        '    cd "chan-$pkgver"',
        f'    install -Dm755 package-bin/{case.pkgname} "$pkgdir/usr/bin/{case.pkgname}"',
        "}",
        "",
        "build() {",
        '    cd "chan-$pkgver"',
        "    export RUSTUP_TOOLCHAIN=stable",
        "    export CARGO_TARGET_DIR=target",
        "    export CHAN_PACKAGED=aur",
        f"    cargo build --frozen --release -p {case.pkgname}",
        f"    install -Dm755 target/release/{case.pkgname} package-bin/{case.pkgname}",
        "}",
    )
    text = "\n".join(lines) + "\n"
    if case.pkgname == "chan-desktop":
        text += "options=(!lto !debug)\n"
    if case.edit is not None:
        before, after = case.edit
        assert text.count(before) == 1, (case.name, before)
        text = text.replace(before, after)
    return text


def run(directory: Path, *recipes: str) -> tuple[int, str]:
    result = subprocess.run(
        [sys.executable, str(CHECKER), "aur-recipe", *recipes],
        cwd=directory,
        capture_output=True,
        text=True,
        check=False,
    )
    return result.returncode, result.stdout + result.stderr


def problem(case: Case, status: int, output: str) -> str | None:
    """Why OUTPUT is not the verdict CASE expects, or None when it is."""
    if case.line is None:
        if status == 0 and "build-matrix contract: PASS" in output:
            return None
        return f"expected a pass, got status {status}"
    line = case.line
    if case.at:
        line = next(i for i, text in enumerate(recipe(case).splitlines(), 1) if case.at in text)
    where = FIXTURE if line == NO_LINE else f"{FIXTURE}:{line}"
    refusals = [
        line
        for line in output.splitlines()
        if line.startswith(f"build-matrix contract: FAIL: {where}: ")
    ]
    if status != 1 or not refusals:
        return f"expected a refusal naming {where}, got status {status}"
    if case.says and not any(case.says in line for line in refusals):
        return f"the refusal does not say {case.says!r}"
    return None


def check_tauri_cli_pin_cases() -> tuple[int, int]:
    """Verify the tauri-cli pin contract catches drift across Makefile, workflows, and Cargo.lock."""
    desktop_text = (ROOT / "desktop/Makefile").read_text(encoding="utf-8")
    pin_match = re.search(r"^\s*TAURI_CLI_VERSION\s*\?=\s*(\S+)", desktop_text, re.MULTILINE)
    assert pin_match is not None, "desktop/Makefile missing TAURI_CLI_VERSION"
    pin = pin_match.group(1)
    major, minor, patch = (int(part) for part in pin.split("."))
    other_patch = f"{major}.{minor}.{patch + 1 if patch == 0 else patch - 1}"
    next_minor_runtime = f"{major}.{minor + 1}.0"
    matching_runtime = f"{major}.{minor}.4"

    base_lock = (
        "version = 4\n\n"
        "[[package]]\n"
        'name = "serde"\n'
        'version = "1.0.210"\n\n'
        "[[package]]\n"
        'name = "tauri"\n'
        f'version = "{matching_runtime}"\n'
    )

    cases: list[tuple[str, str | None, tuple[str, str, int] | None, str | None]] = [
        ("clean tree passes", None, None, None),
        (
            "workflow copy moved to floating major tauri-cli@2",
            ".github/workflows/release-desktop.yml",
            (f"tool: tauri-cli@{pin}", "tool: tauri-cli@2", 1),
            "install-action tool 'tauri-cli@2' must be",
        ),
        (
            "workflow copy moved to another exact version",
            ".github/workflows/ci.yml",
            (f"tool: tauri-cli@{pin}", f"tool: tauri-cli@{other_patch}", 1),
            f"install-action tool 'tauri-cli@{other_patch}' must be",
        ),
        (
            "workflow step uses floating sub-action taiki-e/install-action/tauri-cli",
            ".github/workflows/release-desktop.yml",
            (
                "uses: taiki-e/install-action@v2\n        with:\n"
                f"          tool: tauri-cli@{pin}",
                "uses: taiki-e/install-action/tauri-cli@v2",
                1,
            ),
            "taiki-e/install-action/tauri-cli floats",
        ),
        (
            "desktop/Makefile TAURI_CLI_VERSION moved to caret range",
            "desktop/Makefile",
            (f"TAURI_CLI_VERSION ?= {pin}", "TAURI_CLI_VERSION ?= ^2", 1),
            "TAURI_CLI_VERSION must be an exact X.Y.Z, found '^2'",
        ),
        (
            "desktop/Makefile override defeats the exact pin",
            "desktop/Makefile",
            (
                f"TAURI_CLI_VERSION ?= {pin}",
                f"TAURI_CLI_VERSION ?= {pin}\noverride TAURI_CLI_VERSION := ^2",
                1,
            ),
            "duplicate TAURI_CLI_VERSION assignment",
        ),
        (
            "desktop/Makefile export defeats the exact pin",
            "desktop/Makefile",
            (
                f"TAURI_CLI_VERSION ?= {pin}",
                f"TAURI_CLI_VERSION ?= {pin}\nexport TAURI_CLI_VERSION := ^2",
                1,
            ),
            "duplicate TAURI_CLI_VERSION assignment",
        ),
        (
            "desktop/Makefile double-colon assignment defeats the exact pin",
            "desktop/Makefile",
            (
                f"TAURI_CLI_VERSION ?= {pin}",
                f"TAURI_CLI_VERSION ?= {pin}\nTAURI_CLI_VERSION ::= ^2",
                1,
            ),
            "duplicate TAURI_CLI_VERSION assignment",
        ),
        (
            "desktop/Makefile triple-colon assignment defeats the exact pin",
            "desktop/Makefile",
            (
                f"TAURI_CLI_VERSION ?= {pin}",
                f"TAURI_CLI_VERSION ?= {pin}\nTAURI_CLI_VERSION :::= ^2",
                1,
            ),
            "duplicate TAURI_CLI_VERSION assignment",
        ),
        (
            "workflow copy replaced by cargo install",
            ".github/workflows/release-desktop.yml",
            (
                "uses: taiki-e/install-action@v2\n        with:\n"
                f"          tool: tauri-cli@{pin}",
                "run: cargo install tauri-cli",
                1,
            ),
            "cargo install tauri-cli bypasses the pinned install-action",
        ),
        (
            "workflow copy uses a block scalar tool",
            ".github/workflows/release-desktop.yml",
            (f"tool: tauri-cli@{pin}", "tool: |", 1),
            "install-action tool must be a scalar value",
        ),
        (
            "workflow copy replaced by cargo install with flags",
            ".github/workflows/release-desktop.yml",
            (
                "uses: taiki-e/install-action@v2\n        with:\n"
                f"          tool: tauri-cli@{pin}",
                "run: cargo install --locked tauri-cli",
                1,
            ),
            "cargo install tauri-cli bypasses the pinned install-action",
        ),
        (
            "workflow copy replaced by floating cargo install",
            ".github/workflows/release-desktop.yml",
            (
                "uses: taiki-e/install-action@v2\n        with:\n"
                f"          tool: tauri-cli@{pin}",
                "run: cargo install tauri-cli@^2",
                1,
            ),
            "cargo install tauri-cli bypasses the pinned install-action",
        ),
        (
            "workflow copy replaced by cargo binstall",
            ".github/workflows/release-desktop.yml",
            (
                "uses: taiki-e/install-action@v2\n        with:\n"
                f"          tool: tauri-cli@{pin}",
                "run: cargo binstall -y tauri-cli",
                1,
            ),
            "cargo binstall tauri-cli bypasses the pinned install-action",
        ),
        (
            "workflow tool value on a following line",
            ".github/workflows/release-desktop.yml",
            (f"tool: tauri-cli@{pin}", "tool:\n            tauri-cli@2", 1),
            "install-action tool must be a scalar value",
        ),
        (
            "workflow tool in a flow mapping",
            ".github/workflows/release-desktop.yml",
            (f"with:\n          tool: tauri-cli@{pin}", "with: { tool: tauri-cli@2 }", 1),
            "install-action tool must be a scalar value",
        ),
        (
            "Cargo.lock tauri minor bumped ahead of TAURI_CLI_VERSION",
            "Cargo.lock",
            (f'version = "{matching_runtime}"', f'version = "{next_minor_runtime}"', 1),
            f"locked tauri {next_minor_runtime} ({major}.{minor + 1}) differs from",
        ),
    ]

    failures = 0
    for label, target_rel, mutation, expected_text in cases:
        with tempfile.TemporaryDirectory(prefix="chan-tauri-pin-contract.") as scratch:
            tree = Path(scratch)
            (tree / "desktop").mkdir(parents=True)
            (tree / ".github/workflows").mkdir(parents=True)
            shutil.copy2(ROOT / "desktop/Makefile", tree / "desktop/Makefile")
            for wf in sorted((ROOT / ".github/workflows").glob("*.yml")):
                shutil.copy2(wf, tree / ".github/workflows" / wf.name)
            (tree / "Cargo.lock").write_text(base_lock, encoding="utf-8")

            expected_where = ""
            if target_rel is not None and mutation is not None:
                before, after, max_replace = mutation
                target_file = tree / target_rel
                original = target_file.read_text(encoding="utf-8")
                assert before in original, (label, target_rel, before)
                mutated = original.replace(before, after, max_replace)
                target_file.write_text(mutated, encoding="utf-8")
                needle = next(
                    (line for line in after.splitlines()[1:] if "TAURI_CLI_VERSION" in line),
                    after.splitlines()[0],
                )
                line_no = next(
                    idx
                    for idx, line in enumerate(mutated.splitlines(), start=1)
                    if needle in line
                )
                expected_where = f"{target_rel}:{line_no}: "

            result = subprocess.run(
                [sys.executable, str(CHECKER), "tauri-cli-pin", str(tree)],
                capture_output=True,
                text=True,
                check=False,
            )
            output = result.stdout + result.stderr
            if expected_text is None:
                ok = result.returncode == 0 and "build-matrix contract: PASS" in output
            else:
                ok = (
                    result.returncode == 1
                    and f"build-matrix contract: FAIL: {expected_where}" in output
                    and expected_text in output
                )
            if ok:
                print(f"ok - tauri-cli-pin: {label}")
            else:
                failures += 1
                print(
                    f"not ok - tauri-cli-pin: {label} (expected {expected_where!r})\n"
                    f"{output.rstrip()}",
                    file=sys.stderr,
                )
    return failures, len(cases)


def check_appimage_workflow_cases() -> tuple[int, int]:
    release = ".github/workflows/release.yml"
    desktop = ".github/workflows/release-desktop.yml"
    check = '          scripts/check-desktop-entries.py --appimage "$payload"\n'
    cases = (
        ("both release architectures check the payload", None, None, None),
        ("release amd64 and arm64 refuse a missing check", release, check, ""),
        (
            "release arm64 refuses an amd64-only check",
            release,
            "      - name: Sign the AppImage updater payload\n",
            "      - if: matrix.package_arch == 'amd64'\n        name: Sign the AppImage updater payload\n",
        ),
        (
            "release amd64 refuses an arm64-only check",
            release,
            "      - name: Sign the AppImage updater payload\n",
            "      - if: matrix.package_arch == 'arm64'\n        name: Sign the AppImage updater payload\n",
        ),
        (
            "release refuses a later step-level architecture condition",
            release,
            "      - name: Sign the AppImage updater payload\n        working-directory: chan\n",
            "      - name: Sign the AppImage updater payload\n"
            "        if: matrix.package_arch == 'amd64'\n        working-directory: chan\n",
        ),
        (
            "release refuses a check hidden inside a shell condition",
            release,
            check,
            '          if false; then\n            scripts/check-desktop-entries.py --appimage "$payload"\n          fi\n',
        ),
        (
            "release refuses set +e before the check",
            release,
            check,
            '          set +e\n          scripts/check-desktop-entries.py --appimage "$payload"\n',
        ),
        (
            "release refuses set -x +e before the check",
            release,
            check,
            '          set -x +e\n          scripts/check-desktop-entries.py --appimage "$payload"\n',
        ),
        (
            "release refuses set +ue before the check",
            release,
            check,
            '          set +ue\n          scripts/check-desktop-entries.py --appimage "$payload"\n',
        ),
        (
            "release refuses set +o errexit before the check",
            release,
            check,
            '          set +o errexit\n          scripts/check-desktop-entries.py --appimage "$payload"\n',
        ),
        (
            "release refuses a sign step that continues on error",
            release,
            "      - name: Sign the AppImage updater payload\n        working-directory: chan\n",
            "      - name: Sign the AppImage updater payload\n"
            "        continue-on-error: true\n        working-directory: chan\n",
        ),
        (
            "release refuses a computed continue-on-error value",
            release,
            "      - name: Sign the AppImage updater payload\n        working-directory: chan\n",
            "      - name: Sign the AppImage updater payload\n"
            "        continue-on-error: ${{ true }}\n        working-directory: chan\n",
        ),
        (
            "release refuses a quoted continue-on-error value",
            release,
            "      - name: Sign the AppImage updater payload\n        working-directory: chan\n",
            "      - name: Sign the AppImage updater payload\n"
            "        continue-on-error: 'true'\n        working-directory: chan\n",
        ),
        ("manual Linux dry run refuses a missing check", desktop, check, ""),
        (
            "manual Linux dry run refuses a check hidden inside a shell condition",
            desktop,
            check,
            '          if false; then\n            scripts/check-desktop-entries.py --appimage "$payload"\n          fi\n',
        ),
        ("manual Linux dry run needs desktop-file-utils", desktop, "            desktop-file-utils\n", ""),
    )
    failures = 0
    with tempfile.TemporaryDirectory(prefix="chan-appimage-workflow-contract.") as scratch:
        tree = Path(scratch)
        (tree / ".github/workflows").mkdir(parents=True)
        for label, target, before, after in cases:
            for relative in (release, desktop):
                text = (ROOT / relative).read_text(encoding="utf-8")
                if relative == target:
                    assert before is not None and after is not None and text.count(before) == 1
                    text = text.replace(before, after, 1)
                (tree / relative).write_text(text, encoding="utf-8")
            result = subprocess.run(
                [sys.executable, str(CHECKER), "appimage-workflow", str(tree)],
                capture_output=True,
                text=True,
                check=False,
            )
            output = result.stdout + result.stderr
            if target is None:
                ok = result.returncode == 0 and "build-matrix contract: PASS" in output
            else:
                ok = result.returncode == 1 and target in output
            if ok:
                print(f"ok - appimage-workflow: {label}")
            else:
                failures += 1
                print(f"not ok - appimage-workflow: {label}: {output.rstrip()}", file=sys.stderr)
    return failures, len(cases)


def check_release_build_id_cases() -> tuple[int, int]:
    release = ".github/workflows/release.yml"
    desktop = ".github/workflows/release-desktop.yml"
    command = '              & $gitBash scripts/check-release-build-id.sh $expectedVersion $name (Join-Path $installDir "$name.exe")\n'
    cases = [
        ("both installed packages are checked", None, None, None),
        ("gate runs verifier tests", "Makefile", "\tbash scripts/test-check-release-build-id.sh\n", ""),
        ("commented verifier tests fail", "Makefile", "\tbash scripts/test-check-release-build-id.sh\n", "\t# bash scripts/test-check-release-build-id.sh\n"),
        (
            "checkout-root staging fails", release,
            "          mkdir -p target/release-artifacts target/staging\n          cp target/release/chan.exe",
            "          mkdir -p release-artifacts staging\n          cp target/release/chan.exe",
        ),
        (
            "extra checkout-root artifact write fails", release,
            "          mkdir -p target/release-artifacts target/staging\n          cp target/release/chan.exe",
            "          mkdir -p target/release-artifacts target/staging\n          mkdir -p release-artifacts\n          cp target/release/chan.exe",
        ),
    ]
    for relative in (release, desktop):
        cases.extend((
            ("missing installed check", relative, command, ""),
            ("commented installed check", relative, command, command.replace("& $gitBash", "# & $gitBash")),
            ("PATH bash resolution", relative, command, command.replace("& $gitBash", "bash")),
            ("only CLI identity checked", relative, 'foreach ($name in @("chan", "chan-desktop"))', 'foreach ($name in @("chan"))'),
            ("failed identity is fatal", relative, 'throw "Installed $name does not identify the clean release commit"', 'Write-Output "Installed $name does not identify the clean release commit"'),
        ))
    failures = 0
    with tempfile.TemporaryDirectory(prefix="chan-release-build-id-contract.") as scratch:
        tree = Path(scratch)
        (tree / ".github/workflows").mkdir(parents=True)
        for label, target, before, after in cases:
            for relative in (release, desktop, "Makefile"):
                text = (ROOT / relative).read_text(encoding="utf-8")
                if relative == target:
                    assert before is not None and after is not None and text.count(before) == 1, (label, relative)
                    text = text.replace(before, after, 1)
                (tree / relative).write_text(text, encoding="utf-8")
            result = subprocess.run(
                [sys.executable, str(CHECKER), "release-build-id", str(tree)],
                capture_output=True, text=True, check=False,
            )
            output = result.stdout + result.stderr
            ok = (result.returncode == 0 and "build-matrix contract: PASS" in output) if target is None else (
                result.returncode == 1 and target in output
            )
            if ok:
                print(f"ok - release-build-id: {label}")
            else:
                failures += 1
                print(f"not ok - release-build-id: {label}: {output.rstrip()}", file=sys.stderr)
    return failures, len(cases)


def check_aur_downstream_cases() -> tuple[int, int]:
    relative = ".github/workflows/publish-downstream.yml"
    original = (ROOT / relative).read_text(encoding="utf-8")
    checkout = "ref: ${{ github.event_name == 'workflow_dispatch' && (!inputs.publish && inputs.source_ref || inputs.tag) || github.event.workflow_run.head_sha }}"
    guard = "if: ${{ github.event_name == 'workflow_dispatch' && inputs.source_ref != '' && inputs.publish }}"
    validator_guard = "- name: Reject branch source when publishing\n        " + guard
    validation_if = "- name: Validate branch source inputs\n        if: ${{ github.event_name == 'workflow_dispatch' }}"
    auth_skip = "        inputs.source_ref == '' &&\n"
    archive = 'git archive --format=tar --prefix="chan-$version/" HEAD | gzip -n'
    local_source = 'echo "AUR_LOCAL_SOURCE=$PWD/target/aur-branch-source/chan-$version.tar.gz" >> "$GITHUB_ENV"'
    reuse = "if: steps.recipe.outputs.present == 'true' && !(github.event_name == 'workflow_dispatch' && inputs.source_ref != '' && !inputs.publish)"
    cases = (
        ("branch dry run is held", None, None, False, ""),
        ("source_ref input is required", "      source_ref:\n        description: Branch or commit SHA to validate for AUR with publish=false\n        required: false\n        type: string\n", "", False, "source_ref"),
        ("guard job cannot continue on error", "    name: Validate downstream dispatch inputs\n    runs-on: ubuntu-latest\n", "    name: Validate downstream dispatch inputs\n    runs-on: ubuntu-latest\n    continue-on-error: true\n", False, "whole guard job changed"),
        ("guard job cannot change its shell", "    name: Validate downstream dispatch inputs\n    runs-on: ubuntu-latest\n", "    name: Validate downstream dispatch inputs\n    runs-on: ubuntu-latest\n    defaults:\n      run:\n        shell: pwsh\n", False, "whole guard job changed"),
        ("guard step cannot continue behind a comment", "          fi\n\n  # Docker and Cachix", "          fi\n  # note\n        continue-on-error: true\n\n  # Docker and Cachix", False, "whole guard job changed"),
        ("source validator cannot name a bracket secret", "      - name: Render, build, install, and smoke\n        env:\n", "      - name: Render, build, install, and smoke\n        env:\n          LEAK: ${{ secrets['AUR_SSH_PRIVATE_KEY'] }}\n", False, "must not name secrets or permissions"),
        ("source validator cannot name all secrets", "      - name: Render, build, install, and smoke\n        env:\n", "      - name: Render, build, install, and smoke\n        env:\n          LEAK: ${{ toJSON(secrets) }}\n", False, "must not name secrets or permissions"),
        ("workflow env cannot name a secret", "\njobs:\n", "\nenv:\n  LEAK: ${{ secrets.AUR_SSH_PRIVATE_KEY }}\n\njobs:\n", False, "publishing secrets must not reach workflow-level env"),
        ("binary validator cannot hold a write token", "  aur-bin-validate:\n", "  aur-bin-validate:\n    permissions:\n      contents: write\n", False, "must not name secrets or permissions"),
        ("workflow default token remains read-only", "permissions:\n  contents: read\n", "permissions:\n  contents: write\n", False, "workflow default permissions"),
        ("source build cannot receive github.token", "      - name: Render, build, install, and smoke\n        env:\n", "      - name: Render, build, install, and smoke\n        env:\n          GH_TOKEN: ${{ github.token }}\n", False, "must not receive github.token"),
        ("new write-token job is refused", "\n  dispatch-guard:\n", "\n  unreviewed-writer:\n    runs-on: ubuntu-latest\n    permissions:\n      contents: write\n    steps:\n      - run: true\n\n  dispatch-guard:\n", False, "unreviewed write-token permissions"),
        ("new inherited-secret job is refused", "\n  dispatch-guard:\n", "\n  unreviewed-call:\n    uses: owner/repo/.github/workflows/other.yml@main\n    secrets: inherit\n\n  dispatch-guard:\n", False, "inherited publishing secrets"),
        ("case-insensitive status bypass is refused", "  launchpad:\n    needs: dispatch-guard\n    if: >-\n", "  launchpad:\n    needs: dispatch-guard\n    if: >-\n      Always() &&\n", False, "status function bypasses"),
        ("AUR auth if cannot move the skip behind OR", "        (inputs.targets == 'all' || inputs.targets == 'aur') &&\n        inputs.source_ref == '' &&\n", "        (inputs.targets == 'all' || inputs.targets == 'aur') ||\n        inputs.source_ref == '' &&\n", 0, "AUR dispatch condition changed"),
        ("AUR publish if cannot append a dispatch arm", "        !contains(github.event.workflow_run.head_branch, '-')))\n    needs: [aur-auth, aur-validate]", "        !contains(github.event.workflow_run.head_branch, '-'))) ||\n      (github.event_name == 'workflow_dispatch' && inputs.targets == 'aur')\n    needs: [aur-auth, aur-validate]", False, "AUR dispatch condition changed"),
        ("dispatch guard is required", "  dispatch-guard:\n", "  dispatch-guard-removed:\n", False, "dispatch-guard"),
        ("dispatch guard validates inputs", validation_if, "- name: Validate branch source inputs\n        if: false", False, "input validation step changed"),
        ("dispatch guard cannot have a job if", "    name: Validate downstream dispatch inputs\n    runs-on: ubuntu-latest\n", "    name: Validate downstream dispatch inputs\n    if: false\n    runs-on: ubuntu-latest\n", False, "guard must run unconditionally"),
        ("dispatch guard cannot mask refusal", '              echo "::error::source_ref requires publish=false"\n              exit 1', '              echo "::error::source_ref requires publish=false"\n              true || exit 1', False, "input validation step changed"),
        ("dispatch guard live if", validation_if, "- name: Validate branch source inputs\n        # if: ${{ github.event_name == 'workflow_dispatch' }}\n        if: false", False, "input validation step changed"),
        ("dispatch guard passes input through env", "          SOURCE_REF: ${{ inputs.source_ref }}", "          SOURCE_REF: bad", False, "input validation step changed"),
        ("dispatch guard checks tag", 'if [[ ! "$RELEASE_TAG" =~ ^v[0-9]+\\.[0-9]+\\.[0-9]+$ ]]; then', 'if false; then', False, "input validation step changed"),
        ("dispatch guard checks targets", 'if [ "$TARGETS" != aur ]; then', 'if false; then', False, "input validation step changed"),
        ("dispatch guard checks ref namespace", '[[ "$SOURCE_REF" == refs/* ]] ||', 'false ||', False, "input validation step changed"),
        ("Docker and Cachix depend on dispatch guard", "  context:\n    name: publication context\n    needs: dispatch-guard\n", "  context:\n    name: publication context\n", False, "needs: dispatch-guard"),
        ("COPR chan depends on dispatch guard", "    name: COPR chan trigger\n    needs: dispatch-guard\n", "    name: COPR chan trigger\n", False, "needs: dispatch-guard"),
        ("COPR desktop depends on dispatch guard", "    name: COPR chan-desktop trigger\n    needs: dispatch-guard\n", "    name: COPR chan-desktop trigger\n", False, "needs: dispatch-guard"),
        ("Launchpad depends on dispatch guard", "  launchpad:\n    needs: dispatch-guard\n", "  launchpad:\n", False, "needs: dispatch-guard"),
        ("Launchpad needs must be live", "  launchpad:\n    needs: dispatch-guard\n", "  launchpad:\n    # needs: dispatch-guard\n", False, "missing live needs: dispatch-guard"),
        ("AUR auth waits for guard", "    needs: dispatch-guard\n    runs-on: ubuntu-latest\n    outputs:\n", "    runs-on: ubuntu-latest\n    outputs:\n", 0, "missing live needs: dispatch-guard"),
        ("AUR source waits for input validation", "    needs: dispatch-guard\n    strategy:\n", "    strategy:\n", False, "missing live needs: dispatch-guard"),
        ("AUR binary waits for input validation", "    needs: dispatch-guard\n    runs-on: ubuntu-latest\n    env:\n", "    runs-on: ubuntu-latest\n    env:\n", False, "missing live needs: dispatch-guard"),
        ("Homebrew auth waits for guard", "    needs: dispatch-guard\n    runs-on: ubuntu-latest\n    outputs:\n", "    runs-on: ubuntu-latest\n    outputs:\n", -1, "missing live needs: dispatch-guard"),
        ("Homebrew validation waits for guard", "    needs: dispatch-guard\n    runs-on: macos-latest\n", "    runs-on: macos-latest\n", False, "missing live needs: dispatch-guard"),
        ("context cannot bypass guard", "  context:\n    name: publication context\n    needs: dispatch-guard\n    if: >-\n", "  context:\n    name: publication context\n    needs: dispatch-guard\n    if: >-\n      always() &&\n", False, "status function bypasses"),
        ("COPR cannot bypass guard", "    name: COPR chan trigger\n    needs: dispatch-guard\n    if: >-\n", "    name: COPR chan trigger\n    needs: dispatch-guard\n    if: >-\n      !cancelled() &&\n", False, "status function bypasses"),
        ("Launchpad cannot bypass guard", "  launchpad:\n    needs: dispatch-guard\n    if: >-\n", "  launchpad:\n    needs: dispatch-guard\n    if: >-\n      always() &&\n", False, "status function bypasses"),
        ("Homebrew cannot bypass guard", "  homebrew-publish:\n    if: >-\n", "  homebrew-publish:\n    if: >-\n      !cancelled() &&\n", False, "status function bypasses"),
        ("Homebrew depends on dispatch guard", "needs: [dispatch-guard, homebrew-auth, homebrew-validate]", "needs: [homebrew-auth, homebrew-validate]", False, "missing live dispatch-guard need"),
        ("AUR auth skips branch source", auth_skip, "", 0, "source_ref must only skip"),
        ("AUR publish skips branch source", auth_skip, "", 1, "source_ref must only skip"),
        ("AUR binary publish skips branch source", auth_skip, "", 2, "source_ref must only skip"),
        ("source validator refuses publishing", validator_guard, "- name: Reject branch source when publishing\n        if: false", False, "branch source guard step changed"),
        ("binary validator refuses publishing", validator_guard, "- name: Reject branch source when publishing\n        if: false", True, "branch source guard step changed"),
        ("source validator guard must be live", validator_guard, "- name: Reject branch source when publishing\n        # " + guard + "\n        if: false", False, "branch source guard step changed"),
        ("unreviewed secret job is refused", "\n  dispatch-guard:\n", "\n  unreviewed-secret:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ${{ secrets.TEST_KEY }}\n\n  dispatch-guard:\n", False, "unreviewed publishing secret"),
        ("source_ref cannot reach workflow env", "\njobs:\n", "\nenv:\n  SOURCE_REF: ${{ inputs.source_ref }}\n\njobs:\n", False, "workflow-level env"),
        ("source checkout keeps the publish tag", checkout, "ref: ${{ github.event_name == 'workflow_dispatch' && (inputs.source_ref || inputs.tag) || github.event.workflow_run.head_sha }}", False, "source_ref"),
        ("binary checkout reads the branch", checkout, "ref: ${{ github.event_name == 'workflow_dispatch' && inputs.tag || github.event.workflow_run.head_sha }}", True, "source_ref"),
        ("source build archives the branch", archive, "git archive --format=tar --prefix=chan-$version/ inputs.tag | gzip -n", False, "git archive"),
        ("binary build archives the branch", archive, "git archive --format=tar --prefix=chan-$version/ inputs.tag | gzip -n", True, "git archive"),
        ("source build passes its local archive", local_source, "echo AUR_LOCAL_SOURCE= >> \"$GITHUB_ENV\"", False, "AUR_LOCAL_SOURCE"),
        ("binary build does not reuse a tag asset", reuse, "if: steps.recipe.outputs.present == 'true'", False, "source_ref"),
        ("publisher cannot read source_ref", "      PKGBASE: ${{ matrix.pkgbase }}\n    steps:\n", "      PKGBASE: ${{ matrix.pkgbase }}\n      SOURCE_REF: ${{ inputs.source_ref }}\n    steps:\n", False, "source_ref must only skip"),
        ("publisher needs validation", "needs: [aur-auth, aur-validate]", "needs: [aur-auth]", False, "needs:"),
    )
    failures = 0
    with tempfile.TemporaryDirectory(prefix="chan-aur-downstream-contract.") as scratch:
        root = Path(scratch)
        path = root / relative
        path.parent.mkdir(parents=True)
        for label, before, after, occurrence, expected in cases:
            workflow = original
            if before is not None:
                matches = list(re.finditer(re.escape(before), workflow))
                assert matches, (label, before)
                index = -1 if occurrence is True else int(occurrence)
                match = matches[index]
                workflow = workflow[:match.start()] + after + workflow[match.end():]
            path.write_text(workflow, encoding="utf-8")
            result = subprocess.run(
                [sys.executable, str(CHECKER), "aur-downstream", str(root)],
                capture_output=True, text=True, check=False,
            )
            output = result.stdout + result.stderr
            ok = result.returncode == 0 if before is None else result.returncode == 1 and expected in output
            if ok:
                print(f"ok - aur-downstream: {label}")
            else:
                failures += 1
                print(f"not ok - aur-downstream: {label}: {output.rstrip()}", file=sys.stderr)
    return failures, len(cases)


def check_aur_dispatch_input_cases() -> tuple[int, int]:
    if os.name == "nt":
        print("SKIP AUR dispatch input values: POSIX shell runs in Linux CI")
        return 0, 0
    workflow = (ROOT / ".github/workflows/publish-downstream.yml").read_text(encoding="utf-8")
    match = re.search(
        r"(?m)^      - name: Validate branch source inputs\n.*?^        run: \|\n(?P<body>(?:^          [^\n]*\n)+)",
        workflow, re.DOTALL,
    )
    assert match, "missing downstream dispatch input validation step"
    script = "\n".join(line[10:] for line in match.group("body").splitlines())
    sha = "7f36814644032d8f44bcf10133bcf1e0906455c0"
    cases = (
        ("no branch source keeps the old dispatch path", "", "v0.136.0", "all", "true", True),
        ("branch SHA is accepted", sha, "v0.136.0", "aur", "false", True),
        ("plain branch is accepted", "v0137/a-packaging", "v0.136.0", "aur", "false", True),
        ("source_ref refuses publishing", sha, "v0.136.0", "aur", "true", False),
        ("source_ref refuses other targets", sha, "v0.136.0", "all", "false", False),
        ("source_ref refuses a multiline tag", sha, "v0.136.0\nINJECTED=1", "aur", "false", False),
        ("source_ref refuses a prerelease tag", sha, "v0.136.0-rc1", "aur", "false", False),
        ("source_ref refuses a pull ref", "refs/pull/1/head", "v0.136.0", "aur", "false", False),
        ("source_ref refuses a leading dash", "-branch", "v0.136.0", "aur", "false", False),
        ("source_ref refuses an invalid branch", "bad..branch", "v0.136.0", "aur", "false", False),
        ("source_ref refuses shell text", "$(printf injected)", "v0.136.0", "aur", "false", False),
    )
    failures = 0
    for label, source_ref, tag, targets, publish, accepted in cases:
        environment = {**os.environ, "SOURCE_REF": source_ref, "RELEASE_TAG": tag, "TARGETS": targets, "PUBLISH": publish}
        result = subprocess.run(["bash", "-c", script], cwd=ROOT, env=environment, capture_output=True, text=True, check=False)
        ok = (result.returncode == 0) == accepted
        if ok:
            print(f"ok - aur-dispatch: {label}")
        else:
            failures += 1
            print(f"not ok - aur-dispatch: {label}: status {result.returncode}: {result.stdout}{result.stderr}", file=sys.stderr)
    return failures, len(cases)


def main() -> int:
    failures = 0
    with tempfile.TemporaryDirectory(prefix="chan-aur-contract.") as scratch:
        directory = Path(scratch)
        for case in (*CASES, *ARTIFACT_CASES):
            (directory / FIXTURE).write_text(recipe(case), encoding="utf-8")
            status, output = run(directory, FIXTURE)
            reason = problem(case, status, output)
            if reason is None:
                print(f"ok - {case.name}")
            else:
                failures += 1
                print(f"not ok - {case.name}: {reason}\n{output.rstrip()}", file=sys.stderr)
    with tempfile.TemporaryDirectory(prefix="chan-aur-bin-contract.") as scratch:
        directory = Path(scratch)
        real = (ROOT / REAL_BIN_RECIPE).read_text(encoding="utf-8")
        source = str(ROOT / REAL_RECIPES[1])
        for name, edit, says in BIN_CASES:
            text = real
            if edit is not None:
                assert text.count(edit[0]) == 1, (name, edit[0])
                text = text.replace(edit[0], edit[1])
            (directory / BIN_FIXTURE).write_text(text, encoding="utf-8")
            result = subprocess.run(
                [sys.executable, str(CHECKER), "aur-bin-recipe", BIN_FIXTURE, source],
                cwd=directory,
                capture_output=True,
                text=True,
                check=False,
            )
            output = result.stdout + result.stderr
            if says is None:
                ok = result.returncode == 0 and "build-matrix contract: PASS" in output
            else:
                ok = result.returncode == 1 and f"FAIL: {BIN_FIXTURE}: " in output and says in output
            if ok:
                print(f"ok - chan-desktop-bin: {name}")
            else:
                failures += 1
                print(f"not ok - chan-desktop-bin: {name}\n{output.rstrip()}", file=sys.stderr)
    status, output = run(ROOT, *REAL_RECIPES)
    if status == 0 and "build-matrix contract: PASS" in output:
        print("ok - the real recipes")
    else:
        failures += 1
        print(f"not ok - the real recipes: status {status}\n{output.rstrip()}", file=sys.stderr)
    pin_failures, pin_total = check_tauri_cli_pin_cases()
    failures += pin_failures
    appimage_failures, appimage_total = check_appimage_workflow_cases()
    failures += appimage_failures
    build_id_failures, build_id_total = check_release_build_id_cases()
    failures += build_id_failures
    aur_downstream_failures, aur_downstream_total = check_aur_downstream_cases()
    failures += aur_downstream_failures
    aur_dispatch_failures, aur_dispatch_total = check_aur_dispatch_input_cases()
    failures += aur_dispatch_failures
    total = len(CASES) + len(ARTIFACT_CASES) + len(BIN_CASES) + 1 + pin_total + appimage_total + build_id_total + aur_downstream_total + aur_dispatch_total
    if failures:
        print(f"build-matrix contract test: {failures} of {total} cases failed", file=sys.stderr)
        return 1
    print(f"build-matrix contract test: all {total} cases passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
