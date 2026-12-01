#!/usr/bin/env bash
# Automated iOS Simulator UI & smoke runner against local mock-gateway.mjs + wg-peer.
# Generates a standalone xcodegen XCUITest project in a throwaway directory so
# mobile/ios/gen/apple/project.yml remains untouched.
#
# Exit codes:
#   0  all Simulator UI, wire, and stability assertions passed
#   1  assertion failure, unimplemented behavior, or app crash
#   2  missing prerequisite or CoreSimulator/xcodebuild infrastructure failure
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../../.." && pwd)"
SHA="$(git -C "$REPO" rev-parse --short HEAD 2>/dev/null || echo unknown)"

resolve_cargo_target_dir() {
    local meta=""
    local dir=""
    if meta="$(cd "$REPO" && cargo metadata --manifest-path "$REPO/Cargo.toml" --no-deps --offline --format-version 1 2>/dev/null)"; then
        if dir="$(printf '%s' "$meta" | node -e 'const fs = require("node:fs"); const d = JSON.parse(fs.readFileSync(0, "utf8")).target_directory; if (typeof d === "string" && d.length > 0) process.stdout.write(d);' 2>/dev/null)" && [ -n "$dir" ]; then
            printf '%s\n' "$dir"
            return 0
        fi
    fi
    local fallback="${CARGO_TARGET_DIR:-$REPO/target}"
    case "$fallback" in
        /*) printf '%s\n' "$fallback" ;;
        *) printf '%s\n' "$REPO/$fallback" ;;
    esac
}

SKIP_BUILD=0
PROBE_RED=0
SIM_NAME="${IOS_SIM:-iPhone 17}"
CHECK_VERDICTS_MODE=0
CHECK_VERDICT_FILE=""
CHECK_LEDGER_FILE=""
CHECK_XCODE_RC=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1; shift ;;
        --probe-red) PROBE_RED=1; shift ;;
        --sim) SIM_NAME="${2:?--sim requires a simulator name or UDID}"; shift 2 ;;
        --check-verdicts)
            CHECK_VERDICTS_MODE=1
            CHECK_VERDICT_FILE="${2:?--check-verdicts requires VERDICT_FILE and LEDGER_FILE}"
            CHECK_LEDGER_FILE="${3:?--check-verdicts requires VERDICT_FILE and LEDGER_FILE}"
            shift 3
            ;;
        --xcode-rc)
            CHECK_XCODE_RC="${2:?--xcode-rc requires an integer status}"
            shift 2
            ;;
        -h|--help)
            echo "usage: run-simulator-smoke.sh [--skip-build] [--probe-red] [--sim NAME] | --check-verdicts VERDICT_FILE LEDGER_FILE [--xcode-rc N]" >&2
            exit 0
            ;;
        *)
            echo "run-simulator-smoke: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

evaluate_sim_gate() {
    local verdict_file="$1"
    local ledger_file="$2"
    local xcode_rc="$3"
    local plist_rc="$4"
    local crash_rc="$5"
    local xcode_log="$6"
    local work_hint="$7"

    if [ ! -f "$verdict_file" ]; then
        echo "verdict tier4 sim-xcuitest 1 FAIL XCUITest did not produce verdict output (xcodebuild rc=$xcode_rc)"
        if [ -n "$xcode_log" ] && [ -s "$xcode_log" ]; then
            cat "$xcode_log" >&2
        fi
        return 1
    fi

    cat "$verdict_file"

    local nav_oracle_rc=0
    local nav_oracle_out=""
    if [ ! -f "$ledger_file" ]; then
        echo "verdict tier4 sim-nav-oracle 1 FAIL ledger.json missing at $ledger_file"
        nav_oracle_rc=1
    else
        nav_oracle_out="$(node "$SCRIPT_DIR/sim-smoke-oracle.mjs" check-ledger "$ledger_file" 2>&1)" || nav_oracle_rc="$?"
        if [ "$nav_oracle_rc" -eq 0 ]; then
            echo "verdict tier4 sim-nav-oracle 0 PASS $nav_oracle_out"
        else
            echo "verdict tier4 sim-nav-oracle 1 FAIL $nav_oracle_out"
        fi
    fi

    local verdict_gate_rc=0
    local verdict_gate_out=""
    verdict_gate_out="$(node "$SCRIPT_DIR/sim-smoke-oracle.mjs" check-verdicts "$verdict_file" "$xcode_rc" 2>&1)" || verdict_gate_rc="$?"
    if [ "$verdict_gate_rc" -ne 0 ]; then
        echo "verdict tier4 sim-verdict-gate 1 FAIL $verdict_gate_out"
    fi

    if [ "$plist_rc" -ne 0 ] || [ "$crash_rc" -ne 0 ] || [ "$nav_oracle_rc" -ne 0 ] || [ "$verdict_gate_rc" -ne 0 ] || [ "$xcode_rc" -ne 0 ]; then
        echo "Simulator smoke finished with failures (plist_rc=$plist_rc crash_rc=$crash_rc nav_oracle_rc=$nav_oracle_rc verdict_gate_rc=$verdict_gate_rc xcode_rc=$xcode_rc${work_hint:+; logs at $work_hint})"
        return 1
    fi
    return 0
}

if [ "$CHECK_VERDICTS_MODE" = 1 ]; then
    if ! command -v node >/dev/null 2>&1; then
        echo "verdict tier4 sim-prereq 2 PREREQ missing required tool: node"
        exit 2
    fi
    if ! evaluate_sim_gate "$CHECK_VERDICT_FILE" "$CHECK_LEDGER_FILE" "$CHECK_XCODE_RC" 0 0 "" ""; then
        exit 1
    fi
    exit 0
fi

for cmd in xcodebuild xcodegen xcrun node plutil python3 openssl perl; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "verdict tier4 sim-prereq 2 PREREQ missing required tool: $cmd"
        exit 2
    fi
done

if ! python3 -c 'import socket; socket.getaddrinfo("localtest.me", 80)' >/dev/null 2>&1; then
    echo "verdict tier4 sim-prereq 2 PREREQ localtest.me DNS resolution failed"
    exit 2
fi

SIM_LIST_OUT=""
if ! SIM_LIST_OUT="$(xcrun simctl list devices available -j 2>&1)"; then
    echo "verdict tier4 sim-prereq 2 PREREQ xcrun simctl unavailable: $SIM_LIST_OUT"
    exit 2
fi

UDID="$(node -e '
const data = JSON.parse(process.argv[1]);
const target = process.argv[2];
const all = Object.values(data.devices || {}).flat();
const match = all.find((d) => d.isAvailable && (d.udid === target || d.name === target));
if (match) console.log(match.udid);
' "$SIM_LIST_OUT" "$SIM_NAME")"

if [ -z "$UDID" ]; then
    echo "verdict tier4 sim-prereq 2 PREREQ simulator device not available: $SIM_NAME"
    exit 2
fi

mkdir -p "$REPO/target/e2e-ios"
WORK="$(mktemp -d "$REPO/target/e2e-ios/sim-smoke.XXXXXX")"
mkdir -p "$WORK/chan-home"

MOCK_PID=""

kill_child() {
    local pid="$1"
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
}

cleanup() {
    kill_child "$MOCK_PID"
    xcrun simctl terminate "$UDID" app.chan.ios >/dev/null 2>&1 || true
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
        sleep 0.1
    done
    return 1
}

if [ "$SKIP_BUILD" = 0 ]; then
    if ! make -C "$REPO" web-launcher >"$WORK/web-launcher.log" 2>&1; then
        echo "verdict tier4 sim-build 2 PREREQ make web-launcher failed"
        cat "$WORK/web-launcher.log" >&2
        exit 2
    fi
    if ! make -C "$REPO" WEB_ALREADY_BUILT=1 ios-build >"$WORK/ios-build.log" 2>&1; then
        echo "verdict tier4 sim-build 2 PREREQ make ios-build failed"
        cat "$WORK/ios-build.log" >&2
        exit 2
    fi
fi

PRODUCTS_DIR="$(xcodebuild \
    -project "$REPO/mobile/ios/gen/apple/chan-ios.xcodeproj" \
    -scheme chan-ios_iOS \
    -configuration debug \
    -sdk iphonesimulator \
    -showBuildSettings 2>/dev/null | sed -n 's/^[[:space:]]*BUILT_PRODUCTS_DIR = //p' | head -n 1)"

APP_PATH="${PRODUCTS_DIR:+$PRODUCTS_DIR/Chan.app}"
if [ -z "$APP_PATH" ] || [ ! -d "$APP_PATH" ]; then
    echo "verdict tier4 sim-app-bundle 2 PREREQ Chan.app not found at ${APP_PATH:-unset}"
    exit 2
fi

PLIST_JSON="$(plutil -convert json -o - "$APP_PATH/Info.plist")"
PLIST_RC=0
node -e '
const assert = require("node:assert/strict");
const plist = JSON.parse(process.argv[1]);
assert.equal(plist.CFBundleShortVersionString, "0.136.0");
assert.equal(plist.CFBundleVersion, "0.136.0");
const minOs = Number(String(plist.MinimumOSVersion || "0").split(".")[0]);
assert.ok(minOs >= 17, `MinimumOSVersion ${plist.MinimumOSVersion} < 17`);
assert.equal(plist.NSAppTransportSecurity?.NSAllowsLocalNetworking, true);
' "$PLIST_JSON" >"$WORK/plist-check.log" 2>&1 || PLIST_RC="$?"

if [ "$PLIST_RC" = 0 ]; then
    echo "verdict tier4 sim-plist 0 PASS Chan.app Info.plist pins 0.136.0 and iOS >= 17.0 ($SHA)"
else
    echo "verdict tier4 sim-plist 1 FAIL Chan.app Info.plist check failed ($SHA)"
    cat "$WORK/plist-check.log" >&2
fi

xcrun simctl boot "$UDID" >/dev/null 2>&1 || true
if ! xcrun simctl bootstatus "$UDID" -b >"$WORK/bootstatus.log" 2>&1; then
    echo "verdict tier4 sim-boot 2 PREREQ failed waiting for simulator boot ($UDID)"
    cat "$WORK/bootstatus.log" >&2
    exit 2
fi

if ! openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -days 7 -sha256 -subj "/CN=Chan E2E Test CA" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -keyout "$WORK/ca.key" -out "$WORK/ca.pem" >"$WORK/openssl-ca.log" 2>&1; then
    echo "verdict tier4 sim-tls-ca 2 PREREQ failed to generate ephemeral CA"
    cat "$WORK/openssl-ca.log" >&2
    exit 2
fi

if ! openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -subj "/CN=alice--0123456789ab.p1.localtest.me" \
    -keyout "$WORK/server.key" -out "$WORK/server.csr" >"$WORK/openssl-csr.log" 2>&1; then
    echo "verdict tier4 sim-tls-csr 2 PREREQ failed to generate server CSR"
    cat "$WORK/openssl-csr.log" >&2
    exit 2
fi

cat >"$WORK/ext.cnf" <<'EOF'
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=DNS:alice--0123456789ab.p1.localtest.me,DNS:*.p1.localtest.me,DNS:*.localtest.me,DNS:localtest.me,DNS:localhost,IP:127.0.0.1
EOF

if ! openssl x509 -req -in "$WORK/server.csr" -CA "$WORK/ca.pem" -CAkey "$WORK/ca.key" \
    -CAcreateserial -out "$WORK/server.pem" -days 7 -sha256 -extfile "$WORK/ext.cnf" \
    >"$WORK/openssl-sign.log" 2>&1; then
    echo "verdict tier4 sim-tls-sign 2 PREREQ failed to sign server cert"
    cat "$WORK/openssl-sign.log" >&2
    exit 2
fi
chmod 644 "$WORK/ca.pem" "$WORK/server.pem"

if ! xcrun simctl keychain "$UDID" add-root-cert "$WORK/ca.pem" >"$WORK/keychain.log" 2>&1; then
    echo "verdict tier4 sim-keychain 2 PREREQ simctl keychain add-root-cert failed"
    cat "$WORK/keychain.log" >&2
    exit 2
fi

xcrun simctl terminate "$UDID" app.chan.ios >/dev/null 2>&1 || true
xcrun simctl uninstall "$UDID" app.chan.ios >/dev/null 2>&1 || true
if ! xcrun simctl install "$UDID" "$APP_PATH" >"$WORK/install.log" 2>&1; then
    echo "verdict tier4 sim-install 2 PREREQ xcrun simctl install failed"
    cat "$WORK/install.log" >&2
    exit 2
fi

# Start mock-gateway with wg-peer launcher so Chan.app's real generated public key gets admitted.
if ! (cd "$REPO" && cargo build --manifest-path "$REPO/Cargo.toml" --locked -p chan-wireguard --example wg-peer) >"$WORK/wg-peer-build.log" 2>&1; then
    echo "verdict tier4 sim-wg-peer 2 PREREQ failed to build wg-peer"
    exit 2
fi
TARGET_DIR="$(resolve_cargo_target_dir)"
WG_PEER_BIN="$TARGET_DIR/debug/examples/wg-peer"
if [ ! -x "$WG_PEER_BIN" ]; then
    echo "verdict tier4 sim-wg-peer 2 PREREQ wg-peer binary missing at $WG_PEER_BIN"
    exit 2
fi
KEY_PUB="$(node -e '
const { generateKeyPairSync } = require("node:crypto");
const { publicKey } = generateKeyPairSync("x25519");
console.log(publicKey.export({ type: "spki", format: "der" }).subarray(-32).toString("base64"));
')"

cat >"$WORK/peers.json" <<EOF
{"endpoint":"127.0.0.1:9","server_public_key":"$KEY_PUB","addresses":["10.7.0.1/32"],"allowed_ips":["10.7.0.2/32"],"persistent_keepalive":5,"hosts":[{"name":"p1.localtest.me","addresses":["10.7.0.2"]}],"ingresses":[{"id":"p1","endpoint":"127.0.0.1:9","server_public_key":"$KEY_PUB","hosts":[{"name":"p1.localtest.me","addresses":["10.7.0.2"]}]}]}
EOF

node "$SCRIPT_DIR/mock-gateway.mjs" \
    --peer-file "$WORK/peers.json" \
    --ledger "$WORK/ledger.json" \
    --wg-peer-bin "$WG_PEER_BIN" \
    --tls-cert "$WORK/server.pem" \
    --tls-key "$WORK/server.key" \
    >"$WORK/mock-gateway.log" 2>&1 &
MOCK_PID="$!"

if ! wait_for_line 10 "$WORK/mock-gateway.log" '^mock-gateway: ready origin=http://127\.0\.0\.1:[0-9]+( |$)'; then
    echo "verdict tier4 sim-mock-gateway 2 PREREQ mock-gateway did not start"
    exit 2
fi
MOCK_ORIGIN="$(sed -n 's/^mock-gateway: ready origin=\(http:\/\/127\.0\.0\.1:[0-9]*\).*/\1/p' "$WORK/mock-gateway.log" | head -n 1)"

cp -R "$SCRIPT_DIR/ChanUITests" "$WORK/ChanUITests"
if ! (cd "$WORK/ChanUITests" && xcodegen generate >"$WORK/xcodegen.log" 2>&1); then
    echo "verdict tier4 sim-xcodegen 2 PREREQ xcodegen failed"
    cat "$WORK/xcodegen.log" >&2
    exit 2
fi

CRASH_BEFORE="$(find "$HOME/Library/Logs/DiagnosticReports" -maxdepth 1 -name 'Chan-*.ips' 2>/dev/null | wc -l | tr -d ' ')"

XCODE_RC=0
TEST_RUNNER_CHAN_E2E_HOME="$WORK/chan-home" \
TEST_RUNNER_CHAN_E2E_GATEWAY_URL="$MOCK_ORIGIN" \
TEST_RUNNER_CHAN_E2E_LEDGER_URL="$MOCK_ORIGIN/_test/ledger" \
TEST_RUNNER_CHAN_E2E_VERDICT_FILE="$WORK/sim-verdicts.txt" \
TEST_RUNNER_CHAN_E2E_SSL_CERT_FILE="$WORK/ca.pem" \
TEST_RUNNER_CHAN_E2E_PROBE_RED="$PROBE_RED" \
xcodebuild test \
    -project "$WORK/ChanUITests/ChanUITests.xcodeproj" \
    -scheme ChanUITests \
    -destination "platform=iOS Simulator,id=$UDID" \
    -derivedDataPath "$WORK/DerivedData" \
    >"$WORK/xcodebuild-test.log" 2>&1 || XCODE_RC="$?"

CRASH_AFTER="$(find "$HOME/Library/Logs/DiagnosticReports" -maxdepth 1 -name 'Chan-*.ips' 2>/dev/null | wc -l | tr -d ' ')"
LOG_RC=0
perl -e 'alarm 15; exec @ARGV' xcrun simctl spawn "$UDID" log show --last 2m --predicate 'process == "Chan"' --style compact >"$WORK/sim-chan.log" 2>"$WORK/sim-log.err" || LOG_RC="$?"

CRASH_RC=0
if [ "$LOG_RC" -ne 0 ]; then
    CRASH_RC=1
    echo "verdict tier4 sim-no-crash 1 FAIL simctl log show failed or timed out (rc=$LOG_RC; see $WORK/sim-log.err)"
else
    SIM_LOG_PANICS=0
    GREP_RC=0
    SIM_LOG_PANICS="$(grep -Ec 'panicked at|RUST_BACKTRACE' "$WORK/sim-chan.log")" || GREP_RC="$?"
    if [ "$GREP_RC" -gt 1 ]; then
        CRASH_RC=1
        echo "verdict tier4 sim-no-crash 1 FAIL panic log scan failed (grep rc=$GREP_RC)"
    elif [ "$CRASH_AFTER" -gt "$CRASH_BEFORE" ] || [ "$SIM_LOG_PANICS" -gt 0 ]; then
        CRASH_RC=1
        echo "verdict tier4 sim-no-crash 1 FAIL Chan crash/panic detected (reports=$CRASH_BEFORE->$CRASH_AFTER panics=$SIM_LOG_PANICS)"
    else
        echo "verdict tier4 sim-no-crash 0 PASS zero Chan crashes or Rust panics during Simulator run"
    fi
fi

if ! evaluate_sim_gate "$WORK/sim-verdicts.txt" "$WORK/ledger.json" "$XCODE_RC" "$PLIST_RC" "$CRASH_RC" "$WORK/xcodebuild-test.log" "$WORK"; then
    exit 1
fi

echo "Simulator smoke PASS at $SHA"
cleanup
trap - EXIT
rm -rf "${WORK:?}"
exit 0
