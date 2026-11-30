"""Verify the pinned Linux AppImage bundler tools before Tauri can use them."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import struct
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
    items = manifest_items(manifest, arch)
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
    source_dir = cache_home / "pinned-tauri-sources"
    for item in items:
        name, expected = item["name"], item["sha256"]
        if name == RUNTIME_NAMES[arch]:
            continue
        target = tauri_dir / name
        if name == f"linuxdeploy-07333c6-{arch}.AppImage":
            source = source_dir / f"{expected}-{name}"
            if digest(source) != expected:
                raise ValueError(f"{source}: pristine linuxdeploy source does not match pinned SHA-256")
            pristine, bundled = source.read_bytes(), target.read_bytes()
            if len(bundled) != len(pristine):
                raise ValueError(f"{target}: linuxdeploy length differs from its pinned source")
            if bundled == pristine:
                raise ValueError(f"{target}: tauri-bundler left linuxdeploy unpatched; it may have used another tools directory or dd may have failed")
            if bundled[:8] != pristine[:8] or bundled[11:] != pristine[11:]:
                raise ValueError(f"{target}: linuxdeploy changed outside bytes 8-10 of its pinned source")
            if bundled[8:11] != b"\0\0\0":
                raise ValueError(f"{target}: linuxdeploy bytes 8-10 are not zero")
        elif digest(target) != expected:
            raise ValueError(f"{target}: post-bundle tool does not match pinned SHA-256")
    print(f"verified pinned Tauri AppImage cache names, hashes and linuxdeploy patch for {arch}")


def writable_runtime_ranges(runtime: bytes) -> list[tuple[int, int]]:
    if runtime[:6] != b"\x7fELF\x02\x01":
        raise ValueError("pinned AppImage runtime is not a little-endian ELF64 binary")
    section_offset = struct.unpack_from("<Q", runtime, 0x28)[0]
    entry_size, count, names_index = struct.unpack_from("<HHH", runtime, 0x3A)
    if entry_size < 40 or count == 0 or names_index >= count or section_offset + entry_size * count > len(runtime):
        raise ValueError("pinned AppImage runtime has an invalid ELF section table")
    headers = [struct.unpack_from("<IIQQQQ", runtime, section_offset + index * entry_size) for index in range(count)]
    names_offset, names_size = headers[names_index][4:6]
    if names_offset + names_size > len(runtime):
        raise ValueError("pinned AppImage runtime has invalid ELF section names")
    names = runtime[names_offset : names_offset + names_size]
    writable = {b".digest_md5", b".upd_info", b".sha256_sig", b".sig_key"}
    ranges = []
    for name_offset, _type, _flags, _address, offset, size in headers:
        if name_offset >= len(names):
            raise ValueError("pinned AppImage runtime has an invalid ELF section")
        section_name = names[name_offset:].split(b"\0", 1)[0]
        if section_name in writable:
            if offset + size > len(runtime):
                raise ValueError("pinned AppImage runtime has an invalid writable ELF section")
            ranges.append((offset, offset + size))
    return ranges


def verify_runtime(manifest: Path, cache_home: Path, arch: str, image: Path) -> None:
    items = manifest_items(manifest, arch)
    item = next(item for item in items if item["name"] == RUNTIME_NAMES[arch])
    runtime_path = cache_home / "runtime" / item["name"]
    if digest(runtime_path) != item["sha256"]:
        raise ValueError(f"{runtime_path}: runtime does not match pinned SHA-256")
    runtime = runtime_path.read_bytes()
    with image.open("rb") as bundle:
        embedded = bundle.read(len(runtime))
    if len(embedded) != len(runtime):
        raise ValueError(f"{image}: AppImage is shorter than the pinned runtime")
    ranges = writable_runtime_ranges(runtime)
    for index, (expected, actual) in enumerate(zip(runtime, embedded)):
        if expected != actual and not any(start <= index < end for start, end in ranges):
            raise ValueError(f"{image}: embedded runtime differs from the pinned runtime at byte {index}")
    print(f"verified pinned AppImage runtime in {image}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache-home", required=True, type=Path)
    parser.add_argument("--manifest", type=Path, default=MANIFEST)
    parser.add_argument("--arch", default=platform.machine())
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--verify-cache", action="store_true")
    mode.add_argument("--verify-runtime", type=Path, metavar="APPIMAGE")
    args = parser.parse_args()
    action = "seed Tauri AppImage tools"
    try:
        if args.verify_cache:
            action = "verify Tauri AppImage cache"
            verify_cache(args.manifest, args.cache_home, args.arch)
        elif args.verify_runtime:
            action = "verify pinned AppImage runtime"
            verify_runtime(args.manifest, args.cache_home, args.arch, args.verify_runtime)
        else:
            seed(args.manifest, args.cache_home, args.arch)
    except (OSError, ValueError, KeyError, TypeError, struct.error, StopIteration, json.JSONDecodeError) as error:
        print(f"error: cannot {action}: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
