#!/usr/bin/env python3
"""Exercise desktop and iOS Tauri CLI version pinning, bundle recipes, and staging."""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
ROOT_MAKEFILE = ROOT / "Makefile"
MAKEFILE = ROOT / "desktop/Makefile"
APPIMAGE_CONFIG = ROOT / "desktop/src-tauri/tauri.appimage.conf.json"
APPIMAGE_TEMPLATE = ROOT / "desktop/src-tauri/appimage.desktop"
STAGER = ROOT / "scripts/stage-candidate-linux-desktop-packages.sh"
VERSION = "0.109.0-rc0"
STALE_TAURI_VERSION = "2.13.0"

CARGO = """#!/usr/bin/env bash
set -euo pipefail
[ "${1:-}" = tauri ] || { echo 'expected cargo tauri' >&2; exit 2; }
shift
exec cargo-tauri "$@"
"""

TAURI = r"""#!/usr/bin/env python3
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
    product = config["productName"]
    if product == "chan-desktop":
        template = config["bundle"]["linux"]["deb"]["desktopTemplate"]
        content = Path(template).read_text()
        if "Name=Chan\n" not in content or "StartupWMClass={{exec}}\n" not in content:
            sys.exit("AppImage template changed the display name or window class")
    bundle_dir = Path("../../target/release/bundle/appimage")
    if bundle_dir.exists():
        shutil.rmtree(bundle_dir)
    bundle_dir.mkdir(parents=True)
    image = bundle_dir / f"{product}_{version}_amd64.AppImage"
    image.write_bytes(b"appimage fixture")
    if os.environ.get("TEST_SIGNED", "1") == "1":
        image.with_suffix(image.suffix + ".sig").write_bytes(b"signature fixture")
    broken = os.environ.get("TEST_APPIMAGE_BREAK")
    if broken == "missing":
        image.unlink()
    elif broken == "multiple":
        image.with_name(f"{product}_{version}_arm64.AppImage").write_bytes(b"other image")
    elif broken in ("destination", "signature destination"):
        name = f"Chan_{version}_amd64.AppImage"
        if broken == "signature destination":
            name += ".sig"
        (bundle_dir / name).write_bytes(b"existing artifact")
entry = {"via": "path", "args": args} if os.environ.get("RECORD_VIA_PATH") == "1" else args
with Path(os.environ["TAURI_RECORD"]).open("a") as record:
    record.write(json.dumps(entry) + "\n")
"""

UNAME = """#!/usr/bin/env bash
[ "${1:-}" = -s ] || { echo 'expected uname -s' >&2; exit 2; }
printf '%s\\n' "${TEST_UNAME:-Linux}"
"""

PINNED_TAURI = r"""#!/usr/bin/env python3
import json
import os
import re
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
elif args[0] == "build" and "-" in version and os.environ.get("TEST_UNAME") == "Linux":
    sys.exit(f'invalid version "{version}": contains invalid character')
if "appimage" in bundles:
    bundle_dir = Path("../../target/release/bundle/appimage")
    bundle_dir.mkdir(parents=True)
    image = bundle_dir / f"chan-desktop_{version}_amd64.AppImage"
    image.write_bytes(b"appimage fixture")
    if os.environ.get("TEST_SIGNED", "1") == "1":
        image.with_suffix(image.suffix + ".sig").write_bytes(b"signature fixture")
with Path(os.environ["TAURI_RECORD"]).open("a") as record:
    record.write(
        json.dumps({"via": "pinned", "version": reported_version, "args": args}) + "\n"
    )
"""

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

if not args or args[0] != "tauri":
    sys.exit(f"expected cargo tauri, got {args!r}")
