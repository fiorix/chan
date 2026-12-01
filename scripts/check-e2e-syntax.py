#!/usr/bin/env python3
"""Syntax-check the JavaScript no cargo or npm target reaches.

`scripts/e2e` is a harness whose only product is a verdict, and `desktop/src`
ships in every desktop release; a syntax error in either surfaces as a broken
run rather than a failed gate. `node --check` is the same check
`web-marketing-check` already runs over the marketing scripts.

A set that matches nothing is an error: a check that silently covers zero
files gates nothing.
"""

from __future__ import annotations

import fnmatch
import os
import re
import subprocess
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]

# Direct `process.argv[1]` comparisons break main-module guards when invoked
# through a symlinked path (such as macOS /tmp -> /private/tmp) because Node
# canonicalizes import.meta.url while process.argv[1] keeps the symlink, making
# an oracle silently exit 0. Forbid process.argv[1] across scripts/e2e/**/*.mjs
# outside scripts/e2e/is-main.mjs and its test.
DIRECT_ARGV1 = re.compile(r"\bprocess\.argv\s*\[\s*1\s*\]")
ARGV1_ALLOWED = frozenset({
    "scripts/e2e/is-main.mjs",
    "scripts/e2e/is-main.test.mjs",
})

# Each entry is a directory, a glob, and the reason the directory is gated,
# so a failure names what the file is for rather than only where it sits.
SOURCES = (
    ("scripts/e2e", "**/*.mjs", "browser-smoke and e2e harness"),
    ("desktop/src", "**/*.js", "desktop shell, shipped in every release"),
)


def node() -> str:
    return "node.exe" if sys.platform == "win32" else "node"


def collect(root: Path = ROOT) -> list[tuple[Path, str]]:
    found: list[tuple[Path, str]] = []
    for relative, pattern, what in SOURCES:
        directory = root / relative
        if not directory.is_dir():
            raise SystemExit(f"error: {relative} is missing; the tree moved")
        name_pattern = pattern.removeprefix("**/")
        matched: list[Path] = []
        for dirpath, dirnames, filenames in os.walk(directory):
            dirnames[:] = [d for d in dirnames if d != "node_modules"]
            base = Path(dirpath)
            for name in filenames:
                if not fnmatch.fnmatch(name, name_pattern):
                    continue
                path = base / name
                if "node_modules" in path.relative_to(directory).parts:
                    continue
                if path.is_file():
                    matched.append(path)
        matched.sort()
        if not matched:
            raise SystemExit(
                f"error: {relative}/{pattern} matched no files; "
                "the tree moved or the pattern is wrong"
            )
        found.extend((path, what) for path in matched)
    return found


def require_node() -> str:
    """Resolve node, or fail. A check that skips when its tool is missing
    gates nothing, which is the rule `scripts/lint-static.sh` already keeps."""
    exe = node()
    try:
        subprocess.run([exe, "--version"], capture_output=True, check=True)
    except (OSError, subprocess.CalledProcessError) as err:
        raise SystemExit(f"error: {exe} is required by e2e-check: {err}")
    return exe


def main() -> int:
    exe = require_node()
    files = collect()
    failures = 0
    for path, what in files:
        result = subprocess.run(
            [exe, "--check", str(path)],
            capture_output=True,
            text=True,
        )
        if result.returncode != 0:
            failures += 1
            rel = path.relative_to(ROOT)
            print(f"{rel}: {what}", file=sys.stderr)
            sys.stderr.write(result.stderr)
        elif path.suffix == ".mjs":
            rel_posix = path.relative_to(ROOT).as_posix()
            if rel_posix not in ARGV1_ALLOWED:
                text = path.read_text(encoding="utf-8")
                if DIRECT_ARGV1.search(text):
                    failures += 1
                    print(
                        f"{rel_posix}: direct process.argv[1] access is forbidden in "
                        "scripts/e2e/**/*.mjs; use isMain(import.meta.url) from "
                        "scripts/e2e/is-main.mjs for main-module guards",
                        file=sys.stderr,
                    )
    if failures:
        print(
            f"error: e2e-check failed for {failures} of {len(files)} files",
            file=sys.stderr,
        )
        return 1
    print(f"check-e2e-syntax: {len(files)} files")
    return 0


if __name__ == "__main__":
    sys.exit(main())
