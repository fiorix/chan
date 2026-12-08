#!/usr/bin/env python3
"""Fail when the ordinary build matrix stops proving a shipped surface."""

from __future__ import annotations

import glob
import json
import re
import shlex
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]


class ContractError(RuntimeError):
    """One missing edge in the build graph."""


# The names of the chan binary a package links: the CLI, the `cs` alias, the
# two openers and the terminal the Linux desktop entries run by name.
ENTRY_POINTS = ("chan", "cs", "chan-files", "chan-edit", "chan-term")
# The desktop entries a desktop package installs: the app's own, the two that
# make it a file browser and a Markdown editor to `xdg-open`, and the one that
# makes it the terminal xdg-terminal-exec runs.
NAME_ENTRIES = ("chan-files.desktop", "chan-edit.desktop", "chan-term.desktop")
DESKTOP_ENTRIES = ("chan-desktop.desktop", *NAME_ENTRIES)


def read(relative: str) -> str:
    """The text of RELATIVE, or a contract failure that names the file."""
    try:
        return (ROOT / relative).read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        reason = error.strerror if isinstance(error, OSError) else str(error)
        raise ContractError(f"{relative}: cannot read: {reason}") from error


def require(haystack: str, needle: str, where: str) -> None:
    if needle not in haystack:
        raise ContractError(f"{where}: missing {needle!r}")


def make_target(makefile: str, name: str) -> str:
    lines = makefile.splitlines()
    start = next(
        (
            index
            for index, line in enumerate(lines)
            if re.match(rf"^{re.escape(name)}\s*:", line)
        ),
        None,
    )
    if start is None:
        raise ContractError(f"Makefile: missing target {name!r}")

    end = len(lines)
    target_pattern = re.compile(r"^[A-Za-z0-9_.-]+\s*:")
    for index in range(start + 1, len(lines)):
        line = lines[index]
        if target_pattern.match(line):
            end = index
            break
    return "\n".join(lines[start:end])


def require_target(makefile: str, name: str, needles: tuple[str, ...]) -> None:
    body = make_target(makefile, name)
    for needle in needles:
        require(body, needle, f"Makefile target {name}")


def require_unconditional_step(makefile: str, name: str, step: str) -> None:
    """STEP is a live recipe line of target NAME that runs on every host.

    A substring match would accept the line commented out, moved inside a
    conditional block, or folded into the line above it, and the gate would
    still read as wired. The line has to be exactly a tab and the step (no
    leading `#`, `@` or `-`), outside every `ifeq`/`ifneq`/`ifdef`/`ifndef`
    ... `endif` span of the target, and not continued from the line above
    it. make honours a directive behind leading spaces, but reads a tab-led
    `ifeq` or `endif` as a recipe line, so a directive is one whose first
    character is not a tab. A make-level comment or recipe line ending in a
    backslash swallows the line after it.
    """
    where = f"Makefile target {name}"
    depth = 0
    seen = False
    continued = False
    for line in make_target(makefile, name).splitlines():
        if re.match(r"^(?!\t)\s*(ifeq|ifneq|ifdef|ifndef)\b", line):
            depth += 1
        elif re.match(r"^(?!\t)\s*endif\b", line):
            depth -= 1
        elif line == f"\t{step}":
            if continued:
                raise ContractError(f"{where}: {step!r} is a continuation of the line above it")
            if depth > 0:
                raise ContractError(f"{where}: {step!r} runs inside a conditional block")
            seen = True
        continued = line.endswith("\\")
    if not seen:
        raise ContractError(f"{where}: missing the live unconditional recipe line {step!r}")


def workflow_job(workflow: str, name: str, path: str) -> str:
    lines = workflow.splitlines()
    marker = f"  {name}:"
    start = next(
        (index for index, line in enumerate(lines) if line == marker),
        None,
    )
    if start is None:
        raise ContractError(f"{path}: missing job {name!r}")

    end = len(lines)
    job_pattern = re.compile(r"^  [A-Za-z0-9_-]+:\s*$")
    for index in range(start + 1, len(lines)):
        if job_pattern.match(lines[index]):
            end = index
            break
    return "\n".join(lines[start:end])


def workflow_step(job: str, name: str, path: str) -> str:
    lines = job.splitlines()
    matches = [
        index for index, line in enumerate(lines)
        if line.strip() in (f"name: {name}", f"- name: {name}")
    ]
    if len(matches) != 1:
        raise ContractError(f"{path}: expected one step named {name!r}")
    start = next(
        (index for index in range(matches[0], -1, -1) if lines[index].startswith("      - ")),
        None,
    )
    if start is None:
        raise ContractError(f"{path}: malformed step {name!r}")
    end = next(
        (index for index in range(matches[0] + 1, len(lines)) if lines[index].startswith("      - ")),
        len(lines),
    )
    return "\n".join(lines[start:end])


def check_aur_branch_dry_run_workflow(workflow: str) -> None:
    path = ".github/workflows/publish-downstream.yml"
    require(
        workflow,
        "      source_ref:\n        description: Branch or commit SHA to validate for AUR with publish=false\n        required: false\n        type: string",
        path,
    )
    checkout_ref = (
        "ref: ${{ github.event_name == 'workflow_dispatch' && "
        "(!inputs.publish && inputs.source_ref || inputs.tag) || "
        "github.event.workflow_run.head_sha }}"
    )
    dispatch_guard = workflow_job(workflow, "dispatch-guard", path)
    expected_validation = r"""      - name: Validate branch source inputs
        if: ${{ github.event_name == 'workflow_dispatch' }}
        env:
          SOURCE_REF: ${{ inputs.source_ref }}
          RELEASE_TAG: ${{ inputs.tag }}
          TARGETS: ${{ inputs.targets }}
          PUBLISH: ${{ inputs.publish }}
        run: |
          set -euo pipefail
          if [ -n "$SOURCE_REF" ]; then
            if [ "$PUBLISH" = true ]; then
              echo "::error::source_ref requires publish=false"
              exit 1
            fi
            if [ "$TARGETS" != aur ]; then
              echo "::error::source_ref requires targets=aur"
              exit 1
            fi
            if [[ ! "$RELEASE_TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
              echo "::error::source_ref requires a GA vX.Y.Z tag"
              exit 1
            fi
            if [[ ! "$SOURCE_REF" =~ ^[0-9a-fA-F]{40}$ ]]; then
              if [[ ! "$SOURCE_REF" =~ ^[A-Za-z0-9_][A-Za-z0-9._/-]*$ ]] ||
                 [[ "$SOURCE_REF" == refs/* ]] ||
                 ! git check-ref-format --branch "$SOURCE_REF" >/dev/null 2>&1; then
                echo "::error::source_ref must be a 40-hex SHA or a plain branch name"
                exit 1
              fi
            fi
          fi"""
    validation = workflow_step(dispatch_guard, "Validate branch source inputs", path)
    if validation.split("\n  #", 1)[0].strip() != expected_validation.strip():
        raise ContractError(f"{path} job dispatch-guard: input validation step changed")
    guard_header = dispatch_guard.split("\n    steps:", 1)[0]
    if not guard_header.startswith(
        "  dispatch-guard:\n    name: Validate downstream dispatch inputs\n    runs-on: ubuntu-latest"
    ) or re.search(r"(?m)^    if:", guard_header):
        raise ContractError(f"{path} job dispatch-guard: guard must run unconditionally")
    expected_guard_job = (
        "  dispatch-guard:\n    name: Validate downstream dispatch inputs\n"
        "    runs-on: ubuntu-latest\n    steps:\n" + expected_validation
    )
    if dispatch_guard.split("\n  # Docker and Cachix", 1)[0].strip() != expected_guard_job.strip():
        raise ContractError(f"{path} job dispatch-guard: whole guard job changed")
    guarded = (
        "context", "copr-chan-trigger", "copr-desktop-trigger", "launchpad",
        "aur-auth", "aur-validate", "aur-bin-validate", "homebrew-auth", "homebrew-validate",
    )
    for name in guarded:
        header = workflow_job(workflow, name, path).split("\n    steps:", 1)[0]
        if not re.search(r"(?m)^    needs: dispatch-guard$", header):
            raise ContractError(f"{path} job {name}: missing live needs: dispatch-guard")
    homebrew_header = workflow_job(workflow, "homebrew-publish", path).split("\n    steps:", 1)[0]
    if not re.search(r"(?m)^    needs: \[dispatch-guard, homebrew-auth, homebrew-validate\]$", homebrew_header):
        raise ContractError(f"{path} job homebrew-publish: missing live dispatch-guard need")
    archive_if = (
        "if: ${{ github.event_name == 'workflow_dispatch' && "
        "inputs.source_ref != '' && !inputs.publish }}"
    )
    for name in ("aur-validate", "aur-bin-validate"):
        job = workflow_job(workflow, name, path)
        where = f"{path} job {name}"
        if re.search(r"\bsecrets\b|\bpermissions\s*:", job, re.IGNORECASE):
            raise ContractError(f"{where}: branch source validator must not name secrets or permissions")
        if name == "aur-validate" and re.search(r"github\s*\.\s*token", job, re.IGNORECASE):
            raise ContractError(f"{where}: branch source build must not receive github.token")
        guard = workflow_step(job, "Reject branch source when publishing", path)
        checkout = workflow_step(job, "Check out AUR source", path)
        archive = workflow_step(job, "Prepare branch source archive", path)
        require(job, "run: packaging/distros/arch/build-in-ci.sh", where)
        if not (
            job.index(guard) < job.index(checkout) < job.index(archive)
            < job.index("run: packaging/distros/arch/build-in-ci.sh")
        ):
            raise ContractError(
                f"{where}: branch guard, checkout, and archive must precede the AUR build"
            )
        expected_guard = """      - name: Reject branch source when publishing
        if: ${{ github.event_name == 'workflow_dispatch' && inputs.source_ref != '' && inputs.publish }}
        run: |
          echo "::error::source_ref requires publish=false"
          exit 1"""
        if guard.strip() != expected_guard.strip():
            raise ContractError(f"{where}: branch source guard step changed")
        for block, needles in (
            (checkout, ("uses: actions/checkout@v6", checkout_ref)),
            (
                archive,
                (
                    archive_if,
                    "set -euo pipefail",
                    'version="${RELEASE_TAG#v}"',
                    'git archive --format=tar --prefix="chan-$version/" HEAD | gzip -n',
                    'echo "AUR_LOCAL_SOURCE=$PWD/target/aur-branch-source/chan-$version.tar.gz" >> "$GITHUB_ENV"',
                ),
            ),
        ):
            for needle in needles:
                require(block, needle, where)
        if "continue-on-error:" in archive:
            raise ContractError(f"{where}: branch source guard and archive must fail closed")
        require(
            job,
            "RELEASE_TAG: ${{ github.event_name == 'workflow_dispatch' && inputs.tag || github.event.workflow_run.head_branch }}",
            where,
        )
    bin_job = workflow_job(workflow, "aur-bin-validate", path)
    reuse = workflow_step(bin_job, "Reuse a published asset", path)
    if re.search(r"github\s*\.\s*token", bin_job.replace(reuse, "", 1), re.IGNORECASE):
        raise ContractError(f"{path} job aur-bin-validate: github.token belongs only in asset reuse")
    require(
        reuse,
        "if: steps.recipe.outputs.present == 'true' && !(github.event_name == 'workflow_dispatch' && inputs.source_ref != '' && !inputs.publish)",
        f"{path} job aur-bin-validate",
    )
    if "\njobs:\n" not in workflow:
        raise ContractError(f"{path}: missing jobs block")
    before_jobs, jobs = workflow.split("\njobs:\n", 1)
    if not re.search(r"(?m)^permissions:\n  contents: read$", before_jobs):
        raise ContractError(f"{path}: workflow default permissions must remain contents: read")
    for env_block in re.findall(r"(?ms)^env:\s*\n(.*?)(?=^[A-Za-z][A-Za-z0-9_-]*:|\Z)", before_jobs):
        if "source_ref" in env_block:
            raise ContractError(f"{path}: source_ref must not reach workflow-level env")
        if re.search(r"\bsecrets\b", env_block, re.IGNORECASE):
            raise ContractError(f"{path}: publishing secrets must not reach workflow-level env")
    secret_jobs = {
        "copr-chan-trigger", "copr-desktop-trigger", "launchpad", "aur-auth",
        "aur-publish", "aur-bin-publish", "cachix-build", "homebrew-auth",
        "homebrew-publish", "docker-build", "docker-manifest",
    }
    skip_auth_line = "        inputs.source_ref == '' &&\n"
    expected_aur_if = """    if: >-
      ((github.event_name == 'workflow_dispatch' &&
        (inputs.targets == 'all' || inputs.targets == 'aur') &&
        inputs.source_ref == '' &&
        !contains(inputs.tag, '-')) ||
       (github.event.workflow_run.conclusion == 'success' &&
        github.event.workflow_run.event == 'push' &&
        startsWith(github.event.workflow_run.head_branch, 'v') &&
        !contains(github.event.workflow_run.head_branch, '-')))"""
    expected_bin_if = expected_aur_if + " &&\n      needs.aur-bin-validate.outputs.recipe == 'true'"
    for name in re.findall(r"^  ([A-Za-z0-9_-]+):\s*$", jobs, re.MULTILINE):
        job = workflow_job(workflow, name, path)
        if re.search(r"(?m)^    secrets:\s*inherit\s*$", job):
            raise ContractError(f"{path} job {name}: inherited publishing secrets are forbidden")
        if re.search(r"\bsecrets\b", job, re.IGNORECASE) and name not in secret_jobs:
            raise ContractError(f"{path} job {name}: unreviewed publishing secret")
        if name != "aur-bin-publish" and re.search(r"(?m)^    permissions:", job):
            raise ContractError(f"{path} job {name}: unreviewed write-token permissions")
        header = job.split("\n    steps:", 1)[0]
        if name != "cachix-substitute" and re.search(r"\b(?:always|failure|cancelled|success)\s*\(", header, re.IGNORECASE):
            raise ContractError(f"{path} job {name}: status function bypasses dispatch guard")
        if name in ("aur-auth", "aur-publish", "aur-bin-publish"):
            if job.count(skip_auth_line) != 1 or "source_ref" in job.replace(skip_auth_line, "", 1):
                raise ContractError(f"{path} job {name}: source_ref must only skip branch dry runs")
            dispatch_arm = header.split("github.event_name == 'workflow_dispatch' &&", 1)[1].split("github.event.workflow_run.conclusion", 1)[0]
            if skip_auth_line.strip() not in dispatch_arm:
                raise ContractError(f"{path} job {name}: source_ref must guard the dispatch arm")
            actual_if = "    if: >-\n" + header.split("    if: >-\n", 1)[1].split("\n    needs:", 1)[0]
            expected_if = expected_bin_if if name == "aur-bin-publish" else expected_aur_if
            if actual_if.strip() != expected_if.strip():
                raise ContractError(f"{path} job {name}: AUR dispatch condition changed")
        elif name not in ("dispatch-guard", "aur-validate", "aur-bin-validate") and "source_ref" in job:
            raise ContractError(
                f"{path} job {name}: source_ref must not reach a publishing or unrelated job"
            )
    for name, validation in (("aur-publish", "aur-validate"), ("aur-bin-publish", "aur-bin-validate")):
        job = workflow_job(workflow, name, path)
        require(job, f"needs: [aur-auth, {validation}]", f"{path} job {name}")
        require(
            job,
            "PUBLISH: ${{ github.event_name != 'workflow_dispatch' || inputs.publish }}",
            f"{path} job {name}",
        )