completed = subprocess.run(["cargo-tauri", *args[1:]], check=False)
sys.exit(completed.returncode)
"""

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


def executable(path: Path, content: str) -> None:
    path.write_text(content)
    path.chmod(0o755)


def fixture(root: Path, makefile: str, version: str) -> tuple[Path, Path]:
    desktop = root / "desktop"
    config = desktop / "src-tauri/tauri.conf.json"
    bin_dir = root / "bin"
    config.parent.mkdir(parents=True)
    bin_dir.mkdir()
    (desktop / "Makefile").write_text(makefile)
    (root / "Makefile").write_text("web:\n\t@:\n")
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


TOOLS = ("make", "sh", "bash", "env", "node", "python3", "cp", "mkdir", "chmod", "mv", "grep")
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
        env = os.environ.copy()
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
            ["make", "-C", str(desktop), "build"],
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


def check_version_comparison_mutant(makefile: str) -> None:
    """Prove the suite goes red when desktop/Makefile drops its --version comparison."""
    needle = '[ "$$actual" = "$$expected" ]'
    if makefile.count(needle) != 2:
        raise AssertionError(
            f"expected 2 occurrences of {needle!r} in desktop/Makefile, got {makefile.count(needle)}"
        )
    mutant = makefile.replace(needle, "true")
    for label, preinstall, path_standin, local_ver, path_ver in (
        ("mutant stale local", True, False, STALE_TAURI_VERSION, None),
        ("mutant stale PATH", False, True, None, STALE_TAURI_VERSION),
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
            raise AssertionError(f"{label}: version-less mutant unexpectedly passed")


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

    for scenario, preinstall, path_standin, expected_installs in (
        ("only pinned .build-tools", True, False, 0),
        ("stale global PATH 2.13.0", False, True, 1),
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

                env = os.environ.copy()
                env.pop("LOCAL_TAURI_VERSION", None)
                env.pop("PATH_TAURI_VERSION", None)
                env.update(
                    PATH=f"{bin_dir}{os.pathsep}{tools}",
                    TAURI_RECORD=str(record),
                    INSTALL_RECORD=str(install_record),
                    XCRUN_RECORD=str(xcrun_record),
                    TEST_BUILT_PRODUCTS_DIR=str(products_dir),
                    TEST_UNAME="Darwin",
                    PINNED_STANDIN=str(pinned_src / "cargo-tauri"),
                    EXPECTED_TAURI_VERSION=expected_pin,
                    SIMULATE_XCODE_PHASE="1",
                )
                if path_standin:
                    env["PATH_TAURI_VERSION"] = STALE_TAURI_VERSION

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
        env = os.environ.copy()
        for key in ("LOCAL_TAURI_VERSION", "PATH_TAURI_VERSION", "RECORD_VIA_PATH"):
            env.pop(key, None)
        env.update(
            PATH=f"{bin_dir}{os.pathsep}{env['PATH']}",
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
            if image.read_bytes() != b"appimage fixture":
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


def main() -> None:
    if os.name == "nt":
        print("SKIP desktop package version contract: POSIX shell fixture runs in Linux CI")
        return

    makefile = MAKEFILE.read_text()
    pinned_version = pinned_tauri_cli_version(makefile)
    check_recipe(makefile, VERSION, "Linux", expected_dashed())
    check_recipe(makefile, "0.109.0", "Linux", expected_ga())
    check_recipe(makefile, VERSION, "Darwin", [["build"]])
    check_recipe(makefile, "0.109.0", "Linux", expected_ga(), signed=False)
    check_recipe(makefile, VERSION, "Linux", [
        ["build", "--no-bundle"],
        ["bundle", "--bundles", "appimage", "--config", "tauri.appimage.conf.json"],
    ], target="ci-linux")
    print("PASS Linux candidate/GA, unsigned payload, Linux CI and non-Linux candidate")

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

    check_version_comparison_mutant(makefile)
    print("RED mutant dropping --version check fails stale local and PATH cases")

    check_ios_targets(ROOT_MAKEFILE.read_text(), makefile)
    print("PASS iOS targets and Xcode build phase run pinned tauri-cli")

    mutations = (
        ("dash guard", '[ "$${version#*-}" != "$$version" ]', "[ 1 -eq 1 ]", "0.109.0", "Linux", expected_ga(), "expected"),
        ("Linux guard", '[ "$$(uname -s)" = Linux ]', "[ 1 -eq 1 ]", VERSION, "Darwin", [["build"]], "expected"),
        ("RPM release", '"release":"0~%s"', '"irrelevant":"0~%s"', VERSION, "Linux", expected_dashed(), "expected"),
        ("first bundle selector", "$(TAURI) build --bundles deb &&", "$(TAURI) build &&", VERSION, "Linux", expected_dashed(), "invalid version"),
        ("AppImage config", " --config tauri.appimage.conf.json", "", VERSION, "Linux", expected_dashed(), "AppImage"),
        ("signature rename", 'mv "$$image.sig" "$$renamed.sig"', ":", VERSION, "Linux", expected_dashed(), "artifact names"),
        ("artifact rename", 'mv "$$image" "$$renamed"', ":", VERSION, "Linux", expected_dashed(), "artifact names"),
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
