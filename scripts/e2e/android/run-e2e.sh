#!/usr/bin/env bash
# Unified 4-tier E2E test runner for chan-android.
#
# Modes:
#   --all         Run all 4 tiers (default; exits 0 only when 100% pass)
#   --tier N      Run only tier N (1, 2, 3, or 4; tier 4 exits 2 until emulator smoke lands)
#   --self-test   Run baseline-safe harness & infrastructure gates (exits 0 on baseline)
#   --probe-red   Verify every detector fires exit 1 (or exit 2 for prereq) on injected faults
#
# Options:
#   --repo PATH   Target repo root for Android static contracts (default: this repo or CHAN_ANDROID_E2E_REPO)
#
# Exit codes (mirrors scripts/e2e/ios/run-e2e.sh; precedence: 2 outranks 1):
#   0  selected checks passed (or all red probes detected failures in --probe-red)
#   1  one or more test assertions failed (when prereq=0)
#   2  missing prerequisite or infrastructure setup failure (check fail= in summary when prereq>0)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../../.." && pwd)"
IOS_E2E_DIR="$REPO/scripts/e2e/ios"
MATRIX_SCRIPT="${CHAN_ANDROID_E2E_MATRIX_SCRIPT:-$SCRIPT_DIR/android-contract-matrix.mjs}"
SHA="$(git -C "$REPO" rev-parse --short HEAD 2>/dev/null || echo unknown)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target}"

EXPECTED_FAULT_COUNT=54
EXPECTED_MATRIX_TIER1=19
EXPECTED_MATRIX_TIER2=23
EXPECTED_MATRIX_TIER3=5
EXPECTED_MATRIX_ALL=$((EXPECTED_MATRIX_TIER1 + EXPECTED_MATRIX_TIER2 + EXPECTED_MATRIX_TIER3))

MODE="all"
TIER=""
TARGET_REPO="${CHAN_ANDROID_E2E_REPO:-$REPO}"
EXPLICIT_REPO=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --all) MODE="all"; shift ;;
        --tier)
            MODE="tier"
            TIER="${2:?--tier requires 1, 2, 3, or 4}"
            case "$TIER" in
                1|2|3|4) ;;
                *) echo "run-e2e: invalid tier '$TIER' (expected 1|2|3|4)" >&2; exit 2 ;;
            esac
            shift 2
            ;;
        --self-test) MODE="self-test"; shift ;;
        --probe-red) MODE="probe-red"; shift ;;
        --repo)
            TARGET_REPO="${2:?--repo requires a path}"
            EXPLICIT_REPO=1
            shift 2
            ;;
        -h|--help)
            echo "usage: run-e2e.sh [--all | --tier 1|2|3|4 | --self-test | --probe-red] [--repo PATH]" >&2
            echo "exit codes: 0=PASS, 1=FAIL, 2=PREREQ (2 outranks 1; inspect fail= in summary when prereq>0)" >&2
            exit 0
            ;;
        *)
            echo "run-e2e: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

for cmd in cargo node; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "verdict prereq $cmd 2 PREREQ missing command $cmd"
        exit 2
    fi
done

FAIL_COUNT=0
PREREQ_COUNT=0
PASS_COUNT=0

mkdir -p "$TARGET_DIR/e2e-android"
RUN_DIR="$(mktemp -d "$TARGET_DIR/e2e-android/run.XXXXXX")"

trap 'if [ "$FAIL_COUNT" -eq 0 ] && [ "$PREREQ_COUNT" -eq 0 ]; then rm -rf "${RUN_DIR:?}"; fi' EXIT

run_cmd_verdict() {
    local tier="$1"
    local name="$2"
    shift 2
    local cmd_name="${1:-}"
    local log_file
    log_file="$(mktemp "$RUN_DIR/${name}.log.XXXXXX")"
    local rc=0
    "$@" >"$log_file" 2>&1 || rc="$?"
    if [ "$rc" -eq 0 ]; then
        PASS_COUNT=$((PASS_COUNT + 1))
        echo "verdict $tier $name 0 PASS ($SHA)"
        rm -f "$log_file"
    elif [ "$cmd_name" != "make" ] && [ "$rc" -eq 2 ]; then
        PREREQ_COUNT=$((PREREQ_COUNT + 1))
        echo "verdict $tier $name 2 PREREQ see $log_file"
    elif [ "$rc" -eq 127 ]; then
        PREREQ_COUNT=$((PREREQ_COUNT + 1))
        echo "verdict $tier $name 2 PREREQ see $log_file"
    else
        FAIL_COUNT=$((FAIL_COUNT + 1))
        echo "verdict $tier $name 1 FAIL see $log_file"
        sed -n '1,40p' "$log_file" >&2 || true
    fi
}