def check_aur_downstream_root(root: Path) -> int:
    path = ".github/workflows/publish-downstream.yml"
    try:
        check_aur_branch_dry_run_workflow((root / path).read_text(encoding="utf-8"))
    except (ContractError, OSError, UnicodeDecodeError) as error:
        print(f"build-matrix contract: FAIL: {error}", file=sys.stderr)
        return 1
    print("build-matrix contract: PASS")
    return 0


def check_appimage_workflow_tree(root: Path) -> None:
    for relative, job_name, has_matrix in (
        (".github/workflows/release.yml", "linux-desktop-artifacts", True),
        (".github/workflows/release-desktop.yml", "build", False),
    ):
        path = root / relative
        job = workflow_job(path.read_text(encoding="utf-8"), job_name, relative)
        if has_matrix:
            for needle in ("package_arch: amd64", "package_arch: arm64", "runs-on: ${{ matrix.os }}"):
                require(job, needle, f"{relative} job {job_name}")
        step = workflow_step(job, "Sign the AppImage updater payload", relative)
        step_conditions = re.findall(r"^(?:      - |        )if:\s*(.+)$", step, re.MULTILINE)
        if has_matrix and step_conditions:
            raise ContractError(f"{relative}: AppImage check must run on both matrix architectures")
        if not has_matrix:
            if step_conditions != ["matrix.os == 'ubuntu-latest'"]:
                raise ContractError(f"{relative}: AppImage sign step must run on the Linux leg")
            deps = workflow_step(job, "Install Linux Tauri build deps", relative)
            require(deps, "desktop-file-utils", relative)
        if re.search(r"^(?:      - |        )continue-on-error:\s*", step, re.MULTILINE):
            raise ContractError(f"{relative}: AppImage sign step must fail on a failed check")
        ordered = (
            "set -e",
            "payload=$(find target/release/bundle/appimage",
            "scripts/check-desktop-entries.py --appimage \"$payload\"",
            'cargo tauri signer sign "../../$payload"',
        )
        positions = [step.find(needle) for needle in ordered]
        if -1 in positions or positions != sorted(positions):
            raise ContractError(f"{relative}: sign step must check the same AppImage before signing")
        run_start = re.search(r"^        run: \|\s*$", step, re.MULTILINE)
        if not run_start:
            raise ContractError(f"{relative}: AppImage sign step needs a shell run block")
        run_lines = step[run_start.end() :].splitlines()
        check_command = 'scripts/check-desktop-entries.py --appimage "$payload"'
        checks = [index for index, line in enumerate(run_lines) if line.strip() == check_command]
        if len(checks) != 1:
            raise ContractError(f"{relative}: AppImage check must be a live sign-step command")
        base_indent = next(
            len(line) - len(line.lstrip()) for line in run_lines if line.strip() == "set -e"
        )
        depth = 0
        for index, line in enumerate(run_lines[: checks[0] + 1]):
            command = line.strip()
            if not command or command.startswith("#"):
                continue
            if command in {"fi", "esac", "done"}:
                depth -= 1
            if index == checks[0]:
                if depth or len(line) - len(line.lstrip()) != base_indent:
                    raise ContractError(f"{relative}: AppImage check must run unconditionally")
            if re.match(r"set\s", command) and (
                re.search(r"(?:^|\s)\+[a-zA-Z]*e[a-zA-Z]*(?:\s|;|$)", command)
                or re.search(r"(?:^|\s)\+o\s+errexit(?:\s|;|$)", command)
            ):
                raise ContractError(f"{relative}: AppImage sign step disables errexit before the check")
            if re.match(r"(?:if|case|while|for|until)\b", command):
                depth += 1


def check_appimage_workflow_contract() -> None:
    check_appimage_workflow_tree(ROOT)


def check_appimage_workflow_root(root: Path) -> int:
    try:
        check_appimage_workflow_tree(root)
    except (ContractError, OSError) as error:
        print(f"build-matrix contract: FAIL: {error}", file=sys.stderr)
        return 1
    print("build-matrix contract: PASS")
    return 0


def check_release_build_id_tree(root: Path) -> None:
    """Keep installed Windows identity checks wired to both packaging workflows."""
    require_unconditional_step(
        (root / "Makefile").read_text(encoding="utf-8"),
        "build-matrix-check",
        "bash scripts/test-check-release-build-id.sh",
    )
    for relative, job_name, version, conditions in (
        (".github/workflows/release.yml", "windows-artifacts", "$env:VERSION", []),
        (
            ".github/workflows/release-desktop.yml", "build",
            '(Get-Content -LiteralPath "desktop/src-tauri/tauri.conf.json" -Raw | ConvertFrom-Json).version',
            ["matrix.os == 'windows-latest'"],
        ),
    ):
        job = workflow_job((root / relative).read_text(encoding="utf-8"), job_name, relative)
        step = workflow_step(job, "Verify Windows Authenticode signatures", relative)
        actual = re.findall(r"^(?:      - |        )if:\s*(.+)$", step, re.MULTILINE)
        if actual != conditions or re.search(r"^(?:      - |        )continue-on-error:", step, re.MULTILINE):
            raise ContractError(f"{relative}: installed build identity must be checked on every Windows package")
        expected = r'''            $expectedVersion = VERSION
            $gitBash = Join-Path $env:ProgramFiles "Git\bin\bash.exe"
            if (-not (Test-Path -LiteralPath $gitBash -PathType Leaf)) {
              throw "Git Bash not found at $gitBash"
            }
            foreach ($name in @("chan", "chan-desktop")) {
              & $gitBash scripts/check-release-build-id.sh $expectedVersion $name (Join-Path $installDir "$name.exe")
              if ($LASTEXITCODE -ne 0) {
                throw "Installed $name does not identify the clean release commit"
              }
            }'''.replace("VERSION", version)
        require(step, expected, f"{relative}: installed build identity check")
        positions = [step.find(needle) for needle in (
            "$install = Start-Process", expected, "} finally {", "$uninstall = Start-Process",
        )]
        if -1 in positions or positions != sorted(positions):
            raise ContractError(f"{relative}: build identity must be checked after install and before uninstall")
        if job_name == "windows-artifacts":
            require(job, "mkdir -p target/release-artifacts target/staging", relative)
            for line in job.splitlines():
                if not line.lstrip().startswith("#") and re.search(
                    r'''(?<![\w/.-])(?:staging|release-artifacts)(?=$|[/\s"'])''', line,
                ):
                    raise ContractError(f"{relative}: generated release files must stay under ignored target/")


def check_release_build_id_contract() -> None:
    check_release_build_id_tree(ROOT)


def check_release_build_id_root(root: Path) -> int:
    try:
        check_release_build_id_tree(root)
    except (ContractError, OSError) as error:
        print(f"build-matrix contract: FAIL: {error}", file=sys.stderr)
        return 1
    print("build-matrix contract: PASS")
    return 0


def check_appimage_tools_contract() -> None:
    relative = "packaging/desktop/linuxdeploy-tools.json"
    manifest = json.loads(read(relative))
    if set(manifest) != {"_decision", "x86_64", "aarch64"}:
        raise ContractError(f"{relative}: expected x86_64 and aarch64 pins")
    for arch in ("x86_64", "aarch64"):
        tools = manifest[arch]
        names = {
            f"AppRun-{arch}",
            f"linuxdeploy-07333c6-{arch}.AppImage",
            "linuxdeploy-plugin-appimage.AppImage",
            f"runtime-{arch}",
        }
        if len(tools) != 4 or {tool["name"] for tool in tools} != names:
            raise ContractError(f"{relative}: expected three Tauri tools and one runtime for {arch}")
        for tool in tools:
            if not re.fullmatch(r"[0-9a-f]{64}", tool["sha256"]):
                raise ContractError(f"{relative}: invalid SHA-256 for {arch} {tool['name']}")
            url = tool["url"]
            if not url.startswith("https://github.com/") or "/releases/download/" not in url:
                raise ContractError(f"{relative}: {arch} {tool['name']} lacks a release URL")
            if "/continuous/" in url:
                raise ContractError(f"{relative}: {arch} {tool['name']} uses a floating release")
    makefile = read("desktop/Makefile")
    require(makefile, "packaging/desktop/seed-linuxdeploy-tools.py", "desktop/Makefile")
    require(makefile, ".build-tools/tauri-appimage-cache", "desktop/Makefile")
    for target in ("bundle-appimage",):
        recipe = make_target(makefile, target)
        seed = recipe.find('python3 "$(TAURI_APPIMAGE_SEED)" --cache-home "$(TAURI_APPIMAGE_CACHE_HOME)" --arch "$$(uname -m)"')
        bundle = recipe.find("$(TAURI) bundle --bundles appimage")
        verify = recipe.find('--arch "$$(uname -m)" --verify-cache')
        runtime = recipe.find('--arch "$$(uname -m)" --verify-runtime')
        if seed < 0 or bundle < seed:
            raise ContractError(f"desktop/Makefile target {target}: seed must precede Tauri bundling")
        if verify < bundle:
            raise ContractError(f"desktop/Makefile target {target}: cache names must be verified after bundling")
        if runtime < bundle:
            raise ContractError(f"desktop/Makefile target {target}: embedded runtime must be verified after bundling")
        require(recipe, 'XDG_CACHE_HOME="$(TAURI_APPIMAGE_CACHE_HOME)"', f"desktop/Makefile target {target}")
        require(recipe, 'LDAI_RUNTIME_FILE="$(TAURI_APPIMAGE_CACHE_HOME)/runtime/runtime-$$(uname -m)"', f"desktop/Makefile target {target}")
    seeder = read("packaging/desktop/seed-linuxdeploy-tools.py")
    for needle in ("digest(source) != expected", "os.replace(temporary, target)", "download(url, source, expected)", "def verify_cache(", "def verify_runtime("):
        require(seeder, needle, "packaging/desktop/seed-linuxdeploy-tools.py")


