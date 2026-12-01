#!/usr/bin/env bash
# Tier 4 Android Emulator smoke, built-APK inspection, live WebView 124 IME byte
# capture, and live red-probe runner.
# Uses private ADB/emulator/CDP ports and never touches default ADB (5037) or the
# host devserver.
#
# Exit codes:
#   0  all Tier 4 checks and oracle gates passed
#   1  assertion failure, crash, or oracle gate failure
#   2  missing prerequisite (SDK/AVD/KVM/APK/ports) or infrastructure failure
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../../.." && pwd)"
SHA="$(git -C "$REPO" rev-parse --short HEAD 2>/dev/null || echo unknown)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target}"

APK_PATH="${CHAN_ANDROID_E2E_APK:-}"
EXPECTED_SHA256="${CHAN_ANDROID_E2E_APK_SHA256:-}"
SKIP_BUILD=0
AVD_NAME="${ANDROID_AVD:-chan-api35-x86_64}"
ADB_PORT="${ANDROID_ADB_SERVER_PORT:-5047}"
EMU_PORT="${ANDROID_EMU_PORT:-5580}"
CDP_PORT="${ANDROID_CDP_PORT:-19229}"
EVIDENCE_DIR="${CHAN_ANDROID_E2E_EVIDENCE_DIR:-}"
LIVE_RED_PROBES=0
CHECK_APK_MODE=0
CHECK_VERDICTS_MODE=0
CHECK_VERDICT_FILE=""
CHECK_LEDGER_FILE=""
CHECK_PTY_FILE=""
CHECK_RUNNER_RC=0
WG_PEER_BIN="${CHAN_ANDROID_WG_PEER_BIN:-}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --apk) APK_PATH="${2:?--apk requires a path}"; shift 2 ;;
        --expected-sha256) EXPECTED_SHA256="${2:?--expected-sha256 requires a hex digest}"; shift 2 ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        --avd) AVD_NAME="${2:?--avd requires an AVD name}"; shift 2 ;;
        --adb-port) ADB_PORT="${2:?--adb-port requires a port}"; shift 2 ;;
        --emu-port) EMU_PORT="${2:?--emu-port requires an even console port}"; shift 2 ;;
        --cdp-port) CDP_PORT="${2:?--cdp-port requires a port}"; shift 2 ;;
        --evidence-dir) EVIDENCE_DIR="${2:?--evidence-dir requires a directory}"; shift 2 ;;
        --wg-peer-bin) WG_PEER_BIN="${2:?--wg-peer-bin requires a path}"; shift 2 ;;
        --live-red-probes|--probe-red) LIVE_RED_PROBES=1; shift ;;
        --check-apk)
            CHECK_APK_MODE=1
            APK_PATH="${2:?--check-apk requires an APK path}"
            shift 2
            ;;
        --check-verdicts)
            CHECK_VERDICTS_MODE=1
            CHECK_VERDICT_FILE="${2:?--check-verdicts requires VERDICT LEDGER PTY}"
            CHECK_LEDGER_FILE="${3:?--check-verdicts requires VERDICT LEDGER PTY}"
            CHECK_PTY_FILE="${4:?--check-verdicts requires VERDICT LEDGER PTY}"
            shift 4
            ;;
        --runner-rc)
            CHECK_RUNNER_RC="${2:?--runner-rc requires an integer}"
            shift 2
            ;;
        -h|--help)
            echo "usage: run-emulator-smoke.sh --apk PATH [--skip-build] [--avd NAME] [--adb-port N] [--emu-port N] [--cdp-port N] [--evidence-dir DIR] [--live-red-probes] | --check-apk PATH | --check-verdicts VERDICTS LEDGER PTY [--runner-rc N]" >&2
            exit 0
            ;;
        *)
            echo "run-emulator-smoke: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

find_aapt2() {
    if command -v aapt2 >/dev/null 2>&1; then
        command -v aapt2
        return 0
    fi
    if [ -n "${ANDROID_HOME:-}" ] && [ -d "$ANDROID_HOME/build-tools" ]; then
        local found
        found="$(find "$ANDROID_HOME/build-tools" -maxdepth 2 -name aapt2 -type f -perm -u+x 2>/dev/null | sort -V | tail -n 1 || true)"
        if [ -n "$found" ]; then
            printf '%s\n' "$found"
            return 0
        fi
    fi
    return 1
}