run_stream_verdicts() {
    local expected_count="$1"
    shift
    local log_file
    log_file="$(mktemp "$RUN_DIR/stream.log.XXXXXX")"
    local rc=0
    "$@" >"$log_file" 2>&1 || rc="$?"
    cat "$log_file"
    local p f pr
    p="$(grep -Ec '^verdict [^ ]+ [^ ]+ 0 PASS ' "$log_file" || true)"
    f="$(grep -Ec '^verdict [^ ]+ [^ ]+ 1 FAIL ' "$log_file" || true)"
    pr="$(grep -Ec '^verdict [^ ]+ [^ ]+ 2 PREREQ ' "$log_file" || true)"
    PASS_COUNT=$((PASS_COUNT + p))
    FAIL_COUNT=$((FAIL_COUNT + f))
    PREREQ_COUNT=$((PREREQ_COUNT + pr))
    local count_ok=1
    if [ "$rc" -eq 2 ]; then
        if [ "$pr" -eq 0 ]; then
            PREREQ_COUNT=$((PREREQ_COUNT + 1))
            echo "verdict stream stream-prereq 2 PREREQ command exited rc=2 without verdict (see $log_file)"
        fi
    elif [ "$rc" -ne 0 ]; then
        if [ "$f" -eq 0 ]; then
            FAIL_COUNT=$((FAIL_COUNT + 1))
            echo "verdict stream stream-crash 1 FAIL command exited rc=$rc without FAIL verdict (see $log_file)"
        fi
    elif [ "$((p + f + pr))" -eq 0 ]; then
        count_ok=0
        FAIL_COUNT=$((FAIL_COUNT + 1))
        echo "verdict stream stream-empty 1 FAIL command exited rc=0 with zero verdicts (see $log_file)"
    fi
    if [ "$expected_count" -gt 0 ] && [ "$pr" -eq 0 ] && [ "$rc" -ne 2 ] && [ "$((p + f))" -ne "$expected_count" ]; then
        count_ok=0
        FAIL_COUNT=$((FAIL_COUNT + 1))
        echo "verdict stream stream-count 1 FAIL expected $expected_count verdicts, got $((p + f)) (see $log_file)"
    fi
    if [ "$rc" -eq 0 ] && [ "$count_ok" -eq 1 ] && [ "$((p + f + pr))" -gt 0 ]; then
        rm -f "$log_file"
    fi
}