def check_make_contract() -> None:
    makefile = read("Makefile")
    require_target(
        makefile,
        "pre-push",
        (
            "$(MAKE) build-matrix-check",
            "$(MAKE) host-build-check WEB_ALREADY_BUILT=1",
        ),
    )
    # The Nix cargoHash steps read files only, so they run on every host;
    # the sdme contract beside them is Linux-only, and a step that slid into
    # that block would still match as a substring.
    for step in ("$(MAKE) nix-hash-contract-check", "$(MAKE) nix-hash-check"):
        require_unconditional_step(makefile, "pre-push", step)
    # The AUR check() contract is only as good as the shapes its contract
    # test proves it refuses, so the target that runs one runs the other.
    require_target(
        makefile,
        "build-matrix-check",
        (
            "$(PYTHON) scripts/check-build-matrix.py",
            "$(PYTHON) scripts/test-check-build-matrix.py",
        ),
    )
    require_target(
        makefile,
        "nix-hash-check",
        ("scripts/check-nix-cargo-hash.sh",),
    )
    require_target(
        makefile,
        "nix-hash-contract-check",
        ("scripts/test-check-nix-cargo-hash.sh",),
    )
    require_target(
        makefile,
        "nix-hash-pin",
        ('scripts/check-nix-cargo-hash.sh pin "$(CARGO_HASH)"',),
    )
    require_target(
        makefile,
        "ci-linux-build",
        (
            "host-devserver-build-check",
            "$(MAKE) -C desktop ci-linux WEB_ALREADY_BUILT=1",
        ),
    )
    require_target(
        makefile,
        "ci-macos",
        ("$(CARGO) test --all-targets", "$(MAKE) ci-macos-build"),
    )
    require_target(
        makefile,
        "ci-windows",
        ("$(MAKE) -C desktop ci-windows", "chan-desktop.exe"),
    )
    require_target(
        makefile,
        "ci-linux-packages",
        (
            "$(MAKE) web",
            "$(MAKE) linux-deb WEB_ALREADY_BUILT=1",
            "$(MAKE) linux-rpm WEB_ALREADY_BUILT=1",
        ),
    )
    require_target(
        makefile,
        "freebsd-chan-tarball",
        (
            "$(MAKE) -C packaging/freebsd",
            'FREEBSD_TARGET="$(FREEBSD_TARGET)"',
            'FREEBSD_SYSROOT="$(FREEBSD_SYSROOT)"',
            'FREEBSD_CARGO_FLAGS="$(FREEBSD_CARGO_FLAGS)"',
        ),
    )
    require(
        makefile,
        "FREEBSD_ARM64_TOOLCHAIN ?= nightly-2026-08-23",
        "Makefile",
    )
    require_target(
        makefile,
        "freebsd-arm64-chan-tarball",
        (
            "$(MAKE) freebsd-chan-tarball",
            "FREEBSD_TARGET=aarch64-unknown-freebsd",
            'CARGO="$(CARGO) +$(FREEBSD_ARM64_TOOLCHAIN)"',
            'FREEBSD_CARGO_FLAGS="-Z build-std=std,panic_abort"',
        ),
    )
    require_target(
        makefile,
        "ci-distro-sources",
        ("$(MAKE) copr-srpm", "$(MAKE) ppa-source"),
    )
    require_target(
        makefile,
        "nix-check",
        (
            'flake check --all-systems --no-build "$(NIX_FLAKE)"',
            "for package in chan chan-desktop",
            'build --no-link --print-out-paths "$(NIX_FLAKE)#$$package"',
            'scripts/smoke-nix-package.sh "$$out" "$$package"',
        ),
    )
    require_target(
        makefile,
        "docker-gateway-build",
        ("packaging/docker/build.sh --gateway-only",),
    )
    # release.yml builds the gateway through this recipe alone, so a stale
    # gateway/Cargo.lock re-resolves inside a release build unless the recipe
    # itself refuses it. pre-push runs the clippy, rustdoc and test recipes
    # before gateway-build, and an unlocked one rewrites the stale lock on
    # disk, which the locked build then accepts, so every cargo line that
    # resolves the gateway workspace carries the flag.
    require_target(makefile, "gateway-build", ("$(CARGO) build --locked",))
    require_target(makefile, "gateway-lint", ("$(CARGO) clippy --locked",))
    require_target(makefile, "gateway-doc", ("$(CARGO) doc --locked",))
    require_target(
        makefile,
        "gateway-test",
        (
            "$(CARGO) test --locked --workspace --lib",
            "$(CARGO) test --locked -p devserver-proxy",
            "$(CARGO) test --locked --workspace --bins",
        ),
    )


def check_desktop_contract() -> None:
    desktop_makefile = read("desktop/Makefile")
    for target, needles in (
        (
            "ci-linux",
            (
                "ci-linux-prereqs",
                "bundle-appimage",
                "$(BUNDLE_DIR)/appimage",
                "check-desktop-entries.py\" --appimage",
                "smoke-built-devserver.sh",
            ),
        ),
        (
            "bundle-appimage",
            (
                "bundle --bundles appimage --config tauri.appimage.conf.json",
                "$(BUNDLE_DIR)/appimage/Chan_",
                'mv "$$image.sig" "$$renamed.sig"',
            ),
        ),
        (
            "ci-macos",
            (
                "--bundles app",
                "$(CI_MACOS_CONFIG)",
                "codesign --verify",
                "smoke-built-devserver.sh",
            ),
        ),
        (
            "ci-windows",
            (
                "--bundles nsis",
                "$(CI_WINDOWS_CONFIG)",
                "$(BUNDLE_DIR)/nsis",
            ),
        ),
    ):
        require_target(desktop_makefile, target, needles)
    require(
        desktop_makefile,
        "CI_MACOS_CONFIG := tauri.ci.macos.conf.json",
        "desktop/Makefile",
    )
    require(
        desktop_makefile,
        "CI_WINDOWS_CONFIG := tauri.ci.windows.conf.json",
        "desktop/Makefile",
    )
    require(
        desktop_makefile,
        "CI_WEB_PREREQ = $(if $(filter 1,$(WEB_ALREADY_BUILT)),,web)",
        "desktop/Makefile",
    )
    require_target(
        desktop_makefile,
        "ci-linux-prereqs",
        ("xdg-open", "xdg-mime", "xdg-utils"),
    )

    macos = json.loads(read("desktop/src-tauri/tauri.ci.macos.conf.json"))
    identity = macos["bundle"]["macOS"]["signingIdentity"]
    if identity != "-":
        raise ContractError("macOS CI package must use Tauri's ad-hoc identity")

    windows = json.loads(read("desktop/src-tauri/tauri.ci.windows.conf.json"))
    bundle = windows["bundle"]
    if bundle["windows"]["signCommand"] is not None:
        raise ContractError("Windows CI package must not require release secrets")
    require(
        json.dumps(bundle["resources"], sort_keys=True),
        "../../target/release/chan.exe",
        "Windows CI bundle resources",
    )


def check_name_contract() -> None:
    """Every package links the binary's names, and every desktop package carries their entries.

    `chan-files`, `chan-edit` and `chan-term` are dispatched on the program
    name, so a package that does not link them lacks them, and a desktop entry
    whose file a package does not install never reaches `xdg-open` or
    xdg-terminal-exec. NAME stands for each linked name and ENTRY for each
    entry that runs one. The AppImage takes the entries through Tauri's bundle
    files; its links come from the desktop's shim installer instead, as an
    AppImage has no `/usr/bin`.
    """
    cli_names = ENTRY_POINTS[1:]
    packages = (
        ("packaging/distros/debian/chan/debian/rules", cli_names,
         ("ln -s chan debian/chan/usr/bin/NAME",), ()),
        ("packaging/distros/debian/chan-desktop/debian/rules", ENTRY_POINTS,
         ("ln -s chan-desktop $(DESTROOT)/usr/bin/NAME",),
         ("install -Dm644 packaging/distros/shared/ENTRY",
          "$(DESTROOT)/usr/share/applications/ENTRY")),
        ("packaging/distros/fedora/chan.spec", cli_names,
         ("ln -s chan %{buildroot}%{_bindir}/NAME", "%{_bindir}/NAME\n"), ()),
        ("packaging/distros/fedora/chan-desktop.spec", ENTRY_POINTS,
         ("ln -s chan-desktop %{buildroot}%{_bindir}/NAME", "%{_bindir}/NAME\n"),
         ("install -Dm644 packaging/distros/shared/ENTRY",
          "desktop-file-validate %{buildroot}%{_datadir}/applications/ENTRY",
          "%{_datadir}/applications/ENTRY\n")),
        ("packaging/distros/arch/aur/chan/PKGBUILD.in", cli_names,
         ('ln -s chan "$pkgdir/usr/bin/NAME"',), ()),
        ("packaging/distros/arch/aur/chan-desktop/PKGBUILD.in", ENTRY_POINTS,
         ('ln -s chan-desktop "$pkgdir/usr/bin/NAME"',),
         ("desktop-file-validate packaging/distros/shared/ENTRY",
          "install -Dm644 packaging/distros/shared/ENTRY")),
        ("packaging/nix/chan.nix", cli_names, ('ln -s chan "$out/bin/NAME"',), ()),
        ("packaging/nix/chan-desktop.nix", ENTRY_POINTS,
         ('ln -s chan-desktop "$out/bin/NAME"',),
         ("install -Dm644 packaging/distros/shared/ENTRY",
          '"$out/share/applications/ENTRY"')),
    )
    for path, names, link_needles, entry_needles in packages:
        text = read(path)
        for name in names:
            for needle in link_needles:
                require(text, needle.replace("NAME", name), path)
        for entry in NAME_ENTRIES:
            for needle in entry_needles:
                require(text, needle.replace("ENTRY", entry), path)
    # The AppImage carries the entries outside usr/share/applications: linuxdeploy
    # links the first desktop file it lists there into the image's root, and
    # AppRun runs the first it reads in that root.
    linux = json.loads(read("desktop/src-tauri/tauri.conf.json"))["bundle"]["linux"]
    for bundle, directory in (
        ("deb", "/usr/share/applications"),
        ("rpm", "/usr/share/applications"),
        ("appimage", "/usr/share/chan/applications"),
    ):
        files = linux.get(bundle, {}).get("files", {})
        for entry in NAME_ENTRIES:
            if files.get(f"{directory}/{entry}") != f"../../packaging/distros/shared/{entry}":
                raise ContractError(
                    f"desktop/src-tauri/tauri.conf.json: bundle.linux.{bundle}.files must install "
                    f"packaging/distros/shared/{entry} at {directory}/{entry}"
                )
    appimage = linux.get("appimage", {}).get("files", {})
    swept = sorted(path for path in appimage if path.startswith("/usr/share/applications/"))
    if swept:
        raise ContractError(
            "desktop/src-tauri/tauri.conf.json: bundle.linux.appimage.files must install "
            f"nothing under /usr/share/applications, got {', '.join(swept)}"
        )


