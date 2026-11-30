#!/usr/bin/env python3
"""Exercise desktop and mobile Tauri CLI version pinning, build recipes, and staging."""

from __future__ import annotations

import hashlib
import json
import os
import re
import runpy
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
ROOT_MAKEFILE = ROOT / "Makefile"
MAKEFILE = ROOT / "desktop/Makefile"
APPIMAGE_CONFIG = ROOT / "desktop/src-tauri/tauri.appimage.conf.json"
APPIMAGE_TEMPLATE = ROOT / "desktop/src-tauri/appimage.desktop"
STAGER = ROOT / "scripts/stage-candidate-linux-desktop-packages.sh"
VERSION = "0.109.0-rc0"
STALE_TAURI_VERSION = "2.13.0"


def fixture_env() -> dict[str, str]:
    env = os.environ.copy()
    # Recursive make otherwise inherits the caller's overrides and flags.
    for key in ("CARGO", "MAKEFLAGS", "GNUMAKEFLAGS", "MAKELEVEL", "MFLAGS"):
        env.pop(key, None)
    return env


CARGO_LOOKUP = r"""
import os
import shutil
import subprocess
import sys
from pathlib import Path

args = sys.argv[1:]
if not args or args[0] != "tauri":
    sys.exit(f"expected cargo tauri, got {args!r}")
paths = os.environ["PATH"].split(os.pathsep)
cargo_bin = str(Path(os.environ.get("CARGO_HOME", str(Path.home() / ".cargo"))) / "bin")
if cargo_bin not in paths:
    paths.insert(0, cargo_bin)
executable = shutil.which("cargo-tauri", path=os.pathsep.join(paths))
if executable is None:
    sys.exit("cargo-tauri not found")
try:
    Path(executable).resolve().relative_to(Path(__file__).resolve().parent.parent)
except ValueError:
    sys.exit("cargo-tauri outside fixture root")
sys.exit(subprocess.call([executable, *args[1:]]))
"""

CARGO = "#!/usr/bin/env python3\n" + CARGO_LOOKUP

TAURI = r"""#!/usr/bin/env python3
import hashlib
import json
import os
import re
import shutil
import sys
from pathlib import Path

args = sys.argv[1:]
if args and args[0] == "tauri":
    args = args[1:]
if args == ["--version"]:
    reported = os.environ.get("PATH_TAURI_VERSION") or os.environ["EXPECTED_TAURI_VERSION"]
    print(f"tauri-cli {reported}")
    sys.exit(0)
if args and args[0] == "ios":
    with Path(os.environ["TAURI_RECORD"]).open("a") as record:
        record.write(json.dumps({"via": "path", "args": args}) + "\n")
    sys.exit(0)
if not args or args[0] not in ("build", "bundle"):
    sys.exit("expected tauri build or bundle")
config = json.loads(Path("tauri.conf.json").read_text())
if "--config" in args:
    index = args.index("--config")
    try:
        raw = args[index + 1]
        override = json.loads(raw if raw.startswith("{") else Path(raw).read_text())
    except (IndexError, ValueError, OSError):
        sys.exit("invalid --config JSON or file")
    config.update(override)
version = config["version"]
if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?", version):
    sys.exit("`tauri.conf.json > version` must be a semver string")
bundles = []
if "--bundles" in args:
    index = args.index("--bundles")
    try:
        bundles = args[index + 1].split(",")
    except IndexError:
        sys.exit("missing --bundles value")
    if not bundles or any(bundle not in ("deb", "rpm", "appimage") for bundle in bundles):
        sys.exit("invalid --bundles value")
elif args[0] == "build" and "--no-bundle" not in args and "-" in version and os.environ.get("TEST_UNAME") == "Linux":
    sys.exit(f'invalid version "{version}": contains invalid character')
if args[0] == "build" and config.get("productName") != "Chan":
    sys.exit("the compiled runtime must keep productName Chan")
if "appimage" in bundles:
    cache_home = Path(os.environ.get("XDG_CACHE_HOME", ""))
    if not cache_home.is_absolute():
        sys.exit("missing isolated XDG_CACHE_HOME")
    arch = os.environ.get("TEST_MACHINE", "x86_64")
    manifest = json.loads((Path.cwd().parents[1] / "packaging/desktop/linuxdeploy-tools.json").read_text())
    for item in manifest[arch]:
        name = item["name"]
        directory = "runtime" if name.startswith("runtime-") else "tauri"
        target = cache_home / directory / name
        if not target.is_file() or hashlib.sha256(target.read_bytes()).hexdigest() != item["sha256"]:
            sys.exit(f"Tauri did not receive verified {name}")
        if directory == "runtime" and os.environ.get("LDAI_RUNTIME_FILE") != str(target):
            sys.exit("Tauri did not receive the pinned runtime path")
if os.environ.get("TAURI_FAIL_COMMAND") == args[0]:
    sys.exit("simulated Tauri bundle failure")
entry = {"via": "path", "args": args} if os.environ.get("RECORD_VIA_PATH") == "1" else args
with Path(os.environ["TAURI_RECORD"]).open("a") as record:
    record.write(json.dumps(entry) + "\n")
"""

UNAME = """#!/usr/bin/env bash
case "${1:-}" in
    -s) printf '%s\\n' "${TEST_UNAME:-Linux}" ;;
    -m) printf '%s\\n' "${TEST_MACHINE:-x86_64}" ;;
    *) echo 'expected uname -s or -m' >&2; exit 2 ;;
esac
"""

PINNED_TAURI = r"""#!/usr/bin/env python3
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

args = sys.argv[1:]
# A direct path run spells the subcommand as cargo does when it spawns it.
if args and args[0] == "tauri":
    args = args[1:]
installed_fresh = Path(__file__).with_name(".installed-pinned").exists()
reported_version = (
    os.environ["EXPECTED_TAURI_VERSION"]
    if installed_fresh
    else (os.environ.get("LOCAL_TAURI_VERSION") or os.environ["EXPECTED_TAURI_VERSION"])
)
if args == ["--version"]:
    print(f"tauri-cli {reported_version}")
    sys.exit(0)
if args and args[0] == "ios":
    with Path(os.environ["TAURI_RECORD"]).open("a") as record:
        record.write(
            json.dumps({"via": "pinned", "version": reported_version, "args": args}) + "\n"
        )
    if args[:2] == ["ios", "build"] and os.environ.get("SIMULATE_XCODE_PHASE") == "1":
        phase = subprocess.run(
            [
                "cargo",
                "tauri",
                "ios",
                "xcode-script",
                "-v",
                "--platform",
                "iOS Simulator",
                "--configuration",
                "Debug",
                "arm64",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if phase.returncode != 0:
            sys.exit(
                f"simulated Xcode build phase failed ({phase.returncode}): "
                f"{phase.stdout}{phase.stderr}"
            )
    sys.exit(0)
if not args or args[0] not in ("build", "bundle"):
    sys.exit("expected tauri build or bundle")
config = json.loads(Path("tauri.conf.json").read_text())
if "--config" in args:
    index = args.index("--config")
    try:
        raw = args[index + 1]
        override = json.loads(raw if raw.startswith("{") else Path(raw).read_text())
    except (IndexError, ValueError, OSError):
        sys.exit("invalid --config JSON or file")
    config.update(override)
version = config["version"]
if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?", version):
    sys.exit("`tauri.conf.json > version` must be a semver string")
bundles = []
if "--bundles" in args:
    index = args.index("--bundles")
    try:
        bundles = args[index + 1].split(",")
    except IndexError:
        sys.exit("missing --bundles value")
    if not bundles or any(bundle not in ("deb", "rpm", "appimage") for bundle in bundles):
        sys.exit("invalid --bundles value")
elif args[0] == "build" and "--no-bundle" not in args and "-" in version and os.environ.get("TEST_UNAME") == "Linux":
    sys.exit(f'invalid version "{version}": contains invalid character')
if "appimage" in bundles:
    cache_home = Path(os.environ.get("XDG_CACHE_HOME", ""))
    if not cache_home.is_absolute():
        sys.exit("missing isolated XDG_CACHE_HOME")
    arch = os.environ.get("TEST_MACHINE", "x86_64")
    manifest = json.loads((Path.cwd().parents[1] / "packaging/desktop/linuxdeploy-tools.json").read_text())
    for item in manifest[arch]:
        name = item["name"]
        directory = "runtime" if name.startswith("runtime-") else "tauri"
        target = cache_home / directory / name
        if not target.is_file() or hashlib.sha256(target.read_bytes()).hexdigest() != item["sha256"]:
            sys.exit(f"Tauri did not receive verified {name}")
        if directory == "runtime" and os.environ.get("LDAI_RUNTIME_FILE") != str(target):
            sys.exit("Tauri did not receive the pinned runtime path")
if os.environ.get("TAURI_FAIL_COMMAND") == args[0]:
    sys.exit("simulated Tauri bundle failure")
with Path(os.environ["TAURI_RECORD"]).open("a") as record:
    record.write(
        json.dumps({"via": "pinned", "version": reported_version, "args": args}) + "\n"
    )
"""