run_vitest_android() {
    local target_tier="$1"
    local expected_count="${2:-5}"
    local vitest_bin="${CHAN_E2E_VITEST_BIN:-$REPO/web/node_modules/.bin/vitest}"
    if [ ! -x "$vitest_bin" ]; then
        PREREQ_COUNT=$((PREREQ_COUNT + 1))
        echo "verdict $target_tier a5-vitest-${target_tier} 2 PREREQ $vitest_bin missing; run make web-launcher"
        return 2
    fi

    local json_file="$RUN_DIR/vitest-${target_tier}.json"
    local log_file="$RUN_DIR/vitest-${target_tier}.log"
    local verdict_file="$RUN_DIR/vitest-${target_tier}.verdicts"
    local rc=0
    (cd "$REPO/web" && "$vitest_bin" run --config ../scripts/e2e/android/vitest.android.config.mjs -t "^${target_tier} " --reporter=json --outputFile="$json_file") >"$log_file" 2>&1 || rc="$?"

    local parse_rc=0
    node -e '
const fs = require("node:fs");
const [tier, expectedStr, jsonPath, rcStr, sha, logPath] = process.argv.slice(1);
const expected = Number(expectedStr);
if (!Number.isInteger(expected) || expected <= 0) {
    console.log(`verdict ${tier} a5-vitest-runner-${tier} 1 FAIL invalid expected count ${expectedStr} (${sha})`);
    process.exit(1);
}
const rc = Number(rcStr);
const cleanLine = (s) => String(s || "").replace(/\s+/g, " ").trim().slice(0, 180);

if ((rc !== 0 && rc !== 1) || !fs.existsSync(jsonPath)) {
    console.log(`verdict ${tier} a5-vitest-runner-${tier} 1 FAIL vitest exited rc=${rc} without JSON report (see ${logPath})`);
    process.exit(1);
}

let data;
try {
    data = JSON.parse(fs.readFileSync(jsonPath, "utf8"));
} catch (err) {
    console.log(`verdict ${tier} a5-vitest-runner-${tier} 1 FAIL unparseable vitest JSON: ${cleanLine(err.message)} (${sha})`);
    process.exit(1);
}

const results = Array.isArray(data.testResults) ? data.testResults : [];
const suiteCrash = results.some((tr) => tr.status === "failed" && (tr.assertionResults || []).every((a) => a.status !== "failed"));
if (suiteCrash) {
    console.log(`verdict ${tier} a5-vitest-runner-${tier} 1 FAIL vitest suite failed outside test assertions (see ${logPath})`);
    process.exit(1);
}

const matched = results
    .flatMap((tr) => Array.isArray(tr.assertionResults) ? tr.assertionResults : [])
    .filter((a) => Array.isArray(a.ancestorTitles) && a.ancestorTitles[0] === tier);

if (matched.length !== expected) {
    console.log(`verdict ${tier} a5-vitest-count-${tier} 1 FAIL expected ${expected} tests in ${tier}, got ${matched.length} (${sha})`);
    process.exit(1);
}

let anyFail = false;
for (const a of matched) {
    if (a.status === "passed") {
        console.log(`verdict ${tier} ${a.title} 0 PASS (${sha})`);
    } else {
        anyFail = true;
        const msg = Array.isArray(a.failureMessages) && a.failureMessages.length > 0
            ? cleanLine(a.failureMessages[0])
            : `status=${a.status}`;
        console.log(`verdict ${tier} ${a.title} 1 FAIL ${msg} (${sha})`);
    }
}
process.exit(anyFail ? 1 : 0);
' "$target_tier" "$expected_count" "$json_file" "$rc" "$SHA" "$log_file" >"$verdict_file" || parse_rc="$?"

    cat "$verdict_file"
    local vp vf
    vp="$(grep -Ec '^verdict [^ ]+ [^ ]+ 0 PASS ' "$verdict_file" || true)"
    vf="$(grep -Ec '^verdict [^ ]+ [^ ]+ 1 FAIL ' "$verdict_file" || true)"
    PASS_COUNT=$((PASS_COUNT + vp))
    FAIL_COUNT=$((FAIL_COUNT + vf))
    if [ "$parse_rc" -ne 0 ] && [ "$vf" -eq 0 ]; then
        FAIL_COUNT=$((FAIL_COUNT + 1))
        echo "verdict $target_tier a5-vitest-parser-${target_tier} 1 FAIL vitest parser exited rc=$parse_rc without FAIL verdict (see $log_file)"
    fi
    if [ "$parse_rc" -eq 0 ]; then
        rm -f "$log_file" "$json_file" "$verdict_file"
    fi
    return "$parse_rc"
}

run_make_verdict() {
    local tier="$1"
    local name="$2"
    shift 2
    if ! command -v make >/dev/null 2>&1; then
        PREREQ_COUNT=$((PREREQ_COUNT + 1))
        echo "verdict $tier $name 2 PREREQ missing command make"
        return 0
    fi
    run_cmd_verdict "$tier" "$name" make -C "$REPO" "$@"
}