inspect_built_apk() {
    local apk="$1"
    local work="$2"
    local verdict_file="$3"
    local aapt2_bin
    if ! aapt2_bin="$(find_aapt2)"; then
        echo "verdict tier4 emu-apk-prereq 2 PREREQ aapt2 not found in PATH or ANDROID_HOME/build-tools"
        return 2
    fi
    if [ ! -f "$apk" ]; then
        echo "verdict tier4 emu-apk-prereq 2 PREREQ APK missing at $apk"
        return 2
    fi

    "$aapt2_bin" dump xmltree "$apk" --file AndroidManifest.xml >"$work/apk-manifest-tree.txt" 2>"$work/apk-manifest.err"
    local m_rc=0 m_out=""
    m_out="$(node "$SCRIPT_DIR/emulator-smoke-oracle.mjs" check-apk-manifest "$work/apk-manifest-tree.txt" debug 2>&1)" || m_rc="$?"
    if [ "$m_rc" -eq 0 ]; then
        echo "verdict tier4 emu-apk-manifest 0 PASS $m_out ($SHA)" | tee -a "$verdict_file"
    else
        echo "verdict tier4 emu-apk-manifest 1 FAIL $m_out ($SHA)" | tee -a "$verdict_file"
    fi

    "$aapt2_bin" dump resources "$apk" >"$work/apk-resources.txt" 2>"$work/apk-resources.err"
    node -e '
const { execFileSync } = require("node:child_process");
const { readFileSync, writeFileSync } = require("node:fs");
const [aapt2, apk, dumpPath, outPath] = process.argv.slice(1);
const dump = readFileSync(dumpPath, "utf8");
const trees = {};
for (const line of dump.split(/\r?\n/)) {
    const m = /^\s*\([^)]*\)\s+\(file\)\s+(res\/[^\s]+)\s+type=XML\b/.exec(line);
    if (!m) continue;
    const p = m[1];
    if (p.includes("network_security_config") || p.includes("data_extraction_rules")) {
        trees[p] = execFileSync(aapt2, ["dump", "xmltree", apk, "--file", p], { encoding: "utf8" });
    }
}
writeFileSync(outPath, JSON.stringify(trees, null, 2) + "\n");
' "$aapt2_bin" "$apk" "$work/apk-resources.txt" "$work/apk-resource-trees.json"

    local r_rc=0 r_out=""
    r_out="$(node "$SCRIPT_DIR/emulator-smoke-oracle.mjs" check-apk-resources "$work/apk-resources.txt" "$work/apk-resource-trees.json" 2>&1)" || r_rc="$?"
    if [ "$r_rc" -eq 0 ]; then
        echo "verdict tier4 emu-apk-resources 0 PASS $r_out ($SHA)" | tee -a "$verdict_file"
    else
        echo "verdict tier4 emu-apk-resources 1 FAIL $r_out ($SHA)" | tee -a "$verdict_file"
    fi

    if [ "$m_rc" -ne 0 ] || [ "$r_rc" -ne 0 ]; then
        return 1
    fi
    return 0
}

if [ "$CHECK_VERDICTS_MODE" = 1 ]; then
    if ! command -v node >/dev/null 2>&1; then
        echo "verdict tier4 emu-prereq 2 PREREQ missing command node"
        exit 2
    fi
    CHECK_ARGS=(check-all "$CHECK_VERDICT_FILE" "$CHECK_LEDGER_FILE" "$CHECK_PTY_FILE" "$CHECK_RUNNER_RC")
    if [ "$LIVE_RED_PROBES" = 1 ]; then
        CHECK_ARGS+=(--live-red-probes)
    fi
    node "$SCRIPT_DIR/emulator-smoke-oracle.mjs" "${CHECK_ARGS[@]}"
    exit 0
fi

if [ "$CHECK_APK_MODE" = 1 ]; then
    mkdir -p "$TARGET_DIR/e2e-android"
    WORK="$(mktemp -d "$TARGET_DIR/e2e-android/apk-check.XXXXXX")"
    trap 'rm -rf "${WORK:?}"' EXIT
    inspect_built_apk "$APK_PATH" "$WORK" "$WORK/apk-verdicts.txt"
    exit "$?"
fi

for cmd in node python3 openssl adb emulator; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "verdict tier4 emu-prereq 2 PREREQ missing required tool: $cmd"
        exit 2
    fi
done

if [ ! -r /dev/kvm ]; then
    echo "verdict tier4 emu-prereq 2 PREREQ /dev/kvm is not readable"
    exit 2
fi