FAKE_BUNDLE = r"""
if "appimage" in bundles:
    arch = os.environ.get("TEST_MACHINE", "x86_64")
    cache_home = Path(os.environ["XDG_CACHE_HOME"])
    linuxdeploy = cache_home / "tauri" / f"linuxdeploy-07333c6-{arch}.AppImage"
    bundled_tool = bytearray(linuxdeploy.read_bytes())
    bundled_tool[8:11] = b"\0\0\0"
    linuxdeploy.write_bytes(bundled_tool)
    runtime = bytearray((cache_home / "runtime" / f"runtime-{arch}").read_bytes())
    runtime[0xC0:0xD0] = b"x" * 16
    wrong_runtime = os.environ.get("TAURI_WRONG_RUNTIME")
    if wrong_runtime == "head":
        runtime[20] ^= 1
    elif wrong_runtime in ("1", "tail"):
        runtime[-1] ^= 1
    package_arch = {"x86_64": "amd64", "aarch64": "arm64"}[arch]
    image = Path.cwd().parents[1] / "target/release/bundle/appimage" / f"{config['productName']}_{version}_{package_arch}.AppImage"
    if image.parent.exists():
        shutil.rmtree(image.parent)
    image.parent.mkdir(parents=True)
    if config["productName"] == "chan-desktop":
        template = Path(config["bundle"]["linux"]["deb"]["desktopTemplate"]).read_text()
        if "Name=Chan\n" not in template or "StartupWMClass={{exec}}\n" not in template:
            sys.exit("AppImage template changed the display name or window class")
    if os.environ.get("TAURI_SKIP_IMAGE") != "1":
        image.write_bytes(runtime + b"fixture bundle")
    if os.environ.get("TEST_SIGNED", "1") == "1":
        image.with_suffix(image.suffix + ".sig").write_bytes(b"signature fixture")
    broken = os.environ.get("TEST_APPIMAGE_BREAK")
    if broken == "missing":
        image.unlink()
    elif broken == "multiple":
        image.with_name(f"{config['productName']}_{version}_other.AppImage").write_bytes(b"other image")
    elif broken in ("destination", "signature destination"):
        name = f"Chan_{version}_{package_arch}.AppImage"
        if broken == "signature destination":
            name += ".sig"
        (image.parent / name).write_bytes(b"existing artifact")
    if os.environ.get("TAURI_ROGUE_CACHE") == "1":
        (cache_home / "tauri" / "rogue.AppImage").write_bytes(b"untracked tool")
"""
TAURI += FAKE_BUNDLE
PINNED_TAURI += FAKE_BUNDLE

CARGO_INSTALL = r"""#!/usr/bin/env python3
import json
import os
import subprocess
import sys
from pathlib import Path

args = sys.argv[1:]
if args and args[0] == "install":
    if "tauri-cli" not in args:
        sys.exit("fake cargo install: missing tauri-cli package")
    if "--locked" not in args:
        sys.exit("fake cargo install: missing --locked")
    if "--force" not in args:
        sys.exit("fake cargo install: missing --force")
    if "--version" not in args or "--root" not in args:
        sys.exit("fake cargo install: missing --version or --root")
    ver = args[args.index("--version") + 1]
    root = Path(args[args.index("--root") + 1])
    standin = os.environ.get("PINNED_STANDIN", "")
    if not standin:
        sys.exit("fake cargo install: no PINNED_STANDIN")
    bin_dir = root / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    dest = bin_dir / "cargo-tauri"
    dest.write_text(Path(standin).read_text())
    dest.chmod(0o755)
    (bin_dir / ".installed-pinned").write_text(ver)
    install_record = os.environ.get("INSTALL_RECORD")
    if install_record:
        with Path(install_record).open("a") as handle:
            handle.write(json.dumps({"version": ver, "root": str(root)}) + "\n")
    sys.exit(0)

""" + CARGO_LOOKUP

XCODEBUILD_STANDIN = r"""#!/usr/bin/env python3
import os
import sys
from pathlib import Path

products = Path(os.environ["TEST_BUILT_PRODUCTS_DIR"])
(products / "Chan.app").mkdir(parents=True, exist_ok=True)
if "-showBuildSettings" in sys.argv[1:]:
    print(f"    BUILT_PRODUCTS_DIR = {products}")
"""

XCRUN_STANDIN = r"""#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

record = os.environ.get("XCRUN_RECORD")
if record:
    with Path(record).open("a") as handle:
        handle.write(json.dumps(sys.argv[1:]) + "\n")
"""


def pinned_tauri_cli_version(makefile: str) -> str:
    match = re.search(r"^\s*TAURI_CLI_VERSION\s*\?=\s*(\S+)", makefile, re.MULTILINE)
    if match is None:
        raise AssertionError("desktop/Makefile missing TAURI_CLI_VERSION")
    return match.group(1)


def same_minor_stale_version(pin: str) -> str:
    major, minor, patch = pin.split(".")
    stale_patch = max(0, int(patch) - 2) if int(patch) else 1
    return f"{major}.{minor}.{stale_patch}"


def executable(path: Path, content: str) -> None:
    path.write_text(content)
    path.chmod(0o755)


def fixture_runtime() -> bytes:
    runtime = bytearray(0x200)
    runtime[:6] = b"\x7fELF\x02\x01"
    names = b"\0.shstrtab\0.digest_md5\0"
    runtime[0x80 : 0x80 + len(names)] = names
    struct.pack_into("<Q", runtime, 0x28, 0x100)
    struct.pack_into("<HHH", runtime, 0x3A, 64, 3, 1)
    struct.pack_into("<IIQQQQ", runtime, 0x100 + 64, 1, 3, 0, 0, 0x80, len(names))
    struct.pack_into("<IIQQQQ", runtime, 0x100 + 128, 11, 1, 0, 0, 0xC0, 16)
    return bytes(runtime)


def seed_fixture(root: Path) -> None:
    script = root / "packaging/desktop/seed-linuxdeploy-tools.py"
    script.parent.mkdir(parents=True)
    shutil.copyfile(ROOT / "packaging/desktop/seed-linuxdeploy-tools.py", script)
    sources = root / "source-tools"
    sources.mkdir()
    manifest = {}
    for arch in ("x86_64", "aarch64"):
        tools = []
        for name in (
            f"AppRun-{arch}",
            f"linuxdeploy-07333c6-{arch}.AppImage",
            "linuxdeploy-plugin-appimage.AppImage",
            f"runtime-{arch}",
        ):
            source = sources / f"{arch}-{name}"
            source.write_bytes(fixture_runtime() if name.startswith("runtime-") else f"fixture {arch} {name}".encode())
            tools.append(
                {"name": name, "url": source.as_uri(), "sha256": hashlib.sha256(source.read_bytes()).hexdigest()}
            )
        manifest[arch] = tools
    (script.parent / "linuxdeploy-tools.json").write_text(json.dumps(manifest))