run_android_rust_hooks_if_present() {
    local tier="$1"
    local resolved_target
    resolved_target="$(cd "$TARGET_REPO" 2>/dev/null && pwd || printf '%s' "$TARGET_REPO")"
    # External --repo / CHAN_ANDROID_E2E_REPO targets are strictly read-only for static contracts.
    if [ "$resolved_target" != "$REPO" ]; then
        return 0
    fi
    if [ -f "$REPO/Cargo.toml" ] \
        && grep -Eq '"mobile/android"' "$REPO/Cargo.toml" \
        && [ -f "$REPO/mobile/android/tests/android_e2e_harness.rs" ]; then
        run_cmd_verdict "$tier" rust-android-e2e-harness \
            bash -c 'cd "$1" && shift && exec env CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" cargo "$@"' _ \
            "$REPO" test --manifest-path "$REPO/Cargo.toml" -p chan-android --test android_e2e_harness
    fi
    if [ -f "$REPO/Makefile" ]; then
        if grep -Eq '^android-lint:' "$REPO/Makefile"; then
            run_cmd_verdict "$tier" a9-android-lint-clippy make -C "$REPO" android-lint
        fi
        if grep -Eq '^android-test:' "$REPO/Makefile"; then
            run_cmd_verdict "$tier" a9-android-unit-suite make -C "$REPO" android-test
        fi
    fi
}