def check_workflow_contract() -> None:
    core = read(".github/workflows/ci.yml")
    require(core, "pull_request:", ".github/workflows/ci.yml")
    require(core, "branches: [main]", ".github/workflows/ci.yml")
    path = ".github/workflows/ci.yml"
    jobs = {
        "linux": (
            "runs-on: ubuntu-latest",
            "xdg-utils",
            "run: make ci-linux",
        ),
        "macos": (
            "runs-on: macos-latest",
            "python3 chan/scripts/select-newest-xcode.py",
            "run: make ci-macos",
        ),
        "windows": ("runs-on: windows-latest", "run: make ci-windows"),
        "linux-packages": ("run: make ci-linux-packages",),
        "distro-sources": ("run: make ci-distro-sources",),
        "aur": (
            "packaging/distros/arch/build-in-ci.sh",
            "AUR_LOCAL_SOURCE=$archive",
        ),
        "nix": (
            "cachix/install-nix-action@v31",
            "cachix/cachix-action@v17",
            "run: make nix-check",
        ),
        "docker-chan": (
            "docker/setup-buildx-action@v4",
            "run: make docker-chan-build",
        ),
    }
    for name, needles in jobs.items():
        job = workflow_job(core, name, path)
        for needle in needles:
            require(job, needle, f"{path} job {name}")

    for workflow_path in (
        ".github/workflows/ci.yml",
        ".github/workflows/release.yml",
        ".github/workflows/release-desktop.yml",
    ):
        workflow = read(workflow_path)
        require(
            workflow,
            "python3 chan/scripts/select-newest-xcode.py",
            workflow_path,
        )
        if "Xcode_*.app | sort -V" in workflow:
            raise ContractError(
                f"{workflow_path}: GNU sort -V is not portable to macOS"
            )

    gateway = read(".github/workflows/gateway-ci.yml")
    containers = workflow_job(
        gateway,
        "containers",
        ".github/workflows/gateway-ci.yml",
    )
    require(
        containers,
        "docker/setup-buildx-action@v4",
        ".github/workflows/gateway-ci.yml job containers",
    )
    require(
        containers,
        "run: make docker-gateway-build",
        ".github/workflows/gateway-ci.yml job containers",
    )

    downstream = read(".github/workflows/publish-downstream.yml")
    check_aur_branch_dry_run_workflow(downstream)
    for workflow_path, workflow in (
        (".github/workflows/ci.yml", core),
        (".github/workflows/publish-downstream.yml", downstream),
    ):
        if "accept-flake-config" in workflow:
            raise ContractError(
                f"{workflow_path}: must not trust cache settings from the checked-out flake"
            )

    release = read(".github/workflows/release.yml")
    linux_cli = workflow_job(
        release,
        "linux-cli-artifacts",
        ".github/workflows/release.yml",
    )
    for needle in (
        "name: linux CLI tarball (${{ matrix.musl_target }})",
        "target: ${{ matrix.musl_target }}",
        "make linux-chan-tarball LINUX_TARGET=${{ matrix.musl_target }}",
        "name: release-linux-cli-${{ matrix.musl_target }}",
    ):
        require(
            linux_cli,
            needle,
            ".github/workflows/release.yml job linux-cli-artifacts",
        )
    if "matrix.target" in linux_cli or "unknown-linux-gnu" in linux_cli:
        raise ContractError(
            ".github/workflows/release.yml job linux-cli-artifacts: "
            "musl build carries a gnu or generic target field"
        )

    freebsd_cli = workflow_job(
        release,
        "freebsd-cli-artifacts",
        ".github/workflows/release.yml",
    )
    for needle in (
        "name: FreeBSD CLI tarball (x86_64-unknown-freebsd)",
        "needs: context",
        "runs-on: ubuntu-latest",
        "target: x86_64-unknown-freebsd",
        "key: freebsd-x86_64-unknown-freebsd",
        "save-if: false",
        "rustup target add x86_64-unknown-freebsd",
        "sudo apt-get install -y clang lld llvm",
        "llvm-ar --version",
        "llvm-ranlib --version",
        "15.0-RELEASE/base.txz",
        "ac0c933cc02ee8af4da793f551e4a9a15cdcf0e67851290b1e8c19dd6d30bba8",
        "make freebsd-chan-tarball FREEBSD_TARGET=x86_64-unknown-freebsd",
        "*ELF\\ 64-bit*FreeBSD*statically\\ linked*",
        "name: release-freebsd-cli",
        "chan-x86_64-unknown-freebsd.tar.gz",
    ):
        require(
            freebsd_cli,
            needle,
            ".github/workflows/release.yml job freebsd-cli-artifacts",
        )
    if "aarch64-unknown-freebsd" in freebsd_cli:
        raise ContractError(
            ".github/workflows/release.yml job freebsd-cli-artifacts: "
            "amd64 job must remain on the pinned stable target"
        )

    freebsd_cli_arm64 = workflow_job(
        release,
        "freebsd-cli-arm64-artifacts",
        ".github/workflows/release.yml",
    )
    for needle in (
        "name: FreeBSD CLI tarball (aarch64-unknown-freebsd)",
        "needs: context",
        "runs-on: ubuntu-latest",
        "FREEBSD_TARGET: aarch64-unknown-freebsd",
        "toolchain: nightly-2026-08-23",
        "components: rust-src",
        "cache: false",
        "key: freebsd-aarch64-unknown-freebsd",
        "save-if: false",
        "sudo apt-get install -y clang lld llvm",
        "llvm-ar --version",
        "llvm-ranlib --version",
        "releases/arm64/aarch64/15.0-RELEASE/base.txz",
        "d63d5c5bd01a1e2d8b990102abd5077a26e8232bb1d02234deaed420e71f1343",
        "make freebsd-arm64-chan-tarball",
        "*ELF\\ 64-bit*ARM\\ aarch64*FreeBSD*statically\\ linked*",
        "name: release-freebsd-cli-arm64",
        "chan-aarch64-unknown-freebsd.tar.gz",
    ):
        require(
            freebsd_cli_arm64,
            needle,
            ".github/workflows/release.yml job freebsd-cli-arm64-artifacts",
        )
    if "cp chan/rust-toolchain.toml" in freebsd_cli_arm64:
        raise ContractError(
            ".github/workflows/release.yml job freebsd-cli-arm64-artifacts: "
            "tier-3 arm64 job must not select the repository's stable toolchain"
        )
    if "rustup target add aarch64-unknown-freebsd" in freebsd_cli_arm64:
        raise ContractError(
            ".github/workflows/release.yml job freebsd-cli-arm64-artifacts: "
            "tier-3 arm64 target must build std from rust-src"
        )

    publish_release = workflow_job(
        release,
        "publish-release",
        ".github/workflows/release.yml",
    )
    for needle in (
        "- freebsd-cli-artifacts",
        "- freebsd-cli-arm64-artifacts",
    ):
        require(
            publish_release,
            needle,
            ".github/workflows/release.yml job publish-release",
        )

    freebsd_packaging = read("packaging/freebsd/Makefile")
    for needle in (
        "FREEBSD_TARGET ?= x86_64-unknown-freebsd",
        "FREEBSD_ABI_TARGET ?= $(FREEBSD_TARGET)15.0",
        "FREEBSD_CARGO_FLAGS ?=",
        "x86_64-unknown-freebsd|aarch64-unknown-freebsd",
        "FREEBSD_TARGET_ENV := aarch64_unknown_freebsd",
        "FREEBSD_TARGET_ENV_UPPER := AARCH64_UNKNOWN_FREEBSD",
        "-C target-feature=+crt-static",
        "-C link-arg=--target=$(FREEBSD_ABI_TARGET)",
        "-C link-arg=--sysroot=$(FREEBSD_SYSROOT_ABS)",
        "CARGO_TARGET_$(FREEBSD_TARGET_ENV_UPPER)_LINKER",
        "CC_$(FREEBSD_TARGET_ENV)",
        '$(CARGO) build $(FREEBSD_CARGO_FLAGS) --release --target "$(FREEBSD_TARGET)" -p chan',
        '$(TARBALL_STAGE)/chan',
        '$(TARBALL_STAGE)/LICENSE',
        '$(TARBALL_STAGE)/README.md',
    ):
        require(
            freebsd_packaging,
            needle,
            "packaging/freebsd/Makefile",
        )

    for package, trigger_name, verify_name in (
        ("chan", "copr-chan-trigger", "copr-chan-verify"),
        ("chan-desktop", "copr-desktop-trigger", "copr-desktop-verify"),
    ):
        trigger = workflow_job(
            downstream,
            trigger_name,
            ".github/workflows/publish-downstream.yml",
        )
        for needle in (
            f"\n          PACKAGE: {package}\n",
            "posted_at: ${{ steps.trigger.outputs.posted_at }}",
            "webhook_present: ${{ steps.trigger.outputs.webhook_present }}",
            "id: trigger",
            'curl -sf -X POST "${WEBHOOK}${PACKAGE}/"',
            "frozen from the tag push until the probe confirms both packages",
        ):
            require(
                trigger,
                needle,
                f".github/workflows/publish-downstream.yml job {trigger_name}",
            )

        verify = workflow_job(
            downstream,
            verify_name,
            ".github/workflows/publish-downstream.yml",
        )
        for needle in (
            f"needs: {trigger_name}",
            f"\n          PACKAGE: {package}\n",
            f"POSTED_AT: ${{{{ needs.{trigger_name}.outputs.posted_at }}}}",
            f"WEBHOOK_PRESENT: ${{{{ needs.{trigger_name}.outputs.webhook_present }}}}",
            "CANONICAL: ${{ contains(fromJSON('[\"fiorix/chan\",\"hexcroft/chan\"]'), github.repository) }}",
            "run: packaging/distros/copr/verify-copr-publication.sh",
        ):
            require(
                verify,
                needle,
                f".github/workflows/publish-downstream.yml job {verify_name}",
            )

    for needle in (
        "launchpad:",
        "aur-validate:",
        "cachix-build:",
        "cachix-substitute:",
        "docker-build:",
        "ubuntu-24.04-arm",
        "cachix/cachix-action@v17",
        "cachix push chan",
    ):
        require(
            downstream,
            needle,
            ".github/workflows/publish-downstream.yml",
        )

    cachix_build = workflow_job(
        downstream,
        "cachix-build",
        ".github/workflows/publish-downstream.yml",
    )
    for needle in (
        "for package in chan chan-desktop",
        'nix build --no-link --print-out-paths ".#$package"',
        'scripts/smoke-nix-package.sh "$out" "$package"',
        'cachix push chan "$CHAN_OUT"',
        'cachix push chan "$CHAN_DESKTOP_OUT"',
        'scripts/cachix-pin.sh "$mode" chan "$CACHIX_KEEP" "$SYSTEM"',
        '"chan=$CHAN_OUT" "chan-desktop=$CHAN_DESKTOP_OUT"',
    ):
        require(
            cachix_build,
            needle,
            ".github/workflows/publish-downstream.yml job cachix-build",
        )

    cachix_substitute = workflow_job(
        downstream,
        "cachix-substitute",
        ".github/workflows/publish-downstream.yml",
    )
    for needle in (
        "for package in chan chan-desktop",
        'nix build --no-link --max-jobs 0 --print-out-paths ".#$package"',
        'scripts/smoke-nix-package.sh "$out" "$package"',
    ):
        require(
            cachix_substitute,
            needle,
            ".github/workflows/publish-downstream.yml job cachix-substitute",
        )

    docker_build = workflow_job(
        downstream,
        "docker-build",
        ".github/workflows/publish-downstream.yml",
    )
    for needle in (
        "needs.context.result == 'success' &&",
        "github.event_name == 'workflow_dispatch'",
        "(inputs.targets == 'all' || inputs.targets == 'docker')) ||",
        "github.event_name == 'workflow_run'",
    ):
        require(
            docker_build,
            needle,
            ".github/workflows/publish-downstream.yml job docker-build",
        )
    if "inputs.targets == 'cachix'" in docker_build:
        raise ContractError(
            ".github/workflows/publish-downstream.yml job docker-build: "
            "Cachix dispatches must not schedule Docker builds"
        )


def workflow_triggers(workflow: str, path: str) -> dict[str, dict[str, list[str]]]:
    """The `paths` and `paths-ignore` pattern lists under each `on:` event.

    Line-based like workflow_job, since the checker has no YAML parser: the
    block is the lines after a bare `on:` up to the next unindented key, an
    event is a two-space key in it, a filter is a four-space `paths:` or
    `paths-ignore:` under that event, and its patterns are the six-space
    `- ` items after it, quoted or bare. A filter with no pattern is an
    error rather than an empty list, because GitHub reads an empty `paths`
    as selecting nothing, which never runs the workflow.
    """
    lines = workflow.splitlines()
    start = next((index for index, line in enumerate(lines) if line == "on:"), None)
    if start is None:
        raise ContractError(f"{path}: missing the on: block")

    triggers: dict[str, dict[str, list[str]]] = {}
    event = None
    filter_name = None
    for line in lines[start + 1 :]:
        if line.strip() == "" or line.lstrip().startswith("#"):
            continue
        if not line.startswith(" "):
            break
        event_match = re.match(r"^  ([A-Za-z_]+):", line)
        if event_match:
            event = event_match.group(1)
            triggers.setdefault(event, {})
            filter_name = None
            continue
        filter_match = re.match(r"^    (paths|paths-ignore):\s*$", line)
        if filter_match and event is not None:
            filter_name = filter_match.group(1)
            triggers[event][filter_name] = []
            continue
        item = re.match(r"""^      - (?:'([^']*)'|"([^"]*)"|(\S+))\s*$""", line)
        if item and filter_name is not None:
            pattern = next(group for group in item.groups() if group is not None)
            triggers[event][filter_name].append(pattern)
            continue
        filter_name = None

    for event_name, filters in triggers.items():
        for name, patterns in filters.items():
            if not patterns:
                raise ContractError(f"{path}: on.{event_name}.{name} lists no pattern")
    return triggers


def filter_pattern(pattern: str) -> re.Pattern[str]:
    """The regex GitHub's filter pattern cheat sheet describes for PATTERN.

    `**` matches anything, `*` anything but a slash, `?` and `+` quantify
    the character before them, `[...]` is a character class, every other
    character is literal, and a pattern is anchored at the repository root.
    A `**` standing alone between separators matches zero or more whole
    directories, which is how `docs/**/*.md` reaches `docs/hello.md`.
    """
    regex = []
    index = 0
    while index < len(pattern):
        char = pattern[index]
        if pattern.startswith("**", index):
            before = index == 0 or pattern[index - 1] == "/"
            after = pattern[index + 2 : index + 3] == "/"
            if before and after:
                regex.append("(?:.*/)?")
                index += 3
            else:
                regex.append(".*")
                index += 2
            continue
        if char == "*":
            regex.append("[^/]*")
        elif char in "?+":
            regex.append(char)
        elif char == "[":
            end = pattern.find("]", index)
            if end == -1:
                raise ContractError(f"filter pattern {pattern!r}: unclosed [")
            regex.append(pattern[index : end + 1])
            index = end + 1
            continue
        else:
            regex.append(re.escape(char))
        index += 1
    return re.compile("^" + "".join(regex) + "$")


def filter_selects(patterns: list[str], path: str) -> bool:
    """Whether the ordered filter PATTERNS select PATH.

    Patterns apply in order: a matching `!` pattern after a positive match
    drops the path, a matching positive pattern after that picks it up
    again, and a path no pattern mentions is not selected.
    """
    selected = False
    for pattern in patterns:
        negate = pattern.startswith("!")
        if filter_pattern(pattern[1:] if negate else pattern).match(path):
            selected = not negate
    return selected


def toml_module():
    """The tomllib module, or a contract failure that names the floor.

    Only the gateway trigger contract parses TOML, so the import happens
    here rather than at the top of the file: on an interpreter older than
    3.11 every other contract still runs, and this one fails with its
    reason instead of the whole checker dying at import.
    """
    try:
        import tomllib
    except ImportError as error:
        version = ".".join(str(part) for part in sys.version_info[:3])
        raise ContractError(
            "the gateway trigger contract needs Python 3.11 or newer for "
            f"tomllib; {sys.executable} is Python {version}"
        ) from error
    return tomllib