if ! emulator -list-avds 2>/dev/null | grep -Fxq "$AVD_NAME"; then
    echo "verdict tier4 emu-prereq 2 PREREQ AVD not found: $AVD_NAME"
    exit 2
fi

if [ -z "$APK_PATH" ]; then
    DEFAULT_APK="$REPO/mobile/android/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk"
    if [ -f "$DEFAULT_APK" ]; then
        APK_PATH="$DEFAULT_APK"
    fi
fi

if [ -z "$APK_PATH" ] || [ ! -f "$APK_PATH" ]; then
    if [ "$SKIP_BUILD" = 1 ]; then
        echo "verdict tier4 emu-prereq 2 PREREQ prebuilt APK not found (${APK_PATH:-unset})"
        exit 2
    fi
    echo "verdict tier4 emu-prereq 2 PREREQ pass --apk PATH --skip-build with a built debug x86_64 APK"
    exit 2
fi

if [ -z "$WG_PEER_BIN" ]; then
    if [ -x "$TARGET_DIR/debug/examples/wg-peer" ]; then
        WG_PEER_BIN="$TARGET_DIR/debug/examples/wg-peer"
    elif [ -x "$REPO/target/debug/examples/wg-peer" ]; then
        WG_PEER_BIN="$REPO/target/debug/examples/wg-peer"
    fi
fi

if [ -z "$WG_PEER_BIN" ] || [ ! -x "$WG_PEER_BIN" ]; then
    echo "verdict tier4 emu-prereq 2 PREREQ wg-peer binary missing; build via cargo build --locked -p chan-wireguard --example wg-peer"
    exit 2
fi

if [ ! -f "$REPO/web/dist/index.html" ] || [ ! -f "$REPO/web-launcher/dist/index.html" ]; then
    echo "verdict tier4 emu-prereq 2 PREREQ web/dist or web-launcher/dist missing; run make web-launcher and web build"
    exit 2
fi

# Never target the default ADB server port (5037).
if [ "$ADB_PORT" = "5037" ]; then
    echo "verdict tier4 emu-prereq 2 PREREQ refusing default ADB port 5037; use a private port"
    exit 2
fi

# Preflight private ports via Python SO_REUSEADDR bind check.
EMU_ADB_PAIR=$((EMU_PORT + 1))
if ! python3 -c '
import socket, sys
for p in [int(x) for x in sys.argv[1:]]:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        s.bind(("127.0.0.1", p))
    except OSError as e:
        sys.stderr.write(f"port {p} busy: {e}\n")
        sys.exit(1)
    finally:
        s.close()
' "$ADB_PORT" "$EMU_PORT" "$EMU_ADB_PAIR" "$CDP_PORT"; then
    echo "verdict tier4 emu-prereq 2 PREREQ private ADB/emulator/CDP port already in use ($ADB_PORT/$EMU_PORT/$EMU_ADB_PAIR/$CDP_PORT)"
    exit 2
fi

if [ -n "$EVIDENCE_DIR" ]; then
    mkdir -p "$EVIDENCE_DIR"
    WORK="$EVIDENCE_DIR"
else
    mkdir -p "$TARGET_DIR/e2e-android"
    WORK="$(mktemp -d "$TARGET_DIR/e2e-android/emu-smoke.XXXXXX")"
fi

VERDICT_FILE="$WORK/emu-verdicts.txt"
: >"$VERDICT_FILE"
LEDGER_FILE="$WORK/ledger.json"
PTY_LOG_FILE="$WORK/pty-bytes.jsonl"
: >"$PTY_LOG_FILE"

export ANDROID_ADB_SERVER_PORT="$ADB_PORT"
export ADB_SERVER_SOCKET="tcp:localhost:$ADB_PORT"
SERIAL="emulator-$EMU_PORT"

EMU_PID=""
LOGCAT_PID=""
GW_PID=""
TERM_PID=""
DEVL_PID=""

# shellcheck disable=SC2329 # invoked from EXIT trap via cleanup
kill_child() {
    local pid="$1"
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
}

