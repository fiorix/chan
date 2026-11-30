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
TOOL_NAMES = {
    arch: {
        f"AppRun-{arch}",
        f"linuxdeploy-07333c6-{arch}.AppImage",
        "linuxdeploy-plugin-appimage.AppImage",
    }
    for arch in ("x86_64", "aarch64")
}
RUNTIME_NAMES = {arch: f"runtime-{arch}" for arch in TOOL_NAMES}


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


def manifest_items(manifest: Path, arch: str) -> list[dict[str, str]]:
    if arch not in TOOL_NAMES:
        raise ValueError(f"unsupported AppImage architecture: {arch}")
    data = json.loads(manifest.read_text(encoding="utf-8"))
    if arch not in data:
        raise ValueError(f"{manifest}: missing AppImage architecture {arch}")
    tools = data[arch]
    expected = TOOL_NAMES[arch] | {RUNTIME_NAMES[arch]}
    if not isinstance(tools, list) or {item["name"] for item in tools} != expected or len(tools) != 4:
        raise ValueError(f"{manifest}: expected three Tauri tools and one runtime for {arch}")
    return tools


def seed(manifest: Path, cache_home: Path, arch: str) -> None:
    tools = manifest_items(manifest, arch)
    source_dir = cache_home / "pinned-tauri-sources"
    tauri_dir = cache_home / "tauri"
    runtime_dir = cache_home / "runtime"
    source_dir.mkdir(parents=True, exist_ok=True)
    tauri_dir.mkdir(parents=True, exist_ok=True)
    runtime_dir.mkdir(parents=True, exist_ok=True)
    for item in tools:
        name, url, expected = item["name"], item["url"], item["sha256"]
        if not re.fullmatch(r"[0-9a-f]{64}", expected):
            raise ValueError(f"{manifest}: invalid SHA-256 for {name}")
        source = source_dir / f"{expected}-{name}"
        if not source.is_file() or digest(source) != expected:
            download(url, source, expected)
        target_dir = runtime_dir if name == RUNTIME_NAMES[arch] else tauri_dir
        atomic_copy(source, target_dir / name)
        print(f"verified Tauri AppImage tool: {name} sha256={expected}")


def verify_cache(manifest: Path, cache_home: Path, arch: str) -> None:
    manifest_items(manifest, arch)
    tauri_dir = cache_home / "tauri"
    allowed = set().union(*TOOL_NAMES.values())
    found = {
        path.name for path in tauri_dir.iterdir()
        if path.name.startswith("AppRun-") or path.name.endswith(".AppImage")
    }
    unexpected = found - allowed
    missing = TOOL_NAMES[arch] - found
    if unexpected or missing:
        raise ValueError(
            f"{tauri_dir}: unexpected AppImage tools {sorted(unexpected)}; missing {arch} tools {sorted(missing)}"
        )
    print(f"verified Tauri AppImage cache names for {arch}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache-home", required=True, type=Path)
    parser.add_argument("--manifest", type=Path, default=MANIFEST)
    parser.add_argument("--arch", default=platform.machine())
    parser.add_argument("--verify-cache", action="store_true")
    args = parser.parse_args()
    try:
        if args.verify_cache:
            verify_cache(args.manifest, args.cache_home, args.arch)
        else:
            seed(args.manifest, args.cache_home, args.arch)
    except (OSError, ValueError, KeyError, TypeError, json.JSONDecodeError) as error:
        print(f"error: cannot seed Tauri AppImage tools: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