def manifest(relative: str) -> dict:
    """RELATIVE parsed as TOML, or a contract failure that names the file."""
    tomllib = toml_module()
    try:
        return tomllib.loads(read(relative))
    except tomllib.TOMLDecodeError as error:
        raise ContractError(f"{relative}: not valid TOML: {error}") from error


def dependency_tables(data: dict, dev: bool) -> list[dict]:
    """The dependency tables of one manifest that reach a build.

    Plain, build and per-target tables, plus the dev ones when DEV. A path
    dependency's own dev-dependencies never enter its consumer's build, so
    the walk past the gateway's manifests reads the build tables only.
    """
    kinds = ["dependencies", "build-dependencies"]
    if dev:
        kinds.append("dev-dependencies")
    tables = [data.get(kind, {}) for kind in kinds]
    for target in data.get("target", {}).values():
        tables.extend(target.get(kind, {}) for kind in kinds)
    return tables


def path_dependency(spec: object, base: Path) -> Path | None:
    if isinstance(spec, dict) and "path" in spec:
        return (base / spec["path"]).resolve()
    return None


def gateway_member_dirs(gateway_dir: Path, workspace: dict) -> list[Path]:
    """The directories gateway/Cargo.toml's `members` list names.

    Cargo expands a glob member against the workspace manifest's directory
    and keeps the matches that hold a Cargo.toml and that `exclude` does not
    name; a literal member is taken as written, so a missing manifest fails
    when the walk reads it.
    """
    excluded = {(gateway_dir / path).resolve() for path in workspace.get("exclude", [])}
    dirs: list[Path] = []
    for member in workspace["members"]:
        if any(char in member for char in "*?["):
            matches = sorted(glob.glob(member, root_dir=gateway_dir))
            dirs.extend(
                gateway_dir / match
                for match in matches
                if (gateway_dir / match / "Cargo.toml").is_file()
                and (gateway_dir / match).resolve() not in excluded
            )
        else:
            dirs.append(gateway_dir / member)
    return [path.resolve() for path in dirs]


def gateway_root_crates() -> dict[str, str]:
    """Every root workspace crate the gateway workspace compiles.

    Repo-relative crate directory to the edge that reaches it. The walk
    starts inside gateway/: gateway/Cargo.toml, every directory its
    `members` list names or matches, and every crate under gateway/ one of
    those reaches by path, since cargo makes such a crate an implicit
    member and compiles it whether `members` lists it or not. Each of
    those manifests is read with its dev-dependencies, since Gateway CI
    compiles the members' tests, and resolves `workspace = true` through
    gateway/Cargo.toml's [workspace.dependencies]. The seeds are the path
    targets leaving gateway/ in those manifests, and in gateway/Cargo.toml's
    [workspace.dependencies], [patch.<registry>] and [replace] tables,
    since cargo builds a patched or replaced crate from that path in place
    of the registry one. From each seed the walk follows the build tables:
    a `workspace = true` edge resolves through the root Cargo.toml's
    [workspace.dependencies], a direct `path` resolves beside the manifest,
    and either lands on a root crate when it points inside the repository.
    Breadth first, so a crate the gateway names directly reports that edge
    rather than one further down the chain.
    """
    gateway_dir = (ROOT / "gateway").resolve()
    workspace = manifest("gateway/Cargo.toml")
    gateway_workspace = workspace.get("workspace", {}).get("dependencies", {})
    internal = [gateway_dir] + gateway_member_dirs(gateway_dir, workspace["workspace"])
    visited: set[Path] = set()
    pending: list[tuple[Path, str]] = []
    while internal:
        crate_dir = internal.pop(0)
        if crate_dir in visited:
            continue
        visited.add(crate_dir)
        relative = f"{crate_dir.relative_to(ROOT).as_posix()}/Cargo.toml"
        data = workspace if crate_dir == gateway_dir else manifest(relative)
        tables = [("dependency", table) for table in dependency_tables(data, dev=True)]
        if crate_dir == gateway_dir:
            tables.append(("dependency", gateway_workspace))
            for registry, table in data.get("patch", {}).items():
                tables.append((f"patch.{registry}", table))
            tables.append(("replace", data.get("replace", {})))
        for kind, table in tables:
            for name, spec in table.items():
                if isinstance(spec, dict) and spec.get("workspace") is True:
                    target = path_dependency(gateway_workspace.get(name), gateway_dir)
                else:
                    target = path_dependency(spec, crate_dir)
                if target is None:
                    continue
                if target.is_relative_to(gateway_dir):
                    internal.append(target)
                else:
                    pending.append((target, f"{relative} {kind} {name}"))

    root_workspace = manifest("Cargo.toml")["workspace"]["dependencies"]
    reached: dict[Path, str] = {}
    while pending:
        crate_dir, edge = pending.pop(0)
        if crate_dir in reached:
            continue
        if not crate_dir.is_relative_to(ROOT):
            raise ContractError(
                f"{edge}: path dependency {crate_dir} leaves the repository"
            )
        reached[crate_dir] = edge
        relative = crate_dir.relative_to(ROOT).as_posix()
        for table in dependency_tables(manifest(f"{relative}/Cargo.toml"), dev=False):
            for name, spec in table.items():
                if isinstance(spec, dict) and spec.get("workspace") is True:
                    target = path_dependency(root_workspace.get(name), ROOT)
                else:
                    target = path_dependency(spec, crate_dir)
                if target is not None:
                    pending.append((target, f"{relative}/Cargo.toml dependency {name}"))
    return {path.relative_to(ROOT).as_posix(): edge for path, edge in reached.items()}


def check_gateway_trigger_contract() -> None:
    """Gateway CI runs on every root workspace crate the gateway compiles.

    The gateway builds the root's tunnel crates by path, those crates read
    the root Cargo.toml through `workspace = true`, and only Gateway CI runs
    the gateway's Postgres-backed integration tests and container builds,
    so a change to any of them that its filter does not select reaches
    neither. Both event filters must select every file of every crate in
    that closure and the root Cargo.toml; a few file paths stand in for a
    directory, since a filter is a pattern list, and build.rs is one of
    them so a list that selects only a crate's manifest and src/ fails.
    The two filters are one list on purpose, and everything ci.yml ignores
    must be selected here, so that no change escapes both gates.
    """
    path = ".github/workflows/gateway-ci.yml"
    triggers = workflow_triggers(read(path), path)
    lists: dict[str, list[str]] = {}
    for event in ("push", "pull_request"):
        if "paths" not in triggers.get(event, {}):
            raise ContractError(f"{path}: missing on.{event}.paths")
        lists[event] = triggers[event]["paths"]
    if lists["push"] != lists["pull_request"]:
        raise ContractError(f"{path}: on.push.paths and on.pull_request.paths differ")

    crates = gateway_root_crates()
    if not crates:
        raise ContractError(
            "gateway/Cargo.toml: no path dependency reaches the root workspace; "
            "retire this contract if the gateway stopped consuming root crates"
        )
    samples = {
        "Cargo.toml": (
            "the root Cargo.toml, whose [workspace.dependencies] decide what the "
            "root crates the gateway compiles are built against"
        )
    }
    for crate_dir, edge in sorted(crates.items()):
        for sample in ("Cargo.toml", "build.rs", "src/lib.rs", "src/deep/nested.rs"):
            samples[f"{crate_dir}/{sample}"] = f"{crate_dir} is reached from {edge}"
    for event, patterns in lists.items():
        for sample, reason in samples.items():
            if not filter_selects(patterns, sample):
                raise ContractError(
                    f"{path}: on.{event}.paths does not select {sample} ({reason})"
                )

    core_path = ".github/workflows/ci.yml"
    core = workflow_triggers(read(core_path), core_path)
    for event in ("push", "pull_request"):
        ignored = core.get(event, {}).get("paths-ignore")
        if not ignored:
            raise ContractError(f"{core_path}: missing on.{event}.paths-ignore")
        for pattern in ignored:
            if pattern not in lists[event]:
                raise ContractError(
                    f"{core_path}: on.{event}.paths-ignore {pattern!r} is not in "
                    f"{path} on.{event}.paths, so a change there runs neither gate"
                )


def check_docker_contract() -> None:
    script = read("packaging/docker/build.sh")
    require(script, "--chan-only", "packaging/docker/build.sh")
    require(script, "--gateway-only", "packaging/docker/build.sh")
    require(script, "docker buildx version", "packaging/docker/build.sh")
    require(
        script,
        'build "${CHAN_DF}" "" "chan:${TAG}"',
        "packaging/docker/build.sh",
    )
    for target in (
        "identity",
        "profile",
        "devserver-proxy",
        "devserver-control",
        "admin",
    ):
        require(
            script,
            f'build "${{GW_DF}}" {target} "chan-gateway-{target}:${{TAG}}"',
            "packaging/docker/build.sh",
        )


def check_nix_contract() -> None:
    flake = read("flake.nix")
    for needle in (
        '"x86_64-linux"',
        '"aarch64-linux"',
        "chan = pkgs.callPackage ./packaging/nix/chan.nix",
        "chan-desktop = pkgs.callPackage ./packaging/nix/chan-desktop.nix",
        "inherit chan chan-desktop;",
        "default = chan-desktop;",
    ):
        require(flake, needle, "flake.nix")

    headless = read("packaging/nix/chan.nix")
    for needle in (
        'pname = "chan";',
        'src = "${finalAttrs.src}/web";',
        'CHAN_PACKAGED = "nix";',
        'cargoBuildFlags = [\n    "-p"\n    "chan"\n  ];',
        'ln -s chan "$out/bin/cs"',
        'ln -s chan "$out/bin/chan-files"',
        'ln -s chan "$out/bin/chan-edit"',
        'ln -s chan "$out/bin/chan-term"',
        'test ! -e "$out/lib/systemd/user/chan-devserver.service"',
    ):
        require(headless, needle, "packaging/nix/chan.nix")
    if not re.search(r'cargoHash = "sha256-[A-Za-z0-9+/=]{44}";', headless):
        raise ContractError(
            "packaging/nix/chan.nix: cargoHash must be a pinned sha256. "
            "A placeholder builds nowhere, and the install page advertises "
            "this output."
        )
    for forbidden in (
        "webkitgtk_4_1",
        "wrapGAppsHook4",
        "desktop-file-utils",
        "libappindicator-gtk3",
        "glib-networking",
        "chan-desktop.desktop",
        "share/icons",
    ):
        if forbidden in headless:
            raise ContractError(
                f"packaging/nix/chan.nix: headless package contains {forbidden!r}"
            )

    desktop = read("packaging/nix/chan-desktop.nix")
    for needle in (
        'CHAN_PACKAGED = "nix";',
        'cargoBuildFlags = [',
        '"chan-desktop"',
        'ln -s chan-desktop "$out/bin/chan"',
        'ln -s chan-desktop "$out/bin/cs"',
        'ln -s chan-desktop "$out/bin/chan-files"',
        'ln -s chan-desktop "$out/bin/chan-edit"',
        'ln -s chan-desktop "$out/bin/chan-term"',
        'test ! -e "$out/lib/systemd/user/chan-devserver.service"',
    ):
        require(desktop, needle, "packaging/nix/chan-desktop.nix")

    npm_hash_pattern = re.compile(
        r'npmDeps = fetchNpmDeps \{.*?hash = "([^"]+)";',
        re.DOTALL,
    )
    headless_npm_hash = npm_hash_pattern.search(headless)
    desktop_npm_hash = npm_hash_pattern.search(desktop)
    if headless_npm_hash is None or desktop_npm_hash is None:
        raise ContractError("Nix derivations must both declare npmDeps.hash")
    if headless_npm_hash.group(1) != desktop_npm_hash.group(1):
        raise ContractError("Nix derivations must share the web npmDeps.hash")
    require(
        desktop,
        'src = "${finalAttrs.src}/web";',
        "packaging/nix/chan-desktop.nix",
    )

    smoke = read("scripts/smoke-nix-package.sh")
    for needle in (
        'case "$PACKAGE" in',
        "chan)",
        "chan-desktop)",
        "headless package contains desktop path",
        '"$BIN/chan" upgrade --check',
        '"self-upgrade is disabled"',
        'scripts/smoke-built-devserver.sh "$BIN/chan"',
    ):
        require(smoke, needle, "scripts/smoke-nix-package.sh")


AUR_RECIPES = (
    "packaging/distros/arch/aur/chan/PKGBUILD.in",
    "packaging/distros/arch/aur/chan-desktop/PKGBUILD.in",
)
# The prebuilt recipe builds nothing, so it is held to the recipe whose
# package tree it installs instead of to the check() contract.
AUR_BIN_RECIPE = "packaging/distros/arch/aur/chan-desktop-bin/PKGBUILD.in"
AUR_BIN_SOURCE = "packaging/distros/arch/aur/chan-desktop/PKGBUILD.in"