run_self_test() {
    echo "=== Android E2E Self-Test Mode ($SHA) ==="
    run_make_verdict self-test e2e-check e2e-check
    run_make_verdict self-test shell-check shell-check
    run_cmd_verdict self-test node-unit-tests node --test "$SCRIPT_DIR"/*.test.mjs
    if ! run_vitest_android tier1 5; then :; fi
    if ! run_vitest_android tier2 5; then :; fi
    if ! run_vitest_android tier3 2; then :; fi

    local fixture_dir="$RUN_DIR/fixture-baseline"
    node "$MATRIX_SCRIPT" --write-fixture "$fixture_dir"
    run_stream_verdicts "$EXPECTED_MATRIX_ALL" node "$MATRIX_SCRIPT" --repo "$fixture_dir" --tier all

    if [ "$EXPLICIT_REPO" -eq 1 ] || [ -d "$TARGET_REPO/mobile/android" ]; then
        run_stream_verdicts "$EXPECTED_MATRIX_ALL" node "$MATRIX_SCRIPT" --repo "$TARGET_REPO" --tier all
    fi

    run_android_rust_hooks_if_present self-test
    run_stream_verdicts 1 "$SCRIPT_DIR/run-wireguard-mock-e2e.sh"
}

expect_red_match() {
    local name="$1"
    local expected_pattern="$2"
    shift 2
    local rc=0
    local log_file
    log_file="$(mktemp "$RUN_DIR/probe-${name}.log.XXXXXX")"
    "$@" >"$log_file" 2>&1 || rc="$?"
    if [ "$rc" -eq 1 ] && grep -Eq "$expected_pattern" "$log_file"; then
        PASS_COUNT=$((PASS_COUNT + 1))
        echo "verdict probe-red $name 0 PASS detector exited rc=1 with expected failure signature"
        rm -f "$log_file"
        return 0
    fi
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "verdict probe-red $name 1 FAIL expected rc=1 matching /$expected_pattern/, got rc=$rc (see $log_file)" >&2
    return 0
}

expect_prereq() {
    local name="$1"
    shift
    local rc=0
    local log_file
    log_file="$(mktemp "$RUN_DIR/probe-${name}.log.XXXXXX")"
    "$@" >"$log_file" 2>&1 || rc="$?"
    if [ "$rc" -eq 2 ]; then
        PASS_COUNT=$((PASS_COUNT + 1))
        echo "verdict probe-red $name 0 PASS detector exited rc=2 as required"
        rm -f "$log_file"
        return 0
    fi
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "verdict probe-red $name 1 FAIL expected rc=2, got rc=$rc (see $log_file)" >&2
    return 0
}

run_probe_red() {
    echo "=== Android E2E Probe-Red Mode ($SHA) ==="
    local nested_target="$RUN_DIR/nested-target"
    local base_fixture="$RUN_DIR/fixture-base"
    node "$MATRIX_SCRIPT" --write-fixture "$base_fixture"
    run_cmd_verdict probe-red baseline-fixture-passes \
        node "$MATRIX_SCRIPT" --repo "$base_fixture" --tier all

    local fault_list_raw=""
    local list_rc=0
    fault_list_raw="$(node "$MATRIX_SCRIPT" --list-faults 2>&1)" || list_rc="$?"
    local -a faults=()
    if [ "$list_rc" -eq 0 ]; then
        mapfile -t faults < <(printf '%s\n' "$fault_list_raw" | sed '/^[[:space:]]*$/d')
    fi
    if [ "$list_rc" -ne 0 ] || [ "${#faults[@]}" -ne "$EXPECTED_FAULT_COUNT" ]; then
        FAIL_COUNT=$((FAIL_COUNT + 1))
        echo "verdict probe-red probe-fault-list 1 FAIL --list-faults rc=$list_rc count=${#faults[@]} (expected $EXPECTED_FAULT_COUNT)" >&2
        return 0
    fi

    expect_red_match probe-wireguard-live '^verdict tier2 wg-live-probe-red 1 FAIL ' \
        "$SCRIPT_DIR/run-wireguard-mock-e2e.sh" --probe-red
    expect_red_match probe-wireguard-ledger '^verdict tier2 wg-live-ledger-probe-red 1 FAIL ' \
        "$SCRIPT_DIR/run-wireguard-mock-e2e.sh" --probe-red-ledger
    expect_red_match probe-contract-matrix-tier1 '^verdict tier1 a1-tauri-version-matches-ios 1 FAIL ' \
        node "$MATRIX_SCRIPT" --repo "$base_fixture" --tier 1 --probe-red
    expect_red_match probe-contract-matrix-tier2 '^verdict tier2 a2-neg-pkce-mismatch-410 1 FAIL ' \
        node "$MATRIX_SCRIPT" --repo "$base_fixture" --tier 2 --probe-red
    expect_red_match probe-contract-matrix-tier3 '^verdict tier3 t3-a1-a2-min-sdk28-network-security-and-wg-enroll 1 FAIL ' \
        node "$MATRIX_SCRIPT" --repo "$base_fixture" --tier 3 --probe-red

    local fault
    for fault in "${faults[@]}"; do
        local fault_dir="$RUN_DIR/fault-${fault}"
        node "$MATRIX_SCRIPT" --write-fixture "$fault_dir" --fault "$fault"
        expect_red_match "probe-fault-${fault}" '^verdict tier1 [^ ]+ 1 FAIL ' \
            node "$MATRIX_SCRIPT" --repo "$fault_dir" --tier 1
    done

    expect_red_match probe-oracle-missing-w 'missing window id|w param|windowId' \
        node "$IOS_E2E_DIR/ios-wireguard-oracle.mjs" window-url \
        "http://alice--0123456789ab.p1.localtest.me:8080/api/ws/index.html?h=0123456789abcdef0123456789abcdef" \
        '{"windowId":"w-1","kind":"workspace"}'
    expect_red_match probe-oracle-leaked-client-name 'client_name must be omitted' \
        node "$IOS_E2E_DIR/ios-wireguard-oracle.mjs" window-url \
        "http://alice--0123456789ab.p1.localtest.me:8080/api/notes/index.html?w=w-1&h=0123456789abcdef0123456789abcdef&client_name=attacker" \
        '{"windowId":"w-1","kind":"workspace"}'
    expect_red_match probe-oracle-bad-peer 'expected /probe to reach p2' \
        node -e "
        import('$IOS_E2E_DIR/ios-wireguard-oracle.mjs').then(({ verifyPeerRouting }) => {
            verifyPeerRouting({ p1: [], p2: [] }, { p1: [], p2: [] }, 'p2', '/probe');
        });
    "
    expect_red_match probe-oracle-stopped-view 'stopped gateway view' \
        node -e "
        import('$IOS_E2E_DIR/ios-wireguard-oracle.mjs').then(({ verifyStoppedTunnelView }) => {
            verifyStoppedTunnelView({ wireguard_status: 'connecting' }, 'p1');
        });
    "

    local fake_vitest="$RUN_DIR/fake-vitest-fail.sh"
    cat >"$fake_vitest" <<'EOF'
#!/usr/bin/env bash
out=""
for arg in "$@"; do
    case "$arg" in
        --outputFile=*) out="${arg#--outputFile=}" ;;
    esac
done
if [ -n "$out" ]; then
    printf '{"testResults":[{"status":"failed","assertionResults":[{"ancestorTitles":["tier1"],"title":"a5-1","status":"passed"},{"ancestorTitles":["tier1"],"title":"a5-2","status":"passed"},{"ancestorTitles":["tier1"],"title":"a5-3","status":"passed"},{"ancestorTitles":["tier1"],"title":"a5-4","status":"passed"},{"ancestorTitles":["tier1"],"title":"injected-vitest-fail","status":"failed","failureMessages":["injected assertion failure"]}]}]}\n' >"$out"
fi
exit 1
EOF
    chmod +x "$fake_vitest"
    expect_red_match probe-vitest-fail-propagates '^verdict tier1 injected-vitest-fail 1 FAIL ' \
        env CARGO_TARGET_DIR="$nested_target" CHAN_E2E_VITEST_BIN="$fake_vitest" "$SCRIPT_DIR/run-e2e.sh" --tier 1 --repo "$base_fixture"

    local empty_repo="$RUN_DIR/empty-repo"
    mkdir -p "$empty_repo"
    expect_prereq probe-missing-android-project \
        node "$MATRIX_SCRIPT" --repo "$empty_repo" --tier 1
    expect_prereq probe-vitest-missing-prereq \
        env CARGO_TARGET_DIR="$nested_target" CHAN_E2E_VITEST_BIN=/nonexistent/vitest "$SCRIPT_DIR/run-e2e.sh" --tier 1 --repo "$base_fixture"
    expect_prereq probe-tier4-prereq \
        env CARGO_TARGET_DIR="$nested_target" "$SCRIPT_DIR/run-e2e.sh" --tier 4
    expect_prereq probe-invalid-tier-prereq \
        env CARGO_TARGET_DIR="$nested_target" "$SCRIPT_DIR/run-e2e.sh" --tier 9

    local bad_verdicts="$RUN_DIR/emu-bad-verdicts.txt"
    local core_only_verdicts="$RUN_DIR/emu-core-only-verdicts.txt"
    local bad_ledger="$RUN_DIR/emu-bad-ledger.json"
    local bad_pty="$RUN_DIR/emu-bad-pty.jsonl"
    printf 'verdict tier4 emu-boot-sandbox-proxy 0 PASS ok\n' >"$bad_verdicts"
    node -e '
const fs = require("node:fs");
const [outPath, oraclePath] = process.argv.slice(1);
import(oraclePath).then(({ REQUIRED_EMU_VERDICTS }) => {
    fs.writeFileSync(outPath, REQUIRED_EMU_VERDICTS.map((v) => `verdict tier4 ${v} 0 PASS ok`).join("\n") + "\n");
});
' "$core_only_verdicts" "$SCRIPT_DIR/emulator-smoke-oracle.mjs"
    printf '{"authorizeCalls":[],"redeemCalls":[],"entryCalls":[],"navigations":[],"tenantDirectHits":1}\n' >"$bad_ledger"
    printf '{"case":"GboardTap","hex":"6720"}\n{"case":"O2","hex":"12723125"}\n' >"$bad_pty"
    expect_red_match probe-emu-oracle-missing-verdicts 'missing required Emulator PASS verdict' \
        node "$SCRIPT_DIR/emulator-smoke-oracle.mjs" check-verdicts "$bad_verdicts"
    expect_red_match probe-emu-oracle-missing-red-verdicts 'missing required Emulator PASS verdict.*emu-red-tampered-oauth-state' \
        node "$SCRIPT_DIR/emulator-smoke-oracle.mjs" check-verdicts --live-red-probes "$core_only_verdicts"
    expect_red_match probe-emu-oracle-bad-ledger 'authorizeCalls|direct non-WireGuard' \
        node "$SCRIPT_DIR/emulator-smoke-oracle.mjs" check-ledger "$bad_ledger"
    expect_red_match probe-emu-oracle-leaked-pty 'IME case O2 PTY byte mismatch' \
        node "$SCRIPT_DIR/emulator-smoke-oracle.mjs" check-pty "$bad_pty"
}

run_tier1() {
    echo "=== Tier 1: Isolated Android Feature & Contract Happy Paths ($SHA) ==="
    run_android_rust_hooks_if_present tier1
    run_cmd_verdict tier1 node-harness-tests node --test "$SCRIPT_DIR"/*.test.mjs
    if ! run_vitest_android tier1 5; then :; fi
    run_stream_verdicts "$EXPECTED_MATRIX_TIER1" node "$MATRIX_SCRIPT" --repo "$TARGET_REPO" --tier 1
}

run_tier2() {
    echo "=== Tier 2: Boundary, Negative, and Live Loopback WireGuard ($SHA) ==="
    local nested_target="$RUN_DIR/nested-target"
    if ! run_vitest_android tier2 5; then :; fi
    run_stream_verdicts 1 "$SCRIPT_DIR/run-wireguard-mock-e2e.sh"
    run_stream_verdicts "$EXPECTED_MATRIX_TIER2" node "$MATRIX_SCRIPT" --repo "$TARGET_REPO" --tier 2
    run_cmd_verdict tier2 a9-neg-probe-red-wg-live bash -c "rc=0; out=\"\$('$SCRIPT_DIR/run-wireguard-mock-e2e.sh' --probe-red 2>&1)\" || rc=\$?; [ \"\$rc\" -eq 1 ] && printf '%s\n' \"\$out\" | grep -Eq '^verdict tier2 wg-live-probe-red 1 FAIL '"
    run_cmd_verdict tier2 a9-neg-probe-red-oracle bash -c "rc=0; node '$IOS_E2E_DIR/ios-wireguard-oracle.mjs' window-url 'http://x.localtest.me/api/n/index.html?h=0123456789abcdef0123456789abcdef' '{\"windowId\":\"w-1\",\"kind\":\"workspace\"}' >/dev/null 2>&1 || rc=\$?; [ \"\$rc\" -eq 1 ]"
    run_cmd_verdict tier2 a9-neg-tier4-prereq-never-aliases-pass bash -c "rc=0; CARGO_TARGET_DIR='$nested_target' '$SCRIPT_DIR/run-e2e.sh' --tier 4 >/dev/null 2>&1 || rc=\$?; [ \"\$rc\" -eq 2 ]"
    run_cmd_verdict tier2 a9-neg-invalid-tier-exits-2 bash -c "rc=0; CARGO_TARGET_DIR='$nested_target' '$SCRIPT_DIR/run-e2e.sh' --tier 9 >/dev/null 2>&1 || rc=\$?; [ \"\$rc\" -eq 2 ]"
    run_cmd_verdict tier2 a9-neg-oracle-rejects-leaked-client-name bash -c "rc=0; node '$IOS_E2E_DIR/ios-wireguard-oracle.mjs' window-url 'http://alice--0123456789ab.p1.localtest.me:8080/api/notes/index.html?w=w-1&h=0123456789abcdef0123456789abcdef&client_name=attacker' '{\"windowId\":\"w-1\",\"kind\":\"workspace\"}' >/dev/null 2>&1 || rc=\$?; [ \"\$rc\" -eq 1 ]"
}

run_tier3() {
    echo "=== Tier 3: Pairwise Cross-Feature Matrix ($SHA) ==="
    if ! run_vitest_android tier3 2; then :; fi
    run_stream_verdicts "$EXPECTED_MATRIX_TIER3" node "$MATRIX_SCRIPT" --repo "$TARGET_REPO" --tier 3
}

run_tier4() {
    echo "=== Tier 4: Live Android Emulator Smoke ($SHA) ==="
    if [ "${CHAN_ANDROID_E2E_LIVE_EMULATOR:-0}" != "1" ]; then
        PREREQ_COUNT=$((PREREQ_COUNT + 1))
        echo "verdict tier4 android-emulator-smoke 2 PREREQ set CHAN_ANDROID_E2E_LIVE_EMULATOR=1 and CHAN_ANDROID_E2E_APK=<path> inside the heavy slot to run Tier 4"
        return 0
    fi
    run_stream_verdicts 19 "$SCRIPT_DIR/run-emulator-smoke.sh" --skip-build --live-red-probes
}

case "$MODE" in
    self-test) run_self_test ;;
    probe-red) run_probe_red ;;
    tier)
        case "$TIER" in
            1) run_tier1 ;;
            2) run_tier2 ;;
            3) run_tier3 ;;
            4) run_tier4 ;;
        esac
        ;;
    all)
        run_tier1
        run_tier2
        run_tier3
        run_tier4
        ;;
esac

echo "summary mode=$MODE sha=$SHA pass=$PASS_COUNT fail=$FAIL_COUNT prereq=$PREREQ_COUNT"

if [ "$PREREQ_COUNT" -gt 0 ]; then
    exit 2
fi
if [ "$FAIL_COUNT" -gt 0 ]; then
    exit 1
fi
exit 0