# shellcheck disable=SC2329 # registered with trap cleanup EXIT below
cleanup() {
    kill_child "$LOGCAT_PID"
    kill_child "$GW_PID"
    kill_child "$TERM_PID"
    kill_child "$DEVL_PID"
    adb -P "$ADB_PORT" -s "$SERIAL" reverse --remove-all >/dev/null 2>&1 || true
    adb -P "$ADB_PORT" -s "$SERIAL" forward --remove-all >/dev/null 2>&1 || true
    adb -P "$ADB_PORT" -s "$SERIAL" emu kill >/dev/null 2>&1 || true
    if [ -n "$EMU_PID" ] && kill -0 "$EMU_PID" 2>/dev/null; then
        for _ in $(seq 1 30); do
            if ! kill -0 "$EMU_PID" 2>/dev/null; then break; fi
            sleep 0.5
        done
        kill "$EMU_PID" 2>/dev/null || true
        wait "$EMU_PID" 2>/dev/null || true
    fi
    adb -P "$ADB_PORT" kill-server >/dev/null 2>&1 || true
    if [ -n "${PRIVATE_AVD_HOME:-}" ] && [ -d "$PRIVATE_AVD_HOME" ]; then
        rm -rf "${PRIVATE_AVD_HOME:?}"
    fi
}
trap cleanup EXIT

wait_for_line() {
    local timeout_s="$1"
    local file="$2"
    local pattern="$3"
    local deadline=$((SECONDS + timeout_s))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if [ -f "$file" ] && grep -Eq "$pattern" "$file"; then
            return 0
        fi
        sleep 0.2
    done
    return 1
}

ACTUAL_SHA256="$(sha256sum "$APK_PATH" | awk '{print $1}')"
if [ -n "$EXPECTED_SHA256" ] && [ "$ACTUAL_SHA256" != "$EXPECTED_SHA256" ]; then
    echo "verdict tier4 emu-prereq 2 PREREQ APK SHA-256 mismatch: expected $EXPECTED_SHA256, got $ACTUAL_SHA256"
    exit 2
fi