# cargo subcommands that resolve and fetch but compile nothing, so the
# binary the recipe installs cannot come out of them. Every other
# subcommand, a third-party one such as `cargo auditable` included, is held
# to the package selection rule.
CARGO_NON_BUILDING = frozenset(
    {"fetch", "generate-lockfile", "locate-project", "metadata", "pkgid", "tree", "vendor"}
)

# Commands that can run cargo with a selection this check cannot read.
OPAQUE_RUNNERS = frozenset({"bash", "eval", "gmake", "just", "make", "sh", "xargs"})

# A word that names cargo: the bare program, a path to it, or either one at
# the edge of a backtick command substitution.
CARGO_WORD = re.compile(r"(?:^|[/`])cargo(?:`|$)")

# makepkg's own name for the package a recipe builds, expanded the way bash
# would; the recipe's `pkgname=` line gives its value.
PKGNAME_EXPANSION = re.compile(r"\$\{pkgname\}|\$pkgname(?![A-Za-z0-9_])")

# Any other parameter expansion or command substitution in a word, whose
# value this check cannot know.
SHELL_EXPANSION = re.compile(r"\$\{[^}]*\}?|\$[A-Za-z_][A-Za-z0-9_]*|\$.?|`[^`]*`?")

# The characters that end a word in bash, so a `#` after one starts a comment.
SHELL_WORD_ENDS = " \t;&|()<>"


def shell_function(text: str, name: str, path: str) -> list[tuple[int, str]]:
    """The body of shell function NAME in TEXT, as (line number, line) pairs.

    The recipes write every function as `name() {` at column zero and close
    it with a `}` alone on a line, which is the shape makepkg's own
    templates use; anything else fails rather than being read partially.
    """
    lines = text.splitlines()
    starts = [
        index for index, line in enumerate(lines)
        if re.match(rf"^{name}\(\)\s*\{{\s*$", line)
    ]
    if len(starts) != 1:
        raise ContractError(f"{path}: expected one `{name}() {{` line")
    start = starts[0]
    for end in range(start + 1, len(lines)):
        if lines[end] == "}":
            return [(index + 1, lines[index]) for index in range(start + 1, end)]
    raise ContractError(f"{path}: {name}() is not closed by a `}}` line")


def shell_code(text: str) -> tuple[str, bool]:
    """TEXT up to the comment bash would see in it, and whether it continues.

    bash starts a comment only at a `#` that begins a word, outside quotes,
    and a backslash continues the line only when it is the last character,
    unescaped and outside single quotes; a backslash inside a comment is
    part of the comment and continues nothing.
    """
    quote = ""
    escaped = False
    previous = " "
    for index, character in enumerate(text):
        if escaped:
            # An escaped character belongs to the word, so a `#` after it
            # does not begin one.
            escaped = False
            previous = "\\"
            continue
        if character == "\\" and quote != "'":
            escaped = True
        elif quote:
            if character == quote:
                quote = ""
        elif character in "'\"":
            quote = character
        elif character == "#" and previous in SHELL_WORD_ENDS:
            return text[:index], False
        previous = character
    return text, escaped


def shell_commands(
    body: list[tuple[int, str]], path: str, *, literal: bool = False
) -> list[tuple[int, list[str]]]:
    """The simple commands in BODY as (first line number, words) pairs.

    Lines are joined where bash joins them, removing the backslash and the
    newline outright, so a word split across two lines is one word. `;`,
    `&&`, `||`, `|` and parentheses end a command, so a cargo call chained
    after another one is read on its own. Leading `NAME=value` assignments
    are dropped. Literal mode retains assignments and refuses shell control
    operators and redirects so an artifact writer cannot hide behind them.
    """
    commands = []
    pending = ""
    pending_line = 0
    for number, line in body:
        if not pending:
            pending_line = number
        code, continues = shell_code(pending + line)
        if continues:
            pending = code[:-1]
            continue
        pending = ""
        lexer = shlex.shlex(code, posix=True, punctuation_chars=True)
        lexer.whitespace_split = True
        lexer.commenters = ""
        try:
            tokens = list(lexer)
        except ValueError as error:
            raise ContractError(
                f"{path}:{pending_line}: cannot split the command: {error}"
            ) from error
        if literal:
            if any(token and all(c in ";&|()<>" for c in token) for token in tokens):
                raise ContractError(
                    f"{path}:{pending_line}: artifact ownership requires simple "
                    "commands without shell control operators or redirections"
                )
            if tokens:
                commands.append((pending_line, tokens))
            continue
        words: list[str] = []
        for token in tokens + [";"]:
            if token and all(character in ";&|()" for character in token):
                while words and re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", words[0]):
                    words.pop(0)
                if words:
                    commands.append((pending_line, words))
                words = []
            else:
                words.append(token)
    if pending:
        raise ContractError(
            f"{path}:{pending_line}: the last command ends in a continuation"
        )
    return commands


def cargo_selection(arguments: list[str]) -> tuple[list[str], list[str], list[str]]:
    """The packages ARGUMENTS select, any wider selection, and feature flags.

    The second list names every flag that selects beyond `-p`: `--workspace`
    or its alias `--all` select every member, and `--manifest-path` selects
    whatever manifest it points at. The third names every feature flag.
    Short flags are read as the clusters cargo accepts, so the `p` of `-rp X`
    (`--release` then `-p X`) is a selection and the `F` of `-rF X` a
    feature flag. Scanning stops at `--`, after which the words belong to
    the test binaries rather than to cargo.
    """
    packages: list[str] = []
    wider: list[str] = []
    features: list[str] = []
    words = iter(arguments)
    for word in words:
        if word == "--":
            break
        if word in ("--workspace", "--all"):
            wider.append(word)
        elif word == "--package":
            packages.append(next(words, ""))
        elif word.startswith("--package="):
            packages.append(word.removeprefix("--package="))
        elif word == "--manifest-path" or word.startswith("--manifest-path="):
            wider.append("--manifest-path")
        elif word == "--features" or word.startswith("--features="):
            features.append("--features")
        elif word == "--all-features":
            features.append("--all-features")
        elif word.startswith("-") and not word.startswith("--"):
            cluster = word[1:]
            for index, flag in enumerate(cluster):
                # The short options that take a value, joined or as the next
                # word; every other letter is a switch.
                if flag in "pFjZ":
                    value = cluster[index + 1 :] or next(words, "")
                    if flag == "p":
                        packages.append(value)
                    elif flag == "F":
                        features.append("-F")
                    break
    return packages, wider, features


def check_aur_check_selection_contract() -> None:
    """An AUR package installs the release binary saved by build().

    Each building cargo call selects the package with `-p` (or `$pkgname`)
    and nothing wider, names no feature, and carries no shell expansion
    this check cannot resolve. A command that runs cargo in a shape the
    check does not read (behind a wrapper, inside a compound command, a
    variable-named program, make or a shell) is refused with its line, as
    is a check() with no building cargo call left; scripts/
    test-check-build-matrix.py proves each refusal.

    makepkg runs check() between build() and package(). A cargo test build
    resolves dev-dependency features and can overwrite target/release's
    binary when integration tests need it. Package selection alone cannot
    keep those features out of an installed binary: the selected package's
    own dev-dependencies can enable them too.

    build() saves target/release/<pkgname> as package-bin/<pkgname> after
    its last cargo build. package() installs that copy, outside cargo's
    target directory, and neither check() nor package() may write it.
    check_aur_artifact pins the literal source and destination and a small
    command grammar, refusing unreadable writers and path expansions.
    It trusts the commands' implementations, including the tests, and
    does not parse manifests or run cargo's resolver. A package build and
    comparison of its artifacts must prove the installed file's contents.
    """
    for path in AUR_RECIPES:
        check_aur_recipe(path, read(path))


def check_aur_recipe(path: str, recipe: str) -> None:
    """The AUR package selection and saved-binary contracts for one recipe."""
    pkgname = re.search(r"^pkgname=([A-Za-z0-9_.+-]+)$", recipe, re.MULTILINE)
    if pkgname is None:
        raise ContractError(f"{path}: no `pkgname=` line")
    package = pkgname.group(1)
    if package == "chan-desktop":
        options = re.findall(r"^options(?:\+)?=.*$", recipe, re.MULTILINE)
        active = re.sub(r"(?m)(^|\s)#.*$", "", recipe)
        # Bash can replace the array in a conditional or on an indented line.
        if options != ["options=(!lto !debug)"] or len(re.findall(r"\boptions\b", active)) != 1:
            raise ContractError(
                f"{path}: chan-desktop must set `options=(!lto !debug)` once "
                "to keep the release build within the AUR runner memory limit"
            )
    cargo_calls = 0
    for number, words in shell_commands(shell_function(recipe, "check", path), path):
        program = words[0]
        where = f"{path}:{number}: check() runs `{' '.join(words)}`"
        if program.startswith("$"):
            raise ContractError(
                f"{where}, a program named by a variable, so its package "
                "selection cannot be read"
            )
        if Path(program).name in OPAQUE_RUNNERS:
            raise ContractError(
                f"{where}, which can run cargo with a package selection "
                f"this check cannot read; call cargo with `-p {package}`"
            )
        if program != "cargo" and not program.endswith("/cargo"):
            # A command that names cargo anywhere but as its program runs it
            # through something this check does not read (a wrapper such as
            # timeout, env or sudo, `!`, a brace group, the body of an if or
            # a for, a command substitution), so it is refused rather than
            # guessed at: the contract holds only for calls it can read.
            if any(CARGO_WORD.search(word) for word in words):
                raise ContractError(
                    f"{where}, which runs cargo behind `{program}`, a shape "
                    "this check cannot read; call cargo as the command itself "
                    f"with `-p {package}`"
                )
            continue
        arguments = [PKGNAME_EXPANSION.sub(package, word) for word in words[1:]]
        if arguments and arguments[0].startswith("+"):
            arguments = arguments[1:]
        subcommand = next((word for word in arguments if not word.startswith("-")), None)
        if subcommand in CARGO_NON_BUILDING:
            continue
        cargo_calls += 1
        # Words after `--` reach the test binaries, not cargo's selection.
        cargo_words = arguments[: arguments.index("--")] if "--" in arguments else arguments
        for word in cargo_words:
            expansion = SHELL_EXPANSION.search(word)
            if expansion:
                raise ContractError(
                    f"{where}, and {expansion.group(0)!r} is a shell expansion this "
                    f"check cannot resolve, so it could select anything; only "
                    f"$pkgname resolves, to {package}"
                )
        packages, wider, features = cargo_selection(arguments)
        if features:
            raise ContractError(
                f"{where}, and {', '.join(dict.fromkeys(features))} selects features; "
                "check() uses the selected package's default test features"
            )
        if wider:
            raise ContractError(
                f"{where}, and {', '.join(wider)} selects beyond {package}, "
                "the package this recipe installs"
            )
        if not packages:
            raise ContractError(
                f"{where} with no `-p`, which selects the workspace's "
                f"default members instead of {package} alone"
            )
        others = sorted(set(packages) - {package})
        if others:
            raise ContractError(
                f"{where}, which selects {', '.join(others)}; only "
                f"{package}, the package this recipe installs, may be selected"
            )
    if cargo_calls == 0:
        raise ContractError(
            f"{path}: check() runs no cargo build or test, so the selection "
            "this contract pins is gone; update the contract with the recipe"
        )
    check_aur_artifact(path, recipe, package)


