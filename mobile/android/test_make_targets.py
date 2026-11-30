#!/usr/bin/env python3
"""Exercise Android build and install recipes without an SDK or device."""

from __future__ import annotations

import json
import runpy
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HELPERS = runpy.run_path(str(ROOT / "scripts/test-desktop-package-version.py"))

TAURI = r'''#!/usr/bin/env python3
import json
import os
import subprocess
import sys
from pathlib import Path

args = sys.argv[1:]
if args[:1] == ["tauri"]:
    args = args[1:]
if args == ["--version"]:
    print("tauri-cli " + os.environ["EXPECTED_TAURI_VERSION"])
    sys.exit(0)
with Path(os.environ["TAURI_RECORD"]).open("a") as stream:
    stream.write(json.dumps(args) + "\n")
if args[:2] == ["android", "build"]:
    sys.exit(subprocess.call(["cargo", "tauri", "android", "android-studio-script", "--target", "aarch64"]))
'''

ADB = r'''#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path
with Path(os.environ["ADB_RECORD"]).open("a") as stream:
    stream.write(json.dumps(sys.argv[1:]) + "\n")
'''


def records(path: Path) -> list[list[str]]:
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def check(makefile: str) -> None:
    desktop = (ROOT / "desktop/Makefile").read_text()
    pin = HELPERS["pinned_tauri_cli_version"](desktop)
    phase = ["android", "android-studio-script", "--target", "aarch64"]
    debug = ["android", "build", "--debug", "--target", "aarch64", "x86_64", "--apk", "--aab", "--ci"]
    scenarios = [
        ("android-init", [], [["android", "init", "--ci"]], 0),
        ("android-dev", [], [["android", "dev"]], 0),
        ("android-build", [], [debug, phase], 0),
        ("android-build", ["ANDROID_PROFILE=release"], [[arg for arg in debug if arg != "--debug"], phase], 0),
        ("android-build", ["ANDROID_PROFILE=invalid"], [], 2),
        ("android-install-device", [], [], 2),
        ("android-install-device", ["ANDROID_DEVICE=phone-1"], [[arg for arg in debug if arg != "x86_64"], phase], 0),
        ("android-install-emu", ["ANDROID_EMULATOR=emulator-1234"], [[arg for arg in debug if arg != "aarch64"], phase], 0),
    ]
    for target, args, expected, status in scenarios:
        with tempfile.TemporaryDirectory(prefix="chan-android-make-") as directory:
            root = Path(directory)
            (root / "desktop").mkdir()
            (root / "mobile/android").mkdir(parents=True)
            (root / "Makefile").write_text(makefile)
            (root / "desktop/Makefile").write_text(desktop)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            executable = HELPERS["executable"]
            executable(bin_dir / "cargo", HELPERS["CARGO_INSTALL"])
            executable(bin_dir / "cargo-tauri", '#!/bin/sh\nprintf "tauri-cli stale\\n"\nexit 1\n')
            cargo_home = root / "cargo-home"
            (cargo_home / "bin").mkdir(parents=True)
            executable(cargo_home / "bin/cargo-tauri", '#!/bin/sh\nprintf "tauri-cli stale\\n"\nexit 1\n')
            executable(bin_dir / "adb", ADB)
            source = root / "pinned-source"
            executable(source, TAURI)
            pinned = root / ".build-tools/tauri-cli/bin/cargo-tauri"
            pinned.parent.mkdir(parents=True)
            executable(pinned, TAURI)
            env = {
                "PATH": f"{bin_dir}:/usr/bin:/bin",
                "CARGO_HOME": str(cargo_home),
                "EXPECTED_TAURI_VERSION": pin,
                "PINNED_STANDIN": str(source),
                "INSTALL_RECORD": str(root / "installs"),
                "TAURI_RECORD": str(root / "calls"),
                "ADB_RECORD": str(root / "adb-calls"),
            }
            result = subprocess.run(
                ["make", "-C", str(root), target, "WEB_ALREADY_BUILT=1", *args],
                env=env, capture_output=True, text=True, check=False,
            )
            assert result.returncode == status, (target, result.returncode, result.stdout, result.stderr)
            assert records(root / "calls") == expected, (target, records(root / "calls"), expected)
            if target.startswith("android-install-") and status == 0:
                serial = args[0].split("=", 1)[1]
                assert records(root / "adb-calls") == [
                    ["-s", serial, "install", "-r", "mobile/android/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk"],
                    ["-s", serial, "shell", "am", "start", "-n", "app.chan.android/.MainActivity"],
                ]
            else:
                assert not records(root / "adb-calls")


def main() -> None:
    makefile = (ROOT / "Makefile").read_text()
    check(makefile)
    mutants = {
        "missing AAB": makefile.replace("--apk --aab --ci", "--apk --ci"),
        "Cargo home omitted": makefile.replace("$${CARGO_HOME:-$$HOME/.cargo}/bin:", ""),
        "unpinned CLI": "\n".join(
            "ANDROID_TAURI = $(CARGO) tauri" if line.startswith("ANDROID_TAURI =") else line
            for line in makefile.splitlines()
        ),
    }
    for name, mutant in mutants.items():
        assert mutant != makefile, f"mutation did not apply: {name}"
        try:
            check(mutant)
        except AssertionError:
            print(f"RED: {name} refused")
        else:
            raise AssertionError(f"mutation was not detected: {name}")
    check(makefile)
    print("PASS: Android recipes, pinned CLI in Gradle, APK/AAB flags, explicit install serials")


if __name__ == "__main__":
    main()
