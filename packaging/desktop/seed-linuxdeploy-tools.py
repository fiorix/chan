#!/usr/bin/env python3
"""Verify the pinned Linux AppImage bundler tools before Tauri can use them."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


MANIFEST = Path(__file__).with_name("linuxdeploy-tools.json")
NAMES = {
    arch: {
        f"AppRun-{arch}",
        f"linuxdeploy-07333c6-{arch}.AppImage",
        "linuxdeploy-plugin-appimage.AppImage",
    }
    for arch in ("x86_64", "aarch64")
}


def digest(path: Path) -> str:
    hashed = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            hashed.update(chunk)
    return hashed.hexdigest()


def atomic_copy(source: Path, target: Path) -> None:
    fd, temporary = tempfile.mkstemp(prefix=f".{target.name}.", dir=target.parent)
    try:
        with os.fdopen(fd, "wb") as output, source.open("rb") as input_file:
            shutil.copyfileobj(input_file, output)
        os.chmod(temporary, 0o755)
        os.replace(temporary, target)
    finally:
        Path(temporary).unlink(missing_ok=True)


def download(url: str, target: Path, expected: str) -> None:
    fd, temporary = tempfile.mkstemp(prefix=f".{target.name}.", dir=target.parent)
    try:
        os.close(fd)
        result = subprocess.run(
            [
                "curl", "-fsSL", "--retry", "3", "--connect-timeout", "15",
                "--max-time", "180", "-o", temporary, url,
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode:
            raise ValueError(f"{url}: curl failed ({result.returncode}): {result.stderr.strip()}")
        actual = digest(Path(temporary))
        if actual != expected:
            raise ValueError(f"{url}: SHA-256 {actual} does not match pinned {expected}")
        os.chmod(temporary, 0o755)
        os.replace(temporary, target)
    finally:
        Path(temporary).unlink(missing_ok=True)


def seed(manifest: Path, cache_home: Path, arch: str) -> None:
    if arch not in NAMES:
        raise ValueError(f"unsupported AppImage architecture: {arch}")
    tools = json.loads(manifest.read_text(encoding="utf-8"))[arch]
    if not isinstance(tools, list) or {item["name"] for item in tools} != NAMES[arch] or len(tools) != 3:
        raise ValueError(f"{manifest}: expected the three Tauri tool cache names for {arch}")
    source_dir = cache_home / "pinned-tauri-sources"
    tauri_dir = cache_home / "tauri"
    source_dir.mkdir(parents=True, exist_ok=True)
    tauri_dir.mkdir(parents=True, exist_ok=True)
    for item in tools:
        name, url, expected = item["name"], item["url"], item["sha256"]
        if not re.fullmatch(r"[0-9a-f]{64}", expected):
            raise ValueError(f"{manifest}: invalid SHA-256 for {name}")
        source = source_dir / f"{expected}-{name}"
        if not source.is_file() or digest(source) != expected:
            download(url, source, expected)
        atomic_copy(source, tauri_dir / name)
        print(f"verified Tauri AppImage tool: {name} sha256={expected}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache-home", required=True, type=Path)
    parser.add_argument("--manifest", type=Path, default=MANIFEST)
    parser.add_argument("--arch", default=platform.machine())
    args = parser.parse_args()
    try:
        seed(args.manifest, args.cache_home, args.arch)
    except (OSError, ValueError, KeyError, TypeError, json.JSONDecodeError) as error:
        print(f"error: cannot seed Tauri AppImage tools: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