def check_aur_artifact(path: str, recipe: str, package: str) -> None:
    """Pin the saved release binary and refuse unreadable shell writers.

    This is a deliberately small recipe grammar, not a shell interpreter.
    build() ends by copying its release output outside target/. Later
    commands may run the selected cargo tests or write below $pkgdir only.
    Cargo, make and test internals are trusted; this reads no feature graph.
    """
    saved = f"package-bin/{package}"
    copy = ["install", "-Dm755", f"target/release/{package}", saved]
    binary_install = ["install", "-Dm755", saved, f"$pkgdir/usr/bin/{package}"]
    bodies = {
        name: shell_commands(shell_function(recipe, name, path), path, literal=True)
        for name in ("build", "check", "package")
    }
    exports = (
        ["export", "RUSTUP_TOOLCHAIN=stable"],
        ["export", "CARGO_TARGET_DIR=target"],
        ["export", "CHAN_PACKAGED=aur"],
    )
    copied = False
    installed = False
    last_build = -1
    copy_index = -1

    def package_destination(word: str) -> bool:
        return bool(
            re.fullmatch(r"\$pkgdir/(?:[A-Za-z0-9_+.-]+/)*[A-Za-z0-9_+.-]*/?", word)
        ) and all(
            part not in (".", "..") for part in word.split("/")
        )

    for phase, commands in bodies.items():
        if not commands or commands[0][1] != ["cd", "chan-$pkgver"]:
            raise ContractError(f"{path}: {phase}() must start in chan-$pkgver")
        if phase in ("build", "check") and [words for _, words in commands[1:4]] != list(exports):
            raise ContractError(f"{path}: {phase}() must export the pinned toolchain, target and package marker before running commands")
        for index, (number, raw_words) in enumerate(commands):
            words = [PKGNAME_EXPANSION.sub(package, word) for word in raw_words]
            where = f"{path}:{number}: {phase}() runs `{' '.join(words)}`"
            if index == 0 or words in exports:
                continue
            if phase == "build":
                if words == copy:
                    if copied:
                        raise ContractError(f"{where}: build() writes the saved binary twice")
                    copied = True
                    copy_index = index
                    continue
                if words == ["cargo", "build", "--frozen", "--release", "-p", package]:
                    last_build = index
                    continue
                if words == ["make", "web", "WEB_SKIP_INSTALL=1"] and not copied:
                    continue
            elif phase == "check":
                # Selection and expansion checks above read cargo's arguments.
                # The saved path must not become an output of cargo vendor,
                # --target-dir or a test-binary argument either.
                if (words[0] == "cargo" or words[0].endswith("/cargo")) and not any(
                    "package-bin" in word for word in words
                ):
                    continue
                if words == ["true"] or words in (
                    ["desktop-file-validate", f"packaging/distros/shared/{entry}"]
                    for entry in DESKTOP_ENTRIES
                ):
                    continue
                if words[0] == "echo" and not any(SHELL_EXPANSION.search(word) for word in words):
                    continue
            else:
                if words == binary_install:
                    if installed:
                        raise ContractError(f"{where}: package() installs its binary twice")
                    installed = True
                    continue
                if words[0:2] == ["install", "-Dm755"]:
                    raise ContractError(f"{where}: package() must install the saved binary from {saved}")
                if words[0:2] == ["install", "-Dm644"]:
                    sources = words[2:-1]
                    if sources and sources[-1] == "-t":
                        sources = sources[:-1]
                    if (
                        sources and package_destination(words[-1])
                        and words[-1].startswith(("$pkgdir/usr/share/", "$pkgdir/usr/lib/"))
                        and all(
                        re.fullmatch(r"[A-Za-z0-9_./@+-]+", source)
                        and not source.startswith(("/", "package-bin/"))
                        and ".." not in source.split("/")
                        for source in sources
                        )
                    ):
                        continue
                if (
                    len(words) == 4 and words[:2] == ["ln", "-s"]
                    and words[2] == package
                    and words[3] in {f"$pkgdir/usr/bin/{name}" for name in ENTRY_POINTS if name != package}
                ):
                    continue
            raise ContractError(
                f"{where}: cannot prove this command preserves the saved binary {saved}; "
                "use the literal build copy and package install paths"
            )
    if not copied:
        raise ContractError(f"{path}: build() must save its release binary to {saved}")
    if last_build < 0 or copy_index <= last_build:
        number = bodies["build"][copy_index][0]
        raise ContractError(f"{path}:{number}: the saved binary must be copied after the last cargo build")
    if not installed:
        raise ContractError(f"{path}: package() must install the saved binary from {saved}")


NODE_MAJOR_FILE = ".nvmrc"


def declared_node_major() -> str:
    """The node major every bundle builds on, as `.nvmrc` states it.

    One bare major such as `22` and nothing else: a Docker `FROM` tag and a
    nixpkgs attribute name can carry only a major, so a minor, a `v` prefix
    or an nvm alias in the file would leave the sites that cannot read it
    with nothing to agree with.
    """
    text = read(NODE_MAJOR_FILE)
    major = text.strip()
    if not re.fullmatch(r"[1-9][0-9]*", major):
        raise ContractError(
            f"{NODE_MAJOR_FILE}: expected one bare node major such as 22, "
            f"found {text!r}"
        )
    return major


def workflow_steps(workflow: str, action: str) -> list[tuple[int, int, dict[str, tuple[str, int]]]]:
    """Each step of WORKFLOW that uses ACTION, with its job and its inputs.

    Line-based like workflow_job: a step is its `- uses:` line (or the
    `uses:` line under a `- name:`), the action quoted or bare, plus every
    line indented past that dash, its job is the nearest two-space key
    above it, and its inputs are the scalar `key: value` lines in that
    span, quoted or bare, each with the 1-based line it sits on. Every such
    key in the step counts, wherever it sits, so a version input a typo
    moved out of `with:` is still seen rather than accepted. The tuple is
    the job's line, the step's line, and the inputs. A job key that carries
    a trailing comment is not seen as a job, as in workflow_job, so its
    steps count toward the job above it.
    """
    lines = workflow.splitlines()
    job_pattern = re.compile(r"^  [A-Za-z0-9_-]+:\s*$")
    steps: list[tuple[int, int, dict[str, tuple[str, int]]]] = []
    job_line = 0
    for index, line in enumerate(lines):
        if job_pattern.match(line):
            job_line = index + 1
        match = re.match(rf"""^(\s*)(- )?uses:\s*['"]?{re.escape(action)}@""", line)
        if not match:
            continue
        dash = len(match.group(1)) - (0 if match.group(2) else 2)
        inputs: dict[str, tuple[str, int]] = {}
        for number, later in enumerate(lines[index + 1 :], start=index + 2):
            stripped = later.strip()
            if stripped == "" or stripped.startswith("#"):
                continue
            if len(later) - len(later.lstrip()) <= dash:
                break
            key = re.match(
                r"""^\s*([A-Za-z0-9_-]+):\s*"""
                r"""(?:'([^']*)'|"([^"]*)"|([^\s#'"][^#]*?))?\s*(?:#.*)?$""",
                later,
            )
            if key:
                value = next((group for group in key.groups()[1:] if group is not None), "")
                inputs[key.group(1)] = (value.strip(), number)
        steps.append((job_line, index + 1, inputs))
    return steps


def workflow_run_lines(workflow: str) -> list[tuple[int, int, str]]:
    """Each command line of every `run:` step in WORKFLOW, with its job.

    Line-based like workflow_steps: a `run:` body is the value on the key's
    own line plus every later line indented past the key (a `|` or `>`
    block), and a line whose first non-blank character is `#` is a shell
    comment and not returned. The tuple is the job's line, the 1-based line
    the command sits on, and the command text.
    """
    lines = workflow.splitlines()
    job_pattern = re.compile(r"^  [A-Za-z0-9_-]+:\s*$")
    commands: list[tuple[int, int, str]] = []
    job_line = 0
    for index, line in enumerate(lines):
        if job_pattern.match(line):
            job_line = index + 1
        match = re.match(r"^(\s*)(- )?run:(.*)$", line)
        if not match:
            continue
        column = len(match.group(1)) + (2 if match.group(2) else 0)
        body = [(index + 1, match.group(3))]
        for number, later in enumerate(lines[index + 1 :], start=index + 2):
            if later.strip() and len(later) - len(later.lstrip()) <= column:
                break
            body.append((number, later))
        for number, text in body:
            stripped = text.strip()
            if stripped and not stripped.startswith("#"):
                commands.append((job_line, number, stripped))
    return commands


# A command that installs the web workspace or builds a bundle from it, so
# the node that runs it is the node the bundle is built on.
BUNDLE_BUILD = re.compile(
    r"\bnpm(?:\s|$)|\bmkdist\b|\bmake\b[^;&|]*?\s(?:web[A-Za-z0-9_-]*|distros-tarball)(?=[\s;&|)]|$)"
)


def check_node_major_contract() -> None:
    """One node major, stated in `.nvmrc`, builds the bundles this can see.

    That is every bundle a GitHub workflow builds, the container images and
    the Nix packages; the COPR SRPM stage builds its bundles on the mock
    chroot's own `nodejs` (`.copr/Makefile`), which this cannot reach and
    which is 22 or 24 on Fedora 43 and 44 today.

    The workflows read the file: every setup-node step names it through
    `node-version-file`, at the path where its job's actions/checkout put
    the repository (`chan/.nvmrc` under `path: chan`, `.nvmrc` for a root
    checkout), since setup-node resolves that input from the runner's
    workspace, and none carries a `node-version` literal, the right major
    included, since a literal is a second place to edit. A checkout that
    names a `repository` is some other repository's and offers no
    `.nvmrc` of ours, so it does not count. The checkout has to come before
    the setup-node step, and a checkout that pins a `ref` counts only when
    it is the job's one checkout of this repository, since beside another
    it is some other revision than the tree the job builds. A job whose
    `run:` steps install or build the web workspace (`npm`, `mkdist`, a
    `make web*` or `make distros-tarball` target) needs such a step before
    them, since without one the bundle builds on whatever node the runner
    image carries and no setup-node step exists to check. The Docker images and
    the Nix packages cannot read the file (a `FROM` tag and a nixpkgs
    attribute are fixed before anything runs), so they name the major and
    this holds them to it.
    """
    major = declared_node_major()
    workflows_dir = ROOT / ".github" / "workflows"
    workflows = sorted(workflows_dir.glob("*.yml")) + sorted(workflows_dir.glob("*.yaml"))
    steps = 0
    for workflow_path in workflows:
        path = workflow_path.relative_to(ROOT).as_posix()
        workflow = read(path)
        # Per job, each checkout of this repository: its line, the path its
        # .nvmrc lands at, and the `ref` it pins, if any.
        checkouts: dict[int, list[tuple[int, str, str | None]]] = {}
        for job_line, line, inputs in workflow_steps(workflow, "actions/checkout"):
            if "repository" in inputs:
                continue
            prefix = inputs.get("path", ("", 0))[0].strip("/")
            expected = f"{prefix}/{NODE_MAJOR_FILE}" if prefix else NODE_MAJOR_FILE
            ref = inputs["ref"][0] if "ref" in inputs else None
            checkouts.setdefault(job_line, []).append((line, expected, ref))
        node_steps: dict[int, int] = {}
        for job_line, line, inputs in workflow_steps(workflow, "actions/setup-node"):
            steps += 1
            node_steps.setdefault(job_line, line)
            if "node-version" in inputs:
                value, at = inputs["node-version"]
                raise ContractError(
                    f"{path}:{at}: setup-node carries node-version {value!r} "
                    f"instead of reading {NODE_MAJOR_FILE}"
                )
            if "node-version-file" not in inputs:
                raise ContractError(
                    f"{path}:{line}: setup-node does not read {NODE_MAJOR_FILE} "
                    "(no node-version-file input)"
                )
            value, at = inputs["node-version-file"]
            job_checkouts = checkouts.get(job_line, [])
            if not job_checkouts:
                raise ContractError(
                    f"{path}:{line}: setup-node in a job with no actions/checkout "
                    f"of this repository, so no {NODE_MAJOR_FILE} to read"
                )
            expected = {checkout_path for _, checkout_path, _ in job_checkouts}
            if value not in expected:
                raise ContractError(
                    f"{path}:{at}: node-version-file is {value!r}, expected "
                    f"{' or '.join(repr(item) for item in sorted(expected))} "
                    "(where the job checks the repository out)"
                )
            sources = [checkout for checkout in job_checkouts if checkout[1] == value]
            earlier = [checkout for checkout in sources if checkout[0] < line]
            if not earlier:
                raise ContractError(
                    f"{path}:{line}: setup-node runs before the actions/checkout "
                    f"at line {sources[0][0]} that puts {value!r} in place"
                )
            # A job with one checkout of this repository builds that tree,
            # whatever ref it pins, so its .nvmrc is the one that tree
            # declares. Beside another checkout, a pinned ref is some other
            # revision (an older tag, say), not the tree the job builds.
            own = [
                checkout
                for checkout in earlier
                if checkout[2] is None or len(job_checkouts) == 1
            ]
            if not own:
                raise ContractError(
                    f"{path}:{at}: setup-node reads {value!r} from the "
                    f"actions/checkout at line {earlier[0][0]}, which pins ref "
                    f"{earlier[0][2]!r} beside another checkout of this "
                    "repository, so it is not the tree the job builds"
                )
        lines = workflow.splitlines()
        for job_line, number, command in workflow_run_lines(workflow):
            build = BUNDLE_BUILD.search(command)
            if not build:
                continue
            node_line = node_steps.get(job_line)
            if node_line is None or node_line > number:
                job = lines[job_line - 1].strip().rstrip(":") if job_line else "(no job)"
                raise ContractError(
                    f"{path}:{number}: job {job!r} runs {build.group(0).strip()!r} "
                    f"with no actions/setup-node step before it reading "
                    f"{NODE_MAJOR_FILE}, so the bundle builds on the runner's "
                    "default node"
                )
    if steps == 0:
        raise ContractError(
            ".github/workflows: no actions/setup-node step; retire this "
            "contract if the workflows stopped building the bundles"
        )

    docker_dir = ROOT / "packaging" / "docker"
    dockerfiles = sorted(
        candidate
        for candidate in docker_dir.rglob("*")
        if candidate.is_file()
        and (candidate.name == "Dockerfile" or candidate.name.endswith(".Dockerfile"))
    )
    if not dockerfiles:
        raise ContractError("packaging/docker: no Dockerfile found")
    for dockerfile in dockerfiles:
        path = dockerfile.relative_to(ROOT).as_posix()
        for number, line in enumerate(read(path).splitlines(), start=1):
            match = re.match(r"^\s*FROM\s+(?:--\S+\s+)*(\S+)", line, re.IGNORECASE)
            if not match:
                continue
            # The image is the last path component, so a registry prefix
            # (`docker.io/library/node`) is still node; a digest after `@`
            # pins bytes but names no major, so the tag has to.
            image = match.group(1).split("@", 1)[0]
            name, _, tag = image.rpartition("/")[2].partition(":")
            if name.lower() != "node":
                continue
            if not tag:
                raise ContractError(
                    f"{path}:{number}: FROM {match.group(1)} names no node "
                    f"tag, so not the major {major} {NODE_MAJOR_FILE} declares"
                )
            if not re.match(rf"^{major}(?:[.-]|$)", tag):
                raise ContractError(
                    f"{path}:{number}: FROM {match.group(1)} does not name "
                    f"node {major}, the major {NODE_MAJOR_FILE} declares"
                )

    for path in ("packaging/nix/chan.nix", "packaging/nix/chan-desktop.nix"):
        found = False
        for number, line in enumerate(read(path).splitlines(), start=1):
            for token in re.findall(r"\bnodejs_(\d+)\b", line):
                found = True
                if token != major:
                    raise ContractError(
                        f"{path}:{number}: nodejs_{token} does not name node "
                        f"{major}, the major {NODE_MAJOR_FILE} declares"
                    )
        if not found:
            raise ContractError(f"{path}: no nodejs_{major} attribute")