def fixture(root: Path, makefile: str, version: str) -> tuple[Path, Path]:
    desktop = root / "desktop"
    config = desktop / "src-tauri/tauri.conf.json"
    bin_dir = root / "bin"
    config.parent.mkdir(parents=True)
    bin_dir.mkdir()
    (desktop / "Makefile").write_text(makefile)
    (root / "Makefile").write_text("web:\n\t@:\n")
    seed_fixture(root)
    config.write_text(json.dumps({"version": version, "productName": "Chan"}))
    for source in (APPIMAGE_CONFIG, APPIMAGE_TEMPLATE):
        if source.exists():
            (config.parent / source.name).write_bytes(source.read_bytes())
    scripts = root / "scripts"
    scripts.mkdir()
    for name in ("check-desktop-entries.py", "smoke-built-devserver.sh"):
        executable(scripts / name, "#!/bin/sh\ntest -f \"${2:-$1}\"\n")
    for name in ("xdg-open", "xdg-mime"):
        executable(bin_dir / name, "#!/bin/sh\nexit 0\n")
    executable(bin_dir / "cargo", CARGO)
    executable(bin_dir / "cargo-tauri", TAURI)
    executable(bin_dir / "uname", UNAME)
    return desktop, bin_dir


def fixture_pinned(root: Path, makefile: str, version: str, cargo_script: str) -> tuple[Path, Path]:
    desktop = root / "desktop"
    config = desktop / "src-tauri/tauri.conf.json"
    bin_dir = root / "bin"
    config.parent.mkdir(parents=True)
    bin_dir.mkdir()
    (desktop / "Makefile").write_text(makefile)
    (root / "Makefile").write_text("web:\n\t@:\n")
    seed_fixture(root)
    config.write_text(json.dumps({"version": version, "productName": "Chan"}))
    for source in (APPIMAGE_CONFIG, APPIMAGE_TEMPLATE):
        if source.exists():
            (config.parent / source.name).write_bytes(source.read_bytes())
    executable(bin_dir / "cargo", cargo_script)
    executable(bin_dir / "uname", UNAME)
    pinned_src = root / "pinned-src"
    pinned_src.mkdir()
    executable(pinned_src / "cargo-tauri", PINNED_TAURI)
    return desktop, bin_dir


TOOLS = ("make", "sh", "bash", "env", "node", "python3", "cp", "mkdir", "chmod", "mv", "curl", "grep")
IOS_EXTRA_TOOLS = ("rm", "sed", "head")


def closed_tools(root: Path, extra: tuple[str, ...] = ()) -> Path:
    tools = root / "tools"
    tools.mkdir()
    for name in (*TOOLS, *extra):
        target = sys.executable if name == "python3" else shutil.which(name)
        if not target:
            raise AssertionError(f"harness setup failed: {name} does not resolve on the host PATH")
        link = tools / name
        if not link.exists():
            os.symlink(Path(target).resolve(), link)
    return tools