# Record exact harness file hashes and web bundle build identity for the evidence set.
(cd "$SCRIPT_DIR" && find . -maxdepth 1 -type f -printf '%f\n' | sort | xargs sha256sum) >"$WORK/harness-sha256.txt"
node -e '
const { execFileSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const { readdirSync, readFileSync, statSync, writeFileSync } = require("node:fs");
const { join, relative } = require("node:path");
const [repo, apkPath, apkSha, outPath] = process.argv.slice(1);
const git = (...args) => {
    try { return execFileSync("git", ["-C", repo, ...args], { encoding: "utf8" }).trim(); }
    catch { return null; }
};
const hashDist = (dir) => {
    const files = [];
    const walk = (d) => {
        for (const ent of readdirSync(d, { withFileTypes: true })) {
            const full = join(d, ent.name);
            if (ent.isDirectory()) walk(full);
            else if (ent.isFile()) files.push(full);
        }
    };
    walk(dir);
    files.sort();
    const manifest = createHash("sha256");
    let indexHtmlSha256 = null;
    let indexHtmlMtimeIso = null;
    for (const f of files) {
        const rel = relative(dir, f);
        const h = createHash("sha256").update(readFileSync(f)).digest("hex");
        manifest.update(`${h}  ${rel}\n`);
        if (rel === "index.html") {
            indexHtmlSha256 = h;
            indexHtmlMtimeIso = statSync(f).mtime.toISOString();
        }
    }
    return {
        path: relative(repo, dir),
        fileCount: files.length,
        indexHtmlSha256,
        indexHtmlMtimeIso,
        manifestSha256: manifest.digest("hex"),
    };
};
const dirtyRaw = git("status", "--porcelain", "--", "web");
const doc = {
    recordedAt: new Date().toISOString(),
    repoHead: git("rev-parse", "HEAD"),
    webTreeGitHash: git("rev-parse", "HEAD:web"),
    webLastCommit: git("log", "-1", "--format=%H %cI %s", "--", "web"),
    webWorkingTreeDirty: dirtyRaw ? dirtyRaw.split(/\r?\n/).filter(Boolean) : [],
    apk: {
        path: apkPath,
        sha256: apkSha,
        sizeBytes: statSync(apkPath).size,
    },
    workspaceDist: hashDist(join(repo, "web", "dist")),
    launcherDist: hashDist(join(repo, "web-launcher", "dist")),
};
writeFileSync(outPath, JSON.stringify(doc, null, 2) + "\n");
' "$REPO" "$APK_PATH" "$ACTUAL_SHA256" "$WORK/web-bundle-identity.json"

# Step 0: Built APK manifest and all-resource-config verification.
APK_CHECK_RC=0
inspect_built_apk "$APK_PATH" "$WORK" "$VERDICT_FILE" || APK_CHECK_RC="$?"

# Generate ephemeral EC P-256 test CA and SAN server cert.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -days 7 -sha256 -subj "/CN=Chan Android E2E CA" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -keyout "$WORK/ca.key" -out "$WORK/ca.pem" >"$WORK/openssl-ca.log" 2>&1

openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -subj "/CN=localhost" \
    -keyout "$WORK/server.key" -out "$WORK/server.csr" >"$WORK/openssl-csr.log" 2>&1

cat >"$WORK/ext.cnf" <<'EOF'
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1,DNS:localtest.me,DNS:*.localtest.me,DNS:public.localtest.me,DNS:p1.localtest.me,DNS:*.p1.localtest.me,DNS:alice--0123456789ab.p1.localtest.me,DNS:p2.localtest.me,DNS:*.p2.localtest.me,DNS:denied.p2.localtest.me
EOF

openssl x509 -req -in "$WORK/server.csr" -CA "$WORK/ca.pem" -CAkey "$WORK/ca.key" \
    -CAcreateserial -out "$WORK/server.pem" -days 7 -sha256 -extfile "$WORK/ext.cnf" \
    >"$WORK/openssl-sign.log" 2>&1
chmod 644 "$WORK/ca.pem" "$WORK/server.pem"
openssl x509 -in "$WORK/ca.pem" -inform PEM -outform DER -out "$WORK/ca.der"
chmod 644 "$WORK/ca.der"
CA_HASH="$(openssl x509 -inform PEM -subject_hash_old -in "$WORK/ca.pem" | head -n 1)"

# Start isolated host mock servers on ephemeral 127.0.0.1 ports.
node "$SCRIPT_DIR/android-mock-gateway.mjs" \
    --tls-cert "$WORK/server.pem" \
    --tls-key "$WORK/server.key" \
    --wg-peer-bin "$WG_PEER_BIN" \
    --ledger "$LEDGER_FILE" \
    >"$WORK/mock-gateway.log" 2>&1 &
GW_PID="$!"

if ! wait_for_line 10 "$WORK/mock-gateway.log" '^android-mock-gateway: ready '; then
    echo "verdict tier4 emu-mock-gateway 2 PREREQ android-mock-gateway failed to start"
    cat "$WORK/mock-gateway.log" >&2
    exit 2
fi
GW_LINE="$(grep -m1 '^android-mock-gateway: ready ' "$WORK/mock-gateway.log")"
ID_PORT="$(sed -n 's/.*identity_port=\([0-9]*\).*/\1/p' <<<"$GW_LINE")"
ID_PORT2="$(sed -n 's/.*identity_port2=\([0-9]*\).*/\1/p' <<<"$GW_LINE")"
ID_PORT3="$(sed -n 's/.*identity_port3=\([0-9]*\).*/\1/p' <<<"$GW_LINE")"
TENANT_PORT="$(sed -n 's/.*tenant_port=\([0-9]*\).*/\1/p' <<<"$GW_LINE")"
CTRL_PORT="$(sed -n 's/.*control_port=\([0-9]*\).*/\1/p' <<<"$GW_LINE")"

node "$SCRIPT_DIR/mock-terminal-server.mjs" \
    --dist "$REPO/web/dist" \
    --pty-log "$PTY_LOG_FILE" \
    --tls-cert "$WORK/server.pem" \
    --tls-key "$WORK/server.key" \
    --surface terminal \
    >"$WORK/mock-terminal.log" 2>&1 &
TERM_PID="$!"

if ! wait_for_line 10 "$WORK/mock-terminal.log" '^mock-terminal-server: ready '; then
    echo "verdict tier4 emu-mock-terminal 2 PREREQ mock-terminal-server failed to start"
    cat "$WORK/mock-terminal.log" >&2
    exit 2
fi
TERM_PORT="$(sed -n 's/.*localhost:\([0-9]*\).*/\1/p' "$WORK/mock-terminal.log" | head -n 1)"

node "$SCRIPT_DIR/mock-terminal-server.mjs" \
    --dist "$REPO/web-launcher/dist" \
    --surface devserver \
    >"$WORK/mock-devlauncher.log" 2>&1 &
DEVL_PID="$!"

if ! wait_for_line 10 "$WORK/mock-devlauncher.log" '^mock-terminal-server: ready '; then
    echo "verdict tier4 emu-mock-devlauncher 2 PREREQ devserver launcher mock failed to start"
    cat "$WORK/mock-devlauncher.log" >&2
    exit 2
fi
DEVL_PORT="$(sed -n 's/.*localhost:\([0-9]*\).*/\1/p' "$WORK/mock-devlauncher.log" | head -n 1)"

# Clone shared AVD into a private writable ANDROID_AVD_HOME so the SDK AVD stays untouched.
SOURCE_AVD_HOME="${ANDROID_AVD_HOME:-${ANDROID_HOME:-$HOME/.android}/avd}"
PRIVATE_AVD_HOME="$WORK/private-avd-home"
mkdir -p "$PRIVATE_AVD_HOME"
if [ -f "$SOURCE_AVD_HOME/${AVD_NAME}.ini" ] && [ -d "$SOURCE_AVD_HOME/${AVD_NAME}.avd" ]; then
    cp -a --reflink=auto "$SOURCE_AVD_HOME/${AVD_NAME}.avd" "$PRIVATE_AVD_HOME/${AVD_NAME}.avd"
    sed "s|^path=.*|path=$PRIVATE_AVD_HOME/${AVD_NAME}.avd|" "$SOURCE_AVD_HOME/${AVD_NAME}.ini" >"$PRIVATE_AVD_HOME/${AVD_NAME}.ini"
    export ANDROID_AVD_HOME="$PRIVATE_AVD_HOME"
else
    echo "verdict tier4 emu-prereq 2 PREREQ source AVD files missing under $SOURCE_AVD_HOME for $AVD_NAME"
    exit 2
fi

# Boot headless KVM emulator (-no-snapshot) on private ports.
adb -P "$ADB_PORT" start-server >"$WORK/adb-server.log" 2>&1
emulator -avd "$AVD_NAME" -port "$EMU_PORT" \
    -no-window -no-audio -no-boot-anim -gpu swiftshader_indirect \
    -accel on -memory 2048 -cores 2 -no-snapshot >"$WORK/emulator.log" 2>&1 &
EMU_PID="$!"

if ! timeout 180 adb -P "$ADB_PORT" -s "$SERIAL" wait-for-device; then
    echo "verdict tier4 emu-boot 2 PREREQ timed out waiting for $SERIAL"
    exit 2
fi

BOOT_DEADLINE=$((SECONDS + 240))
BOOTED=0
while [ "$SECONDS" -lt "$BOOT_DEADLINE" ]; do
    if [ "$(adb -P "$ADB_PORT" -s "$SERIAL" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = "1" ]; then
        BOOTED=1
        break
    fi
    sleep 1
done
if [ "$BOOTED" -ne 1 ]; then
    echo "verdict tier4 emu-boot 2 PREREQ sys.boot_completed did not reach 1 within 240s"
    exit 2
fi

{
    echo "fingerprint=$(adb -P "$ADB_PORT" -s "$SERIAL" shell getprop ro.build.fingerprint | tr -d '\r')"
    adb -P "$ADB_PORT" -s "$SERIAL" shell dumpsys webviewupdate | head -n 25
    adb -P "$ADB_PORT" -s "$SERIAL" shell ime list -s
} >"$WORK/guest-env.txt" 2>&1

# Inject ephemeral RAM-only CA into /system/etc/security/cacerts and API 35 Conscrypt APEX
# across root + zygote mount namespaces so both WebView and Rust chan-tls trust it cleanly.
# On API 35 userdebug, `adb root` may exit 1 ("closed") while adbd restarts as uid 0.
: >"$WORK/adb-root.log"
ROOT_OK=0
for _ in $(seq 1 12); do
    adb -P "$ADB_PORT" -s "$SERIAL" root >>"$WORK/adb-root.log" 2>&1 || true
    sleep 2
    timeout 60 adb -P "$ADB_PORT" -s "$SERIAL" wait-for-device >>"$WORK/adb-root.log" 2>&1 || true
    if [ "$(adb -P "$ADB_PORT" -s "$SERIAL" shell id -u 2>/dev/null | tr -d '\r')" = "0" ]; then
        ROOT_OK=1
        break
    fi
done
if [ "$ROOT_OK" -ne 1 ]; then
    echo "verdict tier4 emu-prereq 2 PREREQ failed to elevate adbd to root (see $WORK/adb-root.log)"
    exit 2
fi
adb -P "$ADB_PORT" -s "$SERIAL" push "$WORK/ca.pem" "/data/local/tmp/${CA_HASH}.0" >"$WORK/ca-push.log" 2>&1
adb -P "$ADB_PORT" -s "$SERIAL" push "$WORK/ca.der" "/data/local/tmp/${CA_HASH}.der" >>"$WORK/ca-push.log" 2>&1
adb -P "$ADB_PORT" -s "$SERIAL" shell "set -e
mkdir -p /data/local/tmp/chan-cacerts
if [ -d /apex/com.android.conscrypt/cacerts ]; then
    cp /apex/com.android.conscrypt/cacerts/* /data/local/tmp/chan-cacerts/
else
    cp /system/etc/security/cacerts/* /data/local/tmp/chan-cacerts/
fi
cp /data/local/tmp/${CA_HASH}.0 /data/local/tmp/chan-cacerts/${CA_HASH}.0
mount -t tmpfs tmpfs /system/etc/security/cacerts
cp /data/local/tmp/chan-cacerts/* /system/etc/security/cacerts/
chown root:root /system/etc/security/cacerts/* 2>/dev/null || true
chmod 644 /system/etc/security/cacerts/*
chcon u:object_r:system_file:s0 /system/etc/security/cacerts/* 2>/dev/null || true
if [ -d /apex/com.android.conscrypt/cacerts ]; then
    mount --bind /system/etc/security/cacerts /apex/com.android.conscrypt/cacerts
    run_nsenter_mount() {
        local pid=\"\$1\"
        nsenter --mount=\"/proc/\$pid/ns/mnt\" -- mount --bind /system/etc/security/cacerts /apex/com.android.conscrypt/cacerts 2>/dev/null \
            || nsenter -t \"\$pid\" -m -- mount --bind /system/etc/security/cacerts /apex/com.android.conscrypt/cacerts 2>/dev/null \
            || true
    }
    run_nsenter_mount 1
    for zname in zygote64 zygote webview_zygote system_server; do
        for zpid in \$(pidof \"\$zname\" 2>/dev/null || true); do
            run_nsenter_mount \"\$zpid\"
        done
    done
    ls -l /apex/com.android.conscrypt/cacerts/${CA_HASH}.0
fi
# Chrome 124+ uses Chrome Root Store plus Android user-added roots (TrustStoreAndroid),
# whereas app.chan.android (chan-tls + network_security_config) trusts ONLY system roots.
# Install the same ephemeral CA in user-0 cacerts-added (DER) so Chrome Custom Tabs verify
# the mock gateway without disabling TLS validation.
mkdir -p /data/misc/user/0/cacerts-added
cp /data/local/tmp/${CA_HASH}.der /data/misc/user/0/cacerts-added/${CA_HASH}.0
chown 1000:1000 /data/misc/user/0/cacerts-added/${CA_HASH}.0 2>/dev/null || true
chmod 644 /data/misc/user/0/cacerts-added/${CA_HASH}.0
restorecon /data/misc/user/0/cacerts-added/${CA_HASH}.0 2>/dev/null || true
# Bind-mount an ephemeral RAM-only /system/etc/hosts so localtest.me test hostnames
# resolve deterministically to 127.0.0.1 offline inside the throwaway guest.
cp /system/etc/hosts /data/local/tmp/chan-hosts
{
    echo '127.0.0.1 public.localtest.me'
    echo '127.0.0.1 denied.p2.localtest.me'
    echo '127.0.0.1 alice--0123456789ab.p1.localtest.me'
} >> /data/local/tmp/chan-hosts
chmod 644 /data/local/tmp/chan-hosts
chcon u:object_r:system_file:s0 /data/local/tmp/chan-hosts 2>/dev/null || true
mount --bind /data/local/tmp/chan-hosts /system/etc/hosts
run_nsenter_hosts() {
    local pid=\"\$1\"
    nsenter --mount=\"/proc/\$pid/ns/mnt\" -- mount --bind /data/local/tmp/chan-hosts /system/etc/hosts 2>/dev/null \
        || nsenter -t \"\$pid\" -m -- mount --bind /data/local/tmp/chan-hosts /system/etc/hosts 2>/dev/null \
        || true
}
run_nsenter_hosts 1
for zname in netd zygote64 zygote webview_zygote system_server; do
    for zpid in \$(pidof \"\$zname\" 2>/dev/null || true); do
        run_nsenter_hosts \"\$zpid\"
    done
done
cat /system/etc/hosts
ping -c 1 -W 1 public.localtest.me >/dev/null 2>&1 && echo 'hosts_resolve_ok=public.localtest.me' || echo 'hosts_resolve_check=ping_unavailable'
am force-stop com.android.chrome 2>/dev/null || true
ls -l /system/etc/security/cacerts/${CA_HASH}.0 /data/misc/user/0/cacerts-added/${CA_HASH}.0
mount | grep cacerts || true
" >"$WORK/ca-mount.log" 2>&1

# Skip Chrome First Run prompts inside the throwaway emulator so Custom Tabs
# and the Chrome-on-Android devserver check load their target URLs directly.
adb -P "$ADB_PORT" -s "$SERIAL" shell "printf '_ --disable-fre --no-default-browser-check --no-first-run\n' > /data/local/tmp/chrome-command-line && chmod 644 /data/local/tmp/chrome-command-line"

# Wire adb reverse for identity gateways, terminal/devserver mocks, and tenantDirectServer
# (tenantWgServer listens on a separate unreversed host port reachable only via wg-peer).
adb -P "$ADB_PORT" -s "$SERIAL" reverse "tcp:$ID_PORT" "tcp:$ID_PORT"
adb -P "$ADB_PORT" -s "$SERIAL" reverse "tcp:$ID_PORT2" "tcp:$ID_PORT2"
adb -P "$ADB_PORT" -s "$SERIAL" reverse "tcp:$ID_PORT3" "tcp:$ID_PORT3"
adb -P "$ADB_PORT" -s "$SERIAL" reverse "tcp:$TENANT_PORT" "tcp:$TENANT_PORT"
adb -P "$ADB_PORT" -s "$SERIAL" reverse "tcp:$TERM_PORT" "tcp:$TERM_PORT"
adb -P "$ADB_PORT" -s "$SERIAL" reverse "tcp:$DEVL_PORT" "tcp:$DEVL_PORT"

# Install built debug APK (budget generous timeout for ~781 MB debug APK).
if ! timeout 180 adb -P "$ADB_PORT" -s "$SERIAL" install -r -g "$APK_PATH" >"$WORK/adb-install.log" 2>&1; then
    echo "verdict tier4 emu-install 2 PREREQ adb install failed (see $WORK/adb-install.log)"
    cat "$WORK/adb-install.log" >&2
    exit 2
fi

adb -P "$ADB_PORT" -s "$SERIAL" logcat -c
adb -P "$ADB_PORT" -s "$SERIAL" logcat -v time >"$WORK/logcat.txt" 2>&1 &
LOGCAT_PID="$!"

DRIVER_ARGS=(
    --adb "$(command -v adb)"
    --adb-port "$ADB_PORT"
    --serial "$SERIAL"
    --cdp-port "$CDP_PORT"
    --identity-port "$ID_PORT"
    --identity-port-2 "$ID_PORT2"
    --identity-port-3 "$ID_PORT3"
    --tenant-port "$TENANT_PORT"
    --control-port "$CTRL_PORT"
    --terminal-port "$TERM_PORT"
    --dev-launcher-port "$DEVL_PORT"
    --work-dir "$WORK"
    --web-bundle-id "$WORK/web-bundle-identity.json"
    --sha "$SHA"
)
if [ "$LIVE_RED_PROBES" = 1 ]; then
    DRIVER_ARGS+=(--live-red-probes)
fi

DRIVER_RC=0
node "$SCRIPT_DIR/emulator-smoke-driver.mjs" "${DRIVER_ARGS[@]}" || DRIVER_RC="$?"

ORACLE_ARGS=(check-all "$VERDICT_FILE" "$LEDGER_FILE" "$PTY_LOG_FILE" "$DRIVER_RC")
if [ "$LIVE_RED_PROBES" = 1 ]; then
    ORACLE_ARGS+=(--live-red-probes)
fi

ORACLE_RC=0
ORACLE_OUT=""
ORACLE_OUT="$(node "$SCRIPT_DIR/emulator-smoke-oracle.mjs" "${ORACLE_ARGS[@]}" 2>&1)" || ORACLE_RC="$?"
if [ "$ORACLE_RC" -eq 0 ]; then
    echo "verdict tier4 emu-oracle-gate 0 PASS $ORACLE_OUT ($SHA)"
else
    echo "verdict tier4 emu-oracle-gate 1 FAIL $ORACLE_OUT ($SHA)"
fi

if [ "$APK_CHECK_RC" -ne 0 ] || [ "$DRIVER_RC" -ne 0 ] || [ "$ORACLE_RC" -ne 0 ]; then
    echo "Android emulator smoke failed (apk_rc=$APK_CHECK_RC driver_rc=$DRIVER_RC oracle_rc=$ORACLE_RC; artifacts in $WORK)" >&2
    exit 1
fi
exit 0