def recipe_array(recipe: str, name: str, path: str) -> list[str]:
    """The words of a recipe's top-level `NAME=(...)` array."""
    match = re.search(rf"^{name}=\(([^)]*)\)", recipe, re.MULTILINE)
    if match is None:
        raise ContractError(f"{path}: no `{name}=(...)` array")
    return shlex.split(match.group(1), comments=True)


def check_aur_bin_contract() -> None:
    """chan-desktop-bin installs the chan-desktop build and stands in for it.

    The prebuilt package ships the file tree the chan-desktop recipe built,
    so it needs that recipe's runtime set exactly. namcap reads linked
    sonames only, so a copy that dropped systemd or xdg-utils would still
    pass its build. It must also provide and conflict with both packages
    that own those paths, and declare only the architecture its release
    asset is built for.
    """
    check_aur_bin_recipe(
        AUR_BIN_RECIPE, read(AUR_BIN_RECIPE), AUR_BIN_SOURCE, read(AUR_BIN_SOURCE)
    )


def check_aur_bin_recipe(path: str, recipe: str, source_path: str, source: str) -> None:
    """The chan-desktop-bin contract for one prebuilt and one source recipe."""
    depends = recipe_array(recipe, "depends", path)
    expected = recipe_array(source, "depends", source_path)
    missing = sorted(set(expected) - set(depends))
    extra = sorted(set(depends) - set(expected))
    if missing or extra:
        raise ContractError(
            f"{path}: depends differs from {source_path}: "
            f"missing {', '.join(missing) or 'none'}, extra {', '.join(extra) or 'none'}"
        )
    for name, needles in (
        ("provides", ("chan=$pkgver", "chan-desktop=$pkgver")),
        ("conflicts", ("chan", "chan-desktop")),
    ):
        words = recipe_array(recipe, name, path)
        for needle in needles:
            if needle not in words:
                raise ContractError(f"{path}: {name} lacks {needle!r}")
    arch = recipe_array(recipe, "arch", path)
    if arch != ["x86_64"]:
        raise ContractError(
            f"{path}: arch must be ('x86_64'), the one architecture "
            f"desktop-bin-asset.sh names, got {arch}"
        )


def check_aur_bin_recipe_files(path: str, source_path: str) -> int:
    """Run the chan-desktop-bin contract alone over PATH and SOURCE_PATH.

    The entry point of scripts/test-check-build-matrix.py, like
    check_aur_recipe_files.
    """
    try:
        texts = []
        for name in (path, source_path):
            try:
                texts.append(Path(name).read_text(encoding="utf-8"))
            except (OSError, UnicodeDecodeError) as error:
                raise ContractError(f"{name}: cannot read: {error}") from error
        check_aur_bin_recipe(path, texts[0], source_path, texts[1])
    except ContractError as error:
        print(f"build-matrix contract: FAIL: {error}", file=sys.stderr)
        return 1
    print("build-matrix contract: PASS")
    return 0


def check_aur_recipe_files(paths: list[str]) -> int:
    """Run the AUR check() selection contract alone over PATHS.

    The entry point of scripts/test-check-build-matrix.py, which proves the
    contract against throwaway recipes; build-matrix-check itself runs it
    over AUR_RECIPES with every other contract.
    """
    failed = False
    for path in paths:
        try:
            try:
                recipe = Path(path).read_text(encoding="utf-8")
            except (OSError, UnicodeDecodeError) as error:
                raise ContractError(f"{path}: cannot read: {error}") from error
            check_aur_recipe(path, recipe)
        except ContractError as error:
            print(f"build-matrix contract: FAIL: {error}", file=sys.stderr)
            failed = True
    if failed:
        return 1
    print("build-matrix contract: PASS")
    return 0


def _read_from(root: Path, relative: str) -> str:
    try:
        return (root / relative).read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        reason = error.strerror if isinstance(error, OSError) else str(error)
        raise ContractError(f"{relative}: cannot read: {reason}") from error


def _locked_tauri_versions(cargo_lock: str) -> list[tuple[int, str]]:
    """Every (line, version) of `name = "tauri"` in a Cargo.lock text."""
    found: list[tuple[int, str]] = []
    in_package = False
    pkg_name: str | None = None
    pkg_version: tuple[int, str] | None = None

    def flush() -> None:
        if in_package and pkg_name == "tauri":
            if pkg_version is None:
                raise ContractError("Cargo.lock: tauri package block has no version")
            found.append(pkg_version)

    for index, raw in enumerate(cargo_lock.splitlines(), start=1):
        stripped = raw.strip()
        if stripped == "[[package]]":
            flush()
            in_package = True
            pkg_name = None
            pkg_version = None
            continue
        if stripped.startswith("[") and stripped.endswith("]"):
            flush()
            in_package = False
            continue
        if not in_package:
            continue
        name_match = re.match(r'^name\s*=\s*"([^"]*)"\s*$', stripped)
        if name_match:
            pkg_name = name_match.group(1)
            continue
        ver_match = re.match(r'^version\s*=\s*"([^"]*)"\s*$', stripped)
        if ver_match:
            pkg_version = (index, ver_match.group(1))
    flush()
    return found


def check_tauri_cli_pin_tree(root: Path) -> None:
    """Hold desktop/Makefile's TAURI_CLI_VERSION, workflow installs, and Cargo.lock's tauri in step."""
    desktop_makefile = _read_from(root, "desktop/Makefile")
    assignments: list[tuple[int, str]] = []
    for line_no, raw in enumerate(desktop_makefile.splitlines(), start=1):
        match = re.match(
            r"^\s*(?:(?:override|export|unexport|private)\s+)*TAURI_CLI_VERSION\s*"
            r"(?:\?=|:::=|::=|:=|\+=|!=|=)\s*(.*?)\s*(?:#.*)?$",
            raw,
        )
        if match:
            assignments.append((line_no, match.group(1).strip()))
    if not assignments:
        raise ContractError("desktop/Makefile: missing TAURI_CLI_VERSION assignment")
    if len(assignments) > 1:
        raise ContractError(
            f"desktop/Makefile:{assignments[1][0]}: duplicate TAURI_CLI_VERSION assignment"
        )
    pin_line, pin = assignments[0]
    pin_match = re.fullmatch(r"([0-9]+)\.([0-9]+)\.([0-9]+)", pin)
    if not pin_match:
        raise ContractError(
            f"desktop/Makefile:{pin_line}: TAURI_CLI_VERSION must be an exact X.Y.Z, found {pin!r}"
        )
    pin_mm = (pin_match.group(1), pin_match.group(2))

    cargo_lock = _read_from(root, "Cargo.lock")
    locked = _locked_tauri_versions(cargo_lock)
    if not locked:
        raise ContractError("Cargo.lock: missing locked tauri package")
    if len(locked) > 1:
        raise ContractError(f"Cargo.lock:{locked[1][0]}: multiple locked tauri packages")
    lock_line, runtime_version = locked[0]
    runtime_match = re.match(r"^([0-9]+)\.([0-9]+)\.[0-9]+", runtime_version)
    if not runtime_match:
        raise ContractError(
            f"Cargo.lock:{lock_line}: malformed locked tauri version {runtime_version!r}"
        )
    runtime_mm = (runtime_match.group(1), runtime_match.group(2))
    if pin_mm != runtime_mm:
        raise ContractError(
            f"Cargo.lock:{lock_line}: locked tauri {runtime_version} ({runtime_mm[0]}.{runtime_mm[1]}) "
            f"differs from desktop/Makefile:{pin_line} TAURI_CLI_VERSION {pin} ({pin_mm[0]}.{pin_mm[1]})"
        )

    workflows_dir = root / ".github" / "workflows"
    workflows = sorted(workflows_dir.glob("*.yml")) + sorted(workflows_dir.glob("*.yaml"))
    tauri_steps = 0
    expected_tool = f"tauri-cli@{pin}"
    for workflow_path in workflows:
        rel = workflow_path.relative_to(root).as_posix()
        workflow = _read_from(root, rel)
        for subaction in (
            "taiki-e/install-action/tauri-cli",
            "taiki-e/install-action/cargo-tauri",
        ):
            for _job_line, step_line, _inputs in workflow_steps(workflow, subaction):
                raise ContractError(
                    f"{rel}:{step_line}: {subaction} floats; "
                    f"use taiki-e/install-action with tool: {expected_tool}"
                )
        for _job_line, run_line, command in workflow_run_lines(workflow):
            installer = re.search(
                r"\bcargo\s+(install|binstall)\b[^;&|#\n]*\b(?:tauri-cli|cargo-tauri)\b",
                command,
            )
            if installer:
                raise ContractError(
                    f"{rel}:{run_line}: cargo {installer.group(1)} tauri-cli "
                    "bypasses the pinned install-action"
                )
        for _job_line, step_line, inputs in workflow_steps(workflow, "taiki-e/install-action"):
            if "with" in inputs and re.search(r"\btool\s*:", inputs["with"][0]):
                raise ContractError(
                    f"{rel}:{inputs['with'][1]}: install-action tool must be a scalar value"
                )
            if "tool" not in inputs:
                continue
            raw_tool, tool_line = inputs["tool"]
            if not raw_tool or re.fullmatch(r"[|>][-+]?", raw_tool):
                raise ContractError(
                    f"{rel}:{tool_line}: install-action tool must be a scalar value"
                )
            for item in (part for part in re.split(r"[,\s]+", raw_tool.strip()) if part):
                if (
                    item == "tauri-cli"
                    or item.startswith("tauri-cli@")
                    or item == "cargo-tauri"
                    or item.startswith("cargo-tauri@")
                ):
                    tauri_steps += 1
                    if item != expected_tool:
                        raise ContractError(
                            f"{rel}:{tool_line}: install-action tool {item!r} must be "
                            f"{expected_tool!r} (desktop/Makefile:{pin_line})"
                        )
    if tauri_steps == 0:
        raise ContractError(
            ".github/workflows: found no taiki-e/install-action steps installing tauri-cli"
        )


def check_tauri_cli_pin_contract() -> None:
    check_tauri_cli_pin_tree(ROOT)


def check_tauri_cli_pin_root(root: Path) -> int:
    try:
        check_tauri_cli_pin_tree(root)
    except ContractError as error:
        print(f"build-matrix contract: FAIL: {error}", file=sys.stderr)
        return 1
    print("build-matrix contract: PASS")
    return 0


def main(argv: list[str]) -> int:
    if argv[1:2] == ["aur-recipe"]:
        return check_aur_recipe_files(argv[2:])
    if argv[1:2] == ["aur-bin-recipe"] and len(argv) == 4:
        return check_aur_bin_recipe_files(argv[2], argv[3])
    if argv[1:2] == ["tauri-cli-pin"] and len(argv) == 3:
        return check_tauri_cli_pin_root(Path(argv[2]))
    if argv[1:2] == ["appimage-workflow"] and len(argv) == 3:
        return check_appimage_workflow_root(Path(argv[2]))
    if argv[1:2] == ["release-build-id"] and len(argv) == 3:
        return check_release_build_id_root(Path(argv[2]))
    if argv[1:2] == ["aur-downstream"] and len(argv) == 3:
        return check_aur_downstream_root(Path(argv[2]))
    # Each contract runs even when an earlier one fails, so one broken
    # contract, or an interpreter too old for the gateway one, does not hide
    # the verdict of the rest.
    failed = False
    for check in (
        check_make_contract,
        check_desktop_contract,
        check_appimage_workflow_contract,
        check_release_build_id_contract,
        check_appimage_tools_contract,
        check_name_contract,
        check_workflow_contract,
        check_gateway_trigger_contract,
        check_docker_contract,
        check_nix_contract,
        check_aur_check_selection_contract,
        check_aur_bin_contract,
        check_node_major_contract,
        check_tauri_cli_pin_contract,
    ):
        try:
            check()
        except (ContractError, KeyError, OSError, json.JSONDecodeError) as error:
            print(f"build-matrix contract: FAIL: {error}", file=sys.stderr)
            failed = True
    if failed:
        return 1

    print("build-matrix contract: PASS")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