def check_pinned_calls(
    makefile: str,
    version: str,
    expected: list[list[str]],
    cargo_script: str,
    preinstall: bool,
    path_standin: bool,
    label: str,
    *,
    local_version: str | None = None,
    path_version: str | None = None,
    expected_via: str = "pinned",
    expected_installs: int | None = None,
    target: str = "build",
) -> None:
    expected_pin = pinned_tauri_cli_version(makefile)
    with tempfile.TemporaryDirectory(prefix="chan-desktop-pinned-") as temporary:
        root = Path(temporary)
        desktop, bin_dir = fixture_pinned(root, makefile, version, cargo_script)
        if path_standin:
            executable(bin_dir / "cargo-tauri", TAURI)
        if preinstall:
            pinned = root / ".build-tools/tauri-cli/bin/cargo-tauri"
            pinned.parent.mkdir(parents=True)
            executable(pinned, PINNED_TAURI)
        record = root / "calls.jsonl"
        install_record = root / "installs.jsonl"
        env = fixture_env()
        env.pop("LOCAL_TAURI_VERSION", None)
        env.pop("PATH_TAURI_VERSION", None)
        tools = closed_tools(root)
        probe = subprocess.run(
            ["sh", "-c", "command -v cargo-tauri"],
            env={**env, "PATH": str(tools)},
            capture_output=True,
            text=True,
            check=False,
        )
        if probe.returncode == 0:
            raise AssertionError(
                f"{label}: harness precondition failed: cargo-tauri still resolves"
                f" on the closed tool PATH ({probe.stdout.strip()})"
            )
        env.update(
            PATH=f"{bin_dir}{os.pathsep}{tools}",
            CARGO_HOME=str(root / "cargo-home"),
            TAURI_RECORD=str(record),
            INSTALL_RECORD=str(install_record),
            TEST_UNAME="Linux",
            PINNED_STANDIN=str(root / "pinned-src/cargo-tauri"),
            EXPECTED_TAURI_VERSION=expected_pin,
            RECORD_VIA_PATH="1",
        )
        if local_version is not None:
            env["LOCAL_TAURI_VERSION"] = local_version
        if path_version is not None:
            env["PATH_TAURI_VERSION"] = path_version
        result = subprocess.run(
            ["make", "-C", str(desktop), target],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode:
            raise AssertionError(f"{label}: make build failed: {result.stdout}{result.stderr}")
        calls = [json.loads(line) for line in record.read_text().splitlines()] if record.exists() else []
        installs = (
            [json.loads(line) for line in install_record.read_text().splitlines()]
            if install_record.exists()
            else []
        )
        if expected_installs is not None and len(installs) != expected_installs:
            raise AssertionError(
                f"{label}: expected {expected_installs} cargo install calls, got {installs!r}"
            )
        for item in installs:
            if item.get("version") != expected_pin:
                raise AssertionError(f"{label}: installed {item!r}, expected {expected_pin}")
        matching_calls = [
            call["args"]
            for call in calls
            if isinstance(call, dict)
            and call.get("via") == expected_via
            and (expected_via != "pinned" or call.get("version") == expected_pin)
        ]
        if not matching_calls or len(matching_calls) != len(calls):
            raise AssertionError(
                f"{label}: expected only {expected_via!r} ({expected_pin}) records, got {calls!r}"
            )
        if matching_calls != expected:
            raise AssertionError(f"{label}: expected {expected!r}, got {matching_calls!r}")


def check_version_comparison_mutant(makefile: str, *, patch_only: bool = False) -> None:
    """Prove missing or partial version comparisons cannot accept stale tools."""
    needle = '[ "$$actual" = "$$expected" ]'
    if makefile.count(needle) != 2:
        raise AssertionError(
            f"expected 2 occurrences of {needle!r} in desktop/Makefile, got {makefile.count(needle)}"
        )
    comparison = '[ "$${actual%.*}" = "$${expected%.*}" ]' if patch_only else "true"
    mutant = makefile.replace(needle, comparison)
    stale = same_minor_stale_version(pinned_tauri_cli_version(makefile)) if patch_only else STALE_TAURI_VERSION
    for label, preinstall, path_standin, local_ver, path_ver in (
        ("mutant stale local", True, False, stale, None),
        ("mutant stale PATH", False, True, None, stale),
    ):
        failed_as_expected = False
        try:
            check_pinned_calls(
                mutant,
                VERSION,
                expected_dashed(),
                cargo_script=CARGO_INSTALL,
                preinstall=preinstall,
                path_standin=path_standin,
                label=label,
                local_version=local_ver,
                path_version=path_ver,
                expected_via="pinned",
                expected_installs=1,
            )
        except AssertionError:
            failed_as_expected = True
        if not failed_as_expected:
            raise AssertionError(f"{label}: version-comparison mutant unexpectedly passed")


def check_ios_lookup_mutants(root_makefile: str, desktop_makefile: str) -> None:
    home_bin = "$${CARGO_HOME:-$$HOME/.cargo}/bin:"
    if home_bin not in root_makefile:
        raise AssertionError("mobile PATH is missing Cargo home")
    old_path = root_makefile.replace(home_bin, "")
    cargo_outer = re.sub(
        r'^(IOS_TAURI = PATH="[^"]+") .*$',
        r'\1 $(CARGO) tauri',
        old_path,
        flags=re.MULTILINE,
    )
    if cargo_outer == old_path:
        raise AssertionError("outer-cargo mutation did not apply")
    for name, mutant in (("Cargo home omitted", old_path), ("I8 outer cargo with old PATH", cargo_outer)):
        try:
            check_ios_targets(mutant, desktop_makefile)
        except AssertionError:
            print(f"RED: {name} refused")
        else:
            raise AssertionError(f"{name}: lookup mutant unexpectedly passed")


def check_ios_targets(root_makefile: str, desktop_makefile: str) -> None:
    """Prove ios-dev, ios-build, ios-install-sim, and ios-install-device run the pinned CLI."""
    expected_pin = pinned_tauri_cli_version(desktop_makefile)
    targets: tuple[tuple[str, list[str], list[list[str]]], ...] = (
        ("ios-dev", [], [["ios", "dev"]]),
        (
            "ios-build",
            [],
            [
                ["ios", "build", "--debug", "-t", "aarch64-sim", "--ci"],
                [
                    "ios",
                    "xcode-script",
                    "-v",
                    "--platform",
                    "iOS Simulator",
                    "--configuration",
                    "Debug",
                    "arm64",
                ],
            ],
        ),
        (
            "ios-install-sim",
            ["IOS_SIM=TestSim"],
            [
                ["ios", "build", "--debug", "-t", "aarch64-sim", "--ci"],
                [
                    "ios",
                    "xcode-script",
                    "-v",
                    "--platform",
                    "iOS Simulator",
                    "--configuration",
                    "Debug",
                    "arm64",
                ],
            ],
        ),
        (
            "ios-install-device",
            ["IOS_DEVICE=dev-1"],
            [
                ["ios", "build", "-t", "aarch64", "--ci"],
                [
                    "ios",
                    "xcode-script",
                    "-v",
                    "--platform",
                    "iOS Simulator",
                    "--configuration",
                    "Debug",
                    "arm64",
                ],
            ],
        ),
    )

    for scenario, preinstall, path_standin, cargo_home_standin, expected_installs in (
        ("only pinned .build-tools", True, False, False, 0),
        ("stale global PATH 2.13.0", False, True, False, 1),
        ("stale Cargo home off PATH", True, False, True, 0),
    ):
        for target, extra_make_args, expected_calls in targets:
            with tempfile.TemporaryDirectory(prefix="chan-ios-pinned-") as temporary:
                root = Path(temporary)
                (root / "desktop/src-tauri").mkdir(parents=True)
                (root / "mobile/ios/gen/apple").mkdir(parents=True)
                (root / "Makefile").write_text(root_makefile)
                (root / "desktop/Makefile").write_text(desktop_makefile)
                (root / "desktop/src-tauri/tauri.conf.json").write_text(
                    json.dumps({"version": VERSION})
                )

                bin_dir = root / "bin"
                bin_dir.mkdir()
                executable(bin_dir / "cargo", CARGO_INSTALL)
                executable(bin_dir / "uname", UNAME)
                executable(bin_dir / "xcodebuild", XCODEBUILD_STANDIN)
                executable(bin_dir / "xcrun", XCRUN_STANDIN)
                if path_standin:
                    executable(bin_dir / "cargo-tauri", TAURI)
                cargo_home = root / "cargo-home"
                if cargo_home_standin:
                    (cargo_home / "bin").mkdir(parents=True)
                    executable(cargo_home / "bin/cargo-tauri", TAURI)

                pinned_src = root / "pinned-src"
                pinned_src.mkdir()
                executable(pinned_src / "cargo-tauri", PINNED_TAURI)
                if preinstall:
                    pinned = root / ".build-tools/tauri-cli/bin/cargo-tauri"
                    pinned.parent.mkdir(parents=True)
                    executable(pinned, PINNED_TAURI)

                tools = closed_tools(root, extra=IOS_EXTRA_TOOLS)
                record = root / "tauri-calls.jsonl"
                install_record = root / "installs.jsonl"
                xcrun_record = root / "xcrun-calls.jsonl"
                products_dir = root / "DerivedData/Build/Products"

                env = fixture_env()
                env.pop("LOCAL_TAURI_VERSION", None)
                env.pop("PATH_TAURI_VERSION", None)
                env.update(
                    PATH=f"{bin_dir}{os.pathsep}{tools}",
                    CARGO_HOME=str(cargo_home),
                    TAURI_RECORD=str(record),
                    INSTALL_RECORD=str(install_record),
                    XCRUN_RECORD=str(xcrun_record),
                    TEST_BUILT_PRODUCTS_DIR=str(products_dir),
                    TEST_UNAME="Darwin",
                    PINNED_STANDIN=str(pinned_src / "cargo-tauri"),
                    EXPECTED_TAURI_VERSION=expected_pin,
                    SIMULATE_XCODE_PHASE="1",
                )
                if path_standin or cargo_home_standin:
                    env["PATH_TAURI_VERSION"] = STALE_TAURI_VERSION

                # The negative lookup controls also pass when an escaped cargo-tauri
                # fails; first prove this fixture's cargo resolves one it owns.
                probe_tool = bin_dir / "cargo-tauri"
                remove_probe = not probe_tool.exists()
                if remove_probe:
                    executable(probe_tool, TAURI)
                try:
                    probe = subprocess.run(
                        [str(bin_dir / "cargo"), "tauri", "--version"],
                        env=env, capture_output=True, text=True, check=False,
                    )
                    if probe.returncode != 0:
                        raise AssertionError(f"iOS fixture cargo lookup escaped its root: {probe}")
                finally:
                    if remove_probe:
                        probe_tool.unlink()

                result = subprocess.run(
                    ["make", "-C", str(root), target, "WEB_ALREADY_BUILT=1", *extra_make_args],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                label = f"iOS {target} ({scenario})"
                if result.returncode != 0:
                    raise AssertionError(
                        f"{label}: make failed ({result.returncode}): {result.stdout}{result.stderr}"
                    )
                calls = (
                    [json.loads(line) for line in record.read_text().splitlines()]
                    if record.exists()
                    else []
                )
                installs = (
                    [json.loads(line) for line in install_record.read_text().splitlines()]
                    if install_record.exists()
                    else []
                )
                if len(installs) != expected_installs:
                    raise AssertionError(
                        f"{label}: expected {expected_installs} installs, got {installs!r}"
                    )
                pinned_args = [
                    call["args"]
                    for call in calls
                    if isinstance(call, dict)
                    and call.get("via") == "pinned"
                    and call.get("version") == expected_pin
                ]
                if len(pinned_args) != len(calls):
                    raise AssertionError(
                        f"{label}: non-pinned CLI ran: {calls!r}"
                    )
                if pinned_args != expected_calls:
                    raise AssertionError(
                        f"{label}: expected {expected_calls!r}, got {pinned_args!r}"
                    )


def expected_dashed() -> list[list[str]]:
    return [
        ["build", "--bundles", "deb"],
        [
            "bundle",
            "--bundles",
            "rpm",
            "--config",
            '{"version":"0.109.0","bundle":{"linux":{"rpm":{"release":"0~rc0"}}}}',
        ],
        ["bundle", "--bundles", "appimage", "--config", "tauri.appimage.conf.json"],
    ]


def expected_ga() -> list[list[str]]:
    return [
        ["build", "--bundles", "deb,rpm"],
        ["bundle", "--bundles", "appimage", "--config", "tauri.appimage.conf.json"],
    ]


def check_recipe(makefile: str, version: str, system: str, expected: list[list[str]],
                 target: str = "build", signed: bool = True,
                 bundle_break: str = "", refusal: str = "") -> None:
    expected_pin = pinned_tauri_cli_version(makefile)
    with tempfile.TemporaryDirectory(prefix="chan-desktop-bundle-") as temporary:
        root = Path(temporary)
        desktop, bin_dir = fixture(root, makefile, version)
        record = root / "calls.jsonl"
        env = fixture_env()
        for key in ("LOCAL_TAURI_VERSION", "PATH_TAURI_VERSION", "RECORD_VIA_PATH"):
            env.pop(key, None)
        env.update(
            PATH=f"{bin_dir}{os.pathsep}{env['PATH']}",
            CARGO_HOME=str(root / "cargo-home"),
            TAURI_RECORD=str(record),
            TEST_UNAME=system,
            EXPECTED_TAURI_VERSION=expected_pin,
            TEST_SIGNED="1" if signed else "0",
            TEST_APPIMAGE_BREAK=bundle_break,
        )
        result = subprocess.run(
            ["make", "-C", str(desktop), target],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if refusal:
            if not result.returncode or refusal not in result.stderr:
                raise AssertionError(f"{bundle_break}: missing refusal {refusal!r}: {result}")
            return
        if result.returncode:
            raise AssertionError(f"make build failed for {system} {version}: {result.stdout}{result.stderr}")
        calls = [json.loads(line) for line in record.read_text().splitlines()] if record.exists() else []
        if calls != expected:
            raise AssertionError(f"{system} {version}: expected {expected!r}, got {calls!r}")
        if system == "Linux":
            bundle_dir = root / "target/release/bundle/appimage"
            image = bundle_dir / f"Chan_{version}_amd64.AppImage"
            files = {path.name for path in bundle_dir.iterdir()} if bundle_dir.exists() else set()
            expected_files = {image.name, image.name + ".sig"} if signed else {image.name}
            if files != expected_files:
                raise AssertionError(f"artifact names: expected {expected_files}, got {files}")
            runtime = bytearray((root / ".build-tools/tauri-appimage-cache/runtime/runtime-x86_64").read_bytes())
            runtime[0xC0:0xD0] = b"x" * 16
            if image.read_bytes() != runtime + b"fixture bundle":
                raise AssertionError("AppImage payload changed")
            if signed and image.with_suffix(image.suffix + ".sig").read_bytes() != b"signature fixture":
                raise AssertionError("AppImage signature changed")


def check_stager() -> None:
    with tempfile.TemporaryDirectory(prefix="chan-desktop-stage-") as temporary:
        root = Path(temporary)
        bundle = root / "bundle"
        for format_name in ("rpm", "deb"):
            (bundle / format_name).mkdir(parents=True)
        deb = bundle / "deb/Chan_0.109.0-rc0_amd64.deb"
        rpm = bundle / "rpm/Chan-0.109.0-0~rc0.x86_64.rpm"
        deb.write_text("deb")

        def run(name: str) -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                [str(STAGER), str(bundle), str(root / name)],
                capture_output=True,
                text=True,
                check=False,
            )

        missing = run("missing")
        if missing.returncode == 0 or "expected exactly one rpm" not in missing.stderr:
            raise AssertionError(f"zero-RPM refusal failed: {missing}")
        print("RED zero RPM: expected exactly one rpm")
        rpm.write_text("rpm")
        duplicate = bundle / "deb/second.deb"
        duplicate.write_text("deb")
        doubled = run("doubled")
        if doubled.returncode == 0 or "expected exactly one deb" not in doubled.stderr:
            raise AssertionError(f"two-deb refusal failed: {doubled}")
        print("RED two debs: expected exactly one deb")
        duplicate.unlink()
        good = run("good")
        if good.returncode:
            raise AssertionError(f"valid package staging failed: {good}")
        staged = {path.name for path in (root / "good").iterdir()}
        if staged != {rpm.name, deb.name}:
            raise AssertionError(f"staged package set differs: {staged}")


def check_appimage_seed_failure(makefile: str) -> None:
    with tempfile.TemporaryDirectory(prefix="chan-appimage-seed-") as temporary:
        root = Path(temporary)
        desktop, bin_dir = fixture(root, makefile, "0.109.0")
        manifest_path = root / "packaging/desktop/linuxdeploy-tools.json"
        manifest = json.loads(manifest_path.read_text())
        expected = manifest["x86_64"][2]["sha256"]
        manifest["x86_64"][2]["sha256"] = "0" * 64
        manifest_path.write_text(json.dumps(manifest))
        record = root / "calls.jsonl"
        env = fixture_env()
        env.update(
            PATH=f"{bin_dir}{os.pathsep}{env['PATH']}",
            # A global cargo-tauri in the real Cargo home would shadow the stand-in.
            CARGO_HOME=str(root / "cargo-home"),
            TAURI_RECORD=str(record),
            TEST_UNAME="Linux",
            EXPECTED_TAURI_VERSION=pinned_tauri_cli_version(makefile),
        )

        def build() -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                ["make", "-C", str(desktop), "build"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )

        red = build()
        if red.returncode == 0 or "cannot seed Tauri AppImage tools" not in red.stderr or "does not match pinned" not in red.stderr or any("appimage" in call for call in (json.loads(line) for line in record.read_text().splitlines())):
            raise AssertionError(f"wrong AppImage tool hash reached Tauri or passed: {red}")
        manifest["x86_64"][2]["sha256"] = expected
        runtime_hash = manifest["x86_64"][3]["sha256"]
        manifest["x86_64"][3]["sha256"] = "0" * 64
        manifest_path.write_text(json.dumps(manifest))
        runtime_red = build()
        if runtime_red.returncode == 0 or "does not match pinned" not in runtime_red.stderr or any("appimage" in call for call in (json.loads(line) for line in record.read_text().splitlines())):
            raise AssertionError(f"wrong AppImage runtime hash reached Tauri or passed: {runtime_red}")
        manifest["x86_64"][3]["sha256"] = runtime_hash
        manifest_path.write_text(json.dumps(manifest))
        green = build()
        if green.returncode or not record.exists():
            raise AssertionError(f"verified AppImage tool prevented Tauri build: {green}")
        cache = root / ".build-tools/tauri-appimage-cache/tauri"
        cache_home = cache.parent
        seeder = root / "packaging/desktop/seed-linuxdeploy-tools.py"

        def verify_cache() -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                [sys.executable, str(seeder), "--cache-home", str(cache_home), "--arch", "x86_64", "--verify-cache"],
                capture_output=True,
                text=True,
                check=False,
            )

        app_run = cache / "AppRun-x86_64"
        original_app_run = app_run.read_bytes()
        app_run.unlink()
        missing = verify_cache()
        if missing.returncode == 0 or "cannot verify Tauri AppImage cache" not in missing.stderr or "missing x86_64 tools" not in missing.stderr:
            raise AssertionError(f"post-bundle cache check missed a missing AppRun: {missing}")
        app_run.write_bytes(original_app_run)
        app_run.write_bytes(b"replaced AppRun")
        replaced = verify_cache()
        if replaced.returncode == 0 or "post-bundle tool does not match pinned" not in replaced.stderr:
            raise AssertionError(f"post-bundle cache check missed a replaced AppRun: {replaced}")
        app_run.write_bytes(original_app_run)
        plugin = cache / "linuxdeploy-plugin-appimage.AppImage"
        original_plugin = plugin.read_bytes()
        plugin.write_bytes(b"replaced plugin")
        replaced = verify_cache()
        if replaced.returncode == 0 or "post-bundle tool does not match pinned" not in replaced.stderr:
            raise AssertionError(f"post-bundle cache check missed a replaced plugin: {replaced}")
        plugin.write_bytes(original_plugin)
        tool = cache / "linuxdeploy-07333c6-x86_64.AppImage"
        bundled_tool = tool.read_bytes()
        source = cache_home / "pinned-tauri-sources" / f"{manifest['x86_64'][1]['sha256']}-{tool.name}"
        replaced_tool = bytearray(bundled_tool)
        replaced_tool[20] ^= 1
        tool.write_bytes(replaced_tool)
        replaced = verify_cache()
        if replaced.returncode == 0 or "cannot verify Tauri AppImage cache" not in replaced.stderr or "linuxdeploy changed outside bytes 8-10" not in replaced.stderr:
            raise AssertionError(f"post-bundle cache check missed a replaced linuxdeploy: {replaced}")
        tool.write_bytes(bundled_tool)
        partly_patched = bytearray(bundled_tool)
        partly_patched[10] = ord("x")
        tool.write_bytes(partly_patched)
        bad_patch = verify_cache()
        if bad_patch.returncode == 0 or "linuxdeploy bytes 8-10 are not zero" not in bad_patch.stderr:
            raise AssertionError(f"post-bundle cache check missed a partial linuxdeploy patch: {bad_patch}")
        tool.write_bytes(bundled_tool)
        tool.write_bytes(bundled_tool[:-1])
        wrong_length = verify_cache()
        if wrong_length.returncode == 0 or "linuxdeploy length differs" not in wrong_length.stderr:
            raise AssertionError(f"post-bundle cache check missed a truncated linuxdeploy: {wrong_length}")
        tool.write_bytes(bundled_tool)
        tool.write_bytes(source.read_bytes())
        unpatched = verify_cache()
        if unpatched.returncode == 0 or "another tools directory" not in unpatched.stderr or "dd may have failed" not in unpatched.stderr:
            raise AssertionError(f"post-bundle cache check missed an unused linuxdeploy: {unpatched}")
        tool.write_bytes(bundled_tool)
        pristine_source = source.read_bytes()
        source.write_bytes(b"changed pinned source")
        bad_source = verify_cache()
        if bad_source.returncode == 0 or "pristine linuxdeploy source does not match pinned SHA-256" not in bad_source.stderr:
            raise AssertionError(f"post-bundle cache check missed a changed pinned source: {bad_source}")
        source.write_bytes(pristine_source)
        runtime_path = cache_home / "runtime/runtime-x86_64"
        pinned_runtime = runtime_path.read_bytes()
        runtime_path.write_bytes(b"changed cached runtime")
        bad_runtime = subprocess.run(
            [sys.executable, str(seeder), "--cache-home", str(cache_home), "--arch", "x86_64", "--verify-runtime", str(root / "target/release/bundle/appimage/Chan_0.109.0_amd64.AppImage")],
            capture_output=True, text=True, check=False,
        )
        if bad_runtime.returncode == 0 or "runtime does not match pinned SHA-256" not in bad_runtime.stderr:
            raise AssertionError(f"runtime verifier missed a changed cached runtime: {bad_runtime}")
        runtime_path.write_bytes(pinned_runtime)
        short_image = root / "short.AppImage"
        short_image.write_bytes(pinned_runtime[:-1])
        short = subprocess.run(
            [sys.executable, str(seeder), "--cache-home", str(cache_home), "--arch", "x86_64", "--verify-runtime", str(short_image)],
            capture_output=True, text=True, check=False,
        )
        if short.returncode == 0 or "shorter than the pinned runtime" not in short.stderr:
            raise AssertionError(f"runtime verifier accepted a short image: {short}")
        for position in ("head", "tail"):
            env["TAURI_WRONG_RUNTIME"] = position
            wrong_runtime = build()
            if wrong_runtime.returncode == 0 or "cannot verify pinned AppImage runtime" not in wrong_runtime.stderr or "embedded runtime differs" not in wrong_runtime.stderr:
                raise AssertionError(f"bundle with wrong embedded runtime at {position} passed: {wrong_runtime}")
        env.pop("TAURI_WRONG_RUNTIME")
        rogue = cache / "untracked-tool.AppImage"
        rogue.write_bytes(b"unexpected bundler download")
        unexpected = build()
        if unexpected.returncode == 0 or "unexpected AppImage tools" not in unexpected.stderr:
            raise AssertionError(f"post-bundle cache check missed an unexpected tool: {unexpected}")
        rogue.unlink()
        tool.write_bytes(b"tauri-mutated-cache")
        again = build()
        expected_bundled_tool = bytearray(source.read_bytes())
        expected_bundled_tool[8:11] = b"\0\0\0"
        if again.returncode or tool.read_bytes() != expected_bundled_tool:
            raise AssertionError(f"re-seed did not repair Tauri's modified linuxdeploy: {again}")


def check_bundle_failure_propagates(makefile: str) -> None:
    for system, version, command in (
        ("Linux", "0.109.0", "build"),
        ("Linux", VERSION, "build"),
        ("Linux", VERSION, "bundle"),
        ("Darwin", VERSION, "build"),
    ):
        with tempfile.TemporaryDirectory(prefix="chan-desktop-failed-bundle-") as temporary:
            root = Path(temporary)
            desktop, bin_dir = fixture(root, makefile, version)
            env = fixture_env()
            env.update(
                PATH=f"{bin_dir}{os.pathsep}{env['PATH']}",
                # A global cargo-tauri in the real Cargo home would shadow the stand-in.
                CARGO_HOME=str(root / "cargo-home"),
                TAURI_RECORD=str(root / "calls.jsonl"),
                TEST_UNAME=system,
                TAURI_FAIL_COMMAND=command,
                EXPECTED_TAURI_VERSION=pinned_tauri_cli_version(makefile),
            )
            result = subprocess.run(
                ["make", "-C", str(desktop), "build"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            if result.returncode == 0 or "simulated Tauri bundle failure" not in result.stderr:
                raise AssertionError(f"{system} {version} {command}: failed bundle was masked: {result}")


def check_missing_appimage_path(makefile: str) -> None:
    with tempfile.TemporaryDirectory(prefix="chan-desktop-missing-appimage-") as temporary:
        root = Path(temporary)
        desktop, bin_dir = fixture(root, makefile, "0.109.0")
        env = fixture_env()
        env.update(
            PATH=f"{bin_dir}{os.pathsep}{env['PATH']}",
            # A global cargo-tauri in the real Cargo home would shadow the stand-in.
            CARGO_HOME=str(root / "cargo-home"),
            TAURI_RECORD=str(root / "calls.jsonl"),
            TEST_UNAME="Linux",
            TAURI_SKIP_IMAGE="1",
            EXPECTED_TAURI_VERSION=pinned_tauri_cli_version(makefile),
        )
        result = subprocess.run(
            ["make", "-C", str(desktop), "build"],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        expected_dir = root.resolve() / "target/release/bundle/appimage"
        if result.returncode == 0 or f"under {expected_dir}" not in result.stderr:
            raise AssertionError(f"missing AppImage error did not name the output directory: {result}")


def check_ci_linux_appimage(makefile: str) -> None:
    with tempfile.TemporaryDirectory(prefix="chan-desktop-ci-linux-") as temporary:
        root = Path(temporary)
        desktop, bin_dir = fixture(root, makefile, "0.109.0")
        for name in ("xdg-open", "xdg-mime"):
            executable(bin_dir / name, "#!/bin/sh\nexit 0\n")
        scripts = root / "scripts"
        scripts.mkdir(exist_ok=True)
        for name in ("check-desktop-entries.py", "smoke-built-devserver.sh"):
            executable(scripts / name, "#!/bin/sh\ntest -f \"$2\" || test -f \"$1\"\n")
        env = fixture_env()
        env.update(
            PATH=f"{bin_dir}{os.pathsep}{env['PATH']}",
            # A global cargo-tauri in the real Cargo home would shadow the stand-in.
            CARGO_HOME=str(root / "cargo-home"),
            TAURI_RECORD=str(root / "calls.jsonl"),
            TEST_UNAME="Linux",
            TEST_MACHINE="aarch64",
            EXPECTED_TAURI_VERSION=pinned_tauri_cli_version(makefile),
        )

        def run() -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                ["make", "-C", str(desktop), "ci-linux", "WEB_ALREADY_BUILT=1"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )

        green = run()
        if green.returncode or "verified pinned Tauri AppImage cache names, hashes and linuxdeploy patch for aarch64" not in green.stdout or "verified pinned AppImage runtime" not in green.stdout:
            raise AssertionError(f"ci-linux did not use the pinned aarch64 AppImage path: {green}")
        env["TAURI_WRONG_RUNTIME"] = "1"
        wrong_runtime = run()
        env.pop("TAURI_WRONG_RUNTIME")
        if wrong_runtime.returncode == 0 or "embedded runtime differs" not in wrong_runtime.stderr:
            raise AssertionError(f"ci-linux did not reject a wrong embedded runtime: {wrong_runtime}")
        env["TAURI_ROGUE_CACHE"] = "1"
        rogue = run()
        if rogue.returncode == 0 or "unexpected AppImage tools" not in rogue.stderr:
            raise AssertionError(f"ci-linux did not check its post-bundle cache: {rogue}")


def check_atomic_copy() -> None:
    atomic_copy = runpy.run_path(str(ROOT / "packaging/desktop/seed-linuxdeploy-tools.py"))["atomic_copy"]
    with tempfile.TemporaryDirectory(prefix="chan-appimage-atomic-") as temporary:
        directory = Path(temporary)
        source = directory / "source"
        target = directory / "target"
        source.write_bytes(b"complete new tool")
        target.write_bytes(b"old complete tool")

        def interrupted_copy(_source: object, output: object) -> None:
            output.write(b"partial new tool")
            raise OSError("simulated interrupted copy")

        with patch.object(shutil, "copyfileobj", interrupted_copy):
            try:
                atomic_copy(source, target)
            except OSError as error:
                if str(error) != "simulated interrupted copy":
                    raise
            else:
                raise AssertionError("interrupted atomic copy unexpectedly succeeded")
        if target.read_bytes() != b"old complete tool" or len(list(directory.iterdir())) != 2:
            raise AssertionError("interrupted copy changed the target or left a temporary file")
        atomic_copy(source, target)
        if target.read_bytes() != source.read_bytes():
            raise AssertionError("atomic copy did not install the complete tool")


def check_appimage_seed_arch(makefile: str) -> None:
    with tempfile.TemporaryDirectory(prefix="chan-appimage-seed-arch-") as temporary:
        root = Path(temporary)
        desktop, bin_dir = fixture(root, makefile, "0.109.0")
        record = root / "calls.jsonl"
        env = fixture_env()
        env.update(
            PATH=f"{bin_dir}{os.pathsep}{env['PATH']}",
            # A global cargo-tauri in the real Cargo home would shadow the stand-in.
            CARGO_HOME=str(root / "cargo-home"),
            TAURI_RECORD=str(record),
            TEST_UNAME="Linux",
            TEST_MACHINE="aarch64",
            EXPECTED_TAURI_VERSION=pinned_tauri_cli_version(makefile),
        )
        result = subprocess.run(
            ["make", "-C", str(desktop), "build"],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        tools = root / ".build-tools/tauri-appimage-cache/tauri"
        if result.returncode or not record.exists() or not (tools / "AppRun-aarch64").is_file():
            raise AssertionError(f"aarch64 AppImage tools were not seeded before Tauri: {result}")
        if (tools / "AppRun-x86_64").exists():
            raise AssertionError("the aarch64 build seeded x86_64 tools")
        manifest_path = root / "packaging/desktop/linuxdeploy-tools.json"
        manifest = json.loads(manifest_path.read_text())
        del manifest["aarch64"]
        manifest_path.write_text(json.dumps(manifest))
        missing = subprocess.run(
            [sys.executable, str(root / "packaging/desktop/seed-linuxdeploy-tools.py"),
             "--cache-home", str(root / "missing-cache"), "--arch", "aarch64"],
            capture_output=True,
            text=True,
            check=False,
        )
        if missing.returncode != 1 or "missing AppImage architecture aarch64" not in missing.stderr:
            raise AssertionError(f"missing architecture was not named: {missing}")


def check_cargo_lookup_isolation() -> None:
    with tempfile.TemporaryDirectory(prefix="chan-cargo-lookup-") as temporary:
        root = Path(temporary) / "fixture"
        bin_dir = root / "bin"
        bin_dir.mkdir(parents=True)
        caller_home = Path(temporary) / "caller"
        (caller_home / "bin").mkdir(parents=True)
        executable(bin_dir / "cargo", CARGO)
        standin = "#!/bin/sh\nprintf 'tauri-cli 2.12.6\\n'\n"
        executable(caller_home / "bin/cargo-tauri", standin)
        env = fixture_env()
        env.update(PATH=f"{bin_dir}{os.pathsep}{env['PATH']}", CARGO_HOME=str(caller_home))
        outside = subprocess.run(
            [str(bin_dir / "cargo"), "tauri", "--version"], env=env,
            capture_output=True, text=True, check=False,
        )
        if outside.returncode == 0 or "outside fixture root" not in outside.stderr:
            raise AssertionError(f"fixture cargo accepted a caller-owned cargo-tauri: {outside}")
        fixture_home = root / "cargo-home"
        (fixture_home / "bin").mkdir(parents=True)
        executable(fixture_home / "bin/cargo-tauri", standin)
        env["CARGO_HOME"] = str(fixture_home)
        inside = subprocess.run(
            [str(bin_dir / "cargo"), "tauri", "--version"], env=env,
            capture_output=True, text=True, check=False,
        )
        if inside.returncode != 0 or inside.stdout.strip() != "tauri-cli 2.12.6":
            raise AssertionError(f"fixture cargo refused its own cargo-tauri: {inside}")


def main() -> None:
    if os.name == "nt":
        print("SKIP desktop package version contract: POSIX shell fixture runs in Linux CI")
        return

    makefile = MAKEFILE.read_text()
    pinned_version = pinned_tauri_cli_version(makefile)
    check_cargo_lookup_isolation()
    print("PASS fixture cargo resolves only its own cargo-tauri")
    with patch.dict(os.environ, {"GNUMAKEFLAGS": " -- CARGO=/bin/false"}):
        check_recipe(makefile, VERSION, "Darwin", [["build"]])
    print("PASS caller GNUMAKEFLAGS cannot override fixture cargo")
    check_recipe(makefile, VERSION, "Linux", expected_dashed())
    check_recipe(makefile, "0.109.0", "Linux", expected_ga())
    check_recipe(makefile, VERSION, "Darwin", [["build"]])
    check_recipe(makefile, "0.109.0", "Linux", expected_ga(), signed=False)
    check_recipe(makefile, VERSION, "Linux", [
        ["build", "--no-bundle"],
        ["bundle", "--bundles", "appimage", "--config", "tauri.appimage.conf.json"],
    ], target="ci-linux")
    print("PASS Linux candidate/GA, unsigned payload, Linux CI and non-Linux candidate")
    check_appimage_seed_failure(makefile)
    print("RED wrong AppImage hash stops before Tauri AppImage bundling; PASS verified build and re-seed")
    check_appimage_seed_arch(makefile)
    print("PASS aarch64 AppImage tools follow uname -m")
    check_bundle_failure_propagates(makefile)
    print("RED failed Tauri build and bundle propagate on Linux and Darwin")
    check_missing_appimage_path(makefile)
    print("RED missing AppImage names the expected bundle directory")
    check_ci_linux_appimage(makefile)
    print("PASS ci-linux aarch64 seed and runtime; RED unexpected cache tool")
    check_atomic_copy()
    print("RED interrupted atomic copy preserves the installed tool")

    check_pinned_calls(
        makefile,
        VERSION,
        expected_dashed(),
        cargo_script=CARGO,
        preinstall=True,
        path_standin=True,
        label="pinned preinstalled",
        path_version=STALE_TAURI_VERSION,
        expected_installs=0,
    )
    print("PASS pinned tool outranks a PATH stand-in")
    check_pinned_calls(
        makefile,
        VERSION,
        expected_dashed(),
        cargo_script=CARGO_INSTALL,
        preinstall=False,
        path_standin=False,
        label="pinned first run",
        expected_installs=1,
    )
    print("PASS pinned tool installs then runs on a first run")

    check_pinned_calls(
        makefile,
        VERSION,
        expected_dashed(),
        cargo_script=CARGO_INSTALL,
        preinstall=True,
        path_standin=False,
        label="stale .build-tools CLI replaced",
        local_version=STALE_TAURI_VERSION,
        expected_installs=1,
    )
    print("PASS stale .build-tools CLI triggers --force reinstall and runs pinned version")

    check_pinned_calls(
        makefile,
        VERSION,
        expected_dashed(),
        cargo_script=CARGO_INSTALL,
        preinstall=False,
        path_standin=True,
        label="stale PATH CLI bypassed",
        path_version=STALE_TAURI_VERSION,
        expected_installs=1,
    )
    print("PASS stale PATH CLI installs under .build-tools and runs pinned version")

    stale_patch = same_minor_stale_version(pinned_version)
    for location, preinstall, path_standin in (("local", True, False), ("PATH", False, True)):
        check_pinned_calls(
            makefile, VERSION, expected_dashed(), cargo_script=CARGO_INSTALL,
            preinstall=preinstall, path_standin=path_standin,
            label=f"stale patch {stale_patch} in {location}",
            local_version=stale_patch if preinstall else None,
            path_version=stale_patch if path_standin else None,
            expected_installs=1,
        )
    print(f"PASS stale patch {stale_patch} triggers reinstall in local and PATH cases")

    check_pinned_calls(
        makefile,
        VERSION,
        expected_dashed(),
        cargo_script=CARGO_INSTALL,
        preinstall=False,
        path_standin=True,
        label="matching PATH CLI reused without install",
        path_version=pinned_version,
        expected_via="path",
        expected_installs=0,
    )
    print("PASS matching PATH CLI runs directly with zero installs")

    def direct_appimage(recipe: str) -> None:
        check_pinned_calls(
            recipe, VERSION,
            [["bundle", "--bundles", "appimage", "--config", "tauri.appimage.conf.json"]],
            cargo_script=CARGO_INSTALL, preinstall=True, path_standin=False,
            label="direct AppImage validates CLI pin", local_version=STALE_TAURI_VERSION,
            expected_installs=1, target="bundle-appimage",
        )

    direct_appimage(makefile)
    try:
        direct_appimage(makefile.replace("bundle-appimage: tauri-cli", "bundle-appimage:"))
    except AssertionError as error:
        if "expected 1 cargo install calls" not in str(error):
            raise
        print("MUTANT RED direct AppImage without tauri-cli prerequisite")
    else:
        raise AssertionError("direct AppImage missing prerequisite mutant survived")

    check_version_comparison_mutant(makefile)
    print("RED mutant dropping --version check fails stale local and PATH cases")
    check_version_comparison_mutant(makefile, patch_only=True)
    print("RED D7 major.minor-only comparison fails stale patch cases")

    check_ios_targets(ROOT_MAKEFILE.read_text(), makefile)
    print("PASS iOS targets and Xcode build phase run pinned tauri-cli")
    check_ios_lookup_mutants(ROOT_MAKEFILE.read_text(), makefile)
    runpy.run_path(str(ROOT / "mobile/android/test_make_targets.py"), run_name="__main__")

    mutations = (
        ("dash guard", '[ "$${version#*-}" != "$$version" ]', "[ 1 -eq 1 ]", "0.109.0", "Linux", expected_ga(), "expected"),
        ("Linux guard", '[ "$$(uname -s)" = Linux ]', "[ 1 -eq 1 ]", VERSION, "Darwin", [["build"]], "expected"),
        ("RPM release", '"release":"0~%s"', '"irrelevant":"0~%s"', VERSION, "Linux", expected_dashed(), "expected"),
        ("first bundle selector", "$(TAURI) build --bundles deb &&", "$(TAURI) build &&", VERSION, "Linux", expected_dashed(), "invalid version"),
        ("AppImage config", " --config tauri.appimage.conf.json", "", VERSION, "Linux", expected_dashed(), "AppImage"),
        ("signature rename", 'mv "$$image.sig" "$$renamed.sig"', ":", VERSION, "Linux", expected_dashed(), "artifact names"),
        ("artifact rename", 'mv "$$image" "$$renamed"', ":", VERSION, "Linux", expected_dashed(), "cannot verify pinned AppImage runtime"),
    )
    for name, old, new, version, system, expected, failure in mutations:
        if makefile.count(old) != 1:
            raise AssertionError(f"{name}: mutation site is not unique")
        try:
            check_recipe(makefile.replace(old, new, 1), version, system, expected)
        except AssertionError as error:
            if failure not in str(error):
                raise AssertionError(f"{name}: wrong failure: {error}") from error
            print(f"MUTANT RED {name}: {failure}")
        else:
            raise AssertionError(f"{name}: mutant survived")

    refusals = (
        ("missing", "expected one chan-desktop AppImage", '[ "$$#" -eq 1 ] && [ -f "$$1" ]'),
        ("multiple", "expected one chan-desktop AppImage", '[ "$$#" -eq 1 ] && [ -f "$$1" ]'),
        ("destination", "AppImage destination already exists", '[ ! -e "$$renamed" ] && [ ! -e "$$renamed.sig" ]'),
        ("signature destination", "AppImage destination already exists", '[ ! -e "$$renamed" ] && [ ! -e "$$renamed.sig" ]'),
    )
    for name, expected, guard in refusals:
        check_recipe(makefile, VERSION, "Linux", [], bundle_break=name, refusal=expected)
        if makefile.count(guard) != 1:
            raise AssertionError(f"{name}: mutation site is not unique")
        try:
            check_recipe(makefile.replace(guard, "true", 1), VERSION, "Linux", [],
                         bundle_break=name, refusal=expected)
        except AssertionError as error:
            if "missing refusal" not in str(error):
                raise
            print(f"MUTANT RED {name}: {expected}")
        else:
            raise AssertionError(f"{name}: mutant survived")

    if sys.platform == "linux":
        check_stager()
        print("PASS candidate desktop package contract")
    else:
        print("SKIP candidate package staging: Linux release workflow only")
        print("PASS desktop version recipe")


if __name__ == "__main__":
    main()
