#!/usr/bin/env bash
# Live WireGuard + mock chan-gateway loopback E2E runner for chan-android.
# Reuses scripts/e2e/ios/mock-gateway.mjs and scripts/e2e/ios/ios-wireguard-oracle.mjs
# directly (no copies). Runs two wg-peer UDP processes forwarding to mock-gateway.mjs
# and drives live PKCE S256 mobile enrollment, WireGuard tunnel forwarding, sibling
# tunnel survival when p1 stops, and p1 restart recovery.
#
# Exit codes:
#   0  all assertions passed (normal mode)
#   1  assertion failure / probe failure (expected outcome in --probe-red*)
#   2  missing prerequisite or infrastructure setup failure
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../../.." && pwd)"
IOS_E2E_DIR="$REPO/scripts/e2e/ios"
SHA="$(git -C "$REPO" rev-parse --short HEAD 2>/dev/null || echo unknown)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target}"
case "$TARGET_DIR" in
    /*) ;;
    *) TARGET_DIR="$REPO/$TARGET_DIR" ;;
esac
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"

PROBE_RED=0
PROBE_RED_LEDGER=0
MODE="matrix"
while [ "$#" -gt 0 ]; do
    case "$1" in
        --probe-red) PROBE_RED=1; shift ;;
        --probe-red-ledger) PROBE_RED_LEDGER=1; shift ;;
        --s5) MODE="s5"; shift ;;
        -h|--help)
            echo "usage: run-wireguard-mock-e2e.sh [--s5] [--probe-red | --probe-red-ledger]" >&2
            exit 0
            ;;
        *)
            echo "run-wireguard-mock-e2e: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

VERDICT_TIER="tier2"
DOMAIN="wg-e2e.invalid"
if [ "$MODE" = "s5" ]; then
    VERDICT_TIER="tier4"
    DOMAIN="localtest.me"
fi

for cmd in cargo node; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "verdict $VERDICT_TIER wg-prereq 2 PREREQ missing required command: $cmd"
        exit 2
    fi
done

for shared_file in "$IOS_E2E_DIR/mock-gateway.mjs" "$IOS_E2E_DIR/ios-wireguard-oracle.mjs"; do
    if [ ! -f "$shared_file" ]; then
        echo "verdict $VERDICT_TIER wg-shared-prereq 2 PREREQ missing shared helper: $shared_file"
        exit 2
    fi
done

has_workspace_member() {
    local member="$1"
    grep -Eq "\"${member}\"" "$REPO/Cargo.toml" 2>/dev/null
}

HAS_ANDROID_HARNESS=0
if has_workspace_member "mobile/android" \
    && [ -f "$REPO/mobile/android/tests/android_e2e_harness.rs" ] \
    && grep -q 'fn live_wg_peer_matrix' "$REPO/mobile/android/tests/android_e2e_harness.rs"; then
    HAS_ANDROID_HARNESS=1
fi

S5_CRATE=""
if [ "$MODE" = "s5" ]; then
    if has_workspace_member "mobile/common" \
        && grep -Rqs 'fn live_wg_peer_s5_stopped_recovery' "$REPO/mobile/common/src"; then
        S5_CRATE="chan-mobile"
    elif has_workspace_member "mobile/android" \
        && grep -Rqs 'fn live_wg_peer_s5_stopped_recovery' "$REPO/mobile/android/src"; then
        S5_CRATE="chan-android"
    else
        echo "verdict tier4 wg-live-s5 2 PREREQ live_wg_peer_s5_stopped_recovery requires chan-mobile or chan-android in workspace"
        exit 2
    fi
fi

mkdir -p "$TARGET_DIR/e2e-android"
WORK="$(mktemp -d "$TARGET_DIR/e2e-android/wg-mock.XXXXXX")"

MOCK_PID=""
P1_PID=""
P2_PID=""

kill_child() {
    local pid="$1"
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
}

cleanup() {
    kill_child "$P1_PID"
    kill_child "$P2_PID"
    kill_child "$MOCK_PID"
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

BUILD_EXAMPLES=(--example wg-peer)
if [ "$MODE" = "matrix" ] && [ "$HAS_ANDROID_HARNESS" -eq 0 ]; then
    BUILD_EXAMPLES+=(--example wg-connect)
fi

if ! (cd "$REPO" && cargo build --manifest-path "$REPO/Cargo.toml" --locked -p chan-wireguard "${BUILD_EXAMPLES[@]}") >"$WORK/build-wg-peer.log" 2>&1; then
    echo "verdict $VERDICT_TIER wg-peer-build 2 PREREQ failed to build chan-wireguard examples" >&2
    cat "$WORK/build-wg-peer.log" >&2
    exit 2
fi

WG_PEER_BIN="$TARGET_DIR/debug/examples/wg-peer"
if [ ! -x "$WG_PEER_BIN" ]; then
    echo "verdict $VERDICT_TIER wg-peer-bin 2 PREREQ wg-peer binary missing at $WG_PEER_BIN" >&2
    exit 2
fi

WG_CONNECT_BIN="$TARGET_DIR/debug/examples/wg-connect"
if [ "$MODE" = "matrix" ] && [ "$HAS_ANDROID_HARNESS" -eq 0 ] && [ ! -x "$WG_CONNECT_BIN" ]; then
    echo "verdict $VERDICT_TIER wg-connect-bin 2 PREREQ wg-connect binary missing at $WG_CONNECT_BIN" >&2
    exit 2
fi

KEY_JSON="$(node -e '
const { generateKeyPairSync } = require("node:crypto");
const { publicKey, privateKey } = generateKeyPairSync("x25519");
const pubRaw = publicKey.export({ type: "spki", format: "der" }).subarray(-32).toString("base64");
const privRaw = privateKey.export({ type: "pkcs8", format: "der" }).subarray(-32).toString("base64");
console.log(JSON.stringify({ pub: pubRaw, priv: privRaw }));
')"
CLIENT_PUB="$(node -e 'const d = JSON.parse(process.argv[1]); console.log(d.pub);' "$KEY_JSON")"
CLIENT_PRIV="$(node -e 'const d = JSON.parse(process.argv[1]); console.log(d.priv);' "$KEY_JSON")"

# Seed placeholder peer file before mock-gateway starts; updated after wg-peer binds.
node -e '
const fs = require("node:fs");
const [outPath, domain] = process.argv.slice(1);
const k1 = Buffer.alloc(32, 1).toString("base64");
const k2 = Buffer.alloc(32, 2).toString("base64");
const doc = {
    endpoint: "127.0.0.1:9",
    server_public_key: k1,
    addresses: ["10.7.0.1/32"],
    allowed_ips: ["10.7.0.2/32"],
    persistent_keepalive: 5,
    hosts: [],
    ingresses: [
        { id: "p1", endpoint: "127.0.0.1:9", server_public_key: k1, hosts: [{ name: `p1.${domain}`, addresses: ["10.7.0.2"] }] },
        { id: "p2", endpoint: "127.0.0.1:10", server_public_key: k2, hosts: [{ name: `p2.${domain}`, addresses: ["10.7.0.2"] }] },
    ],
};
fs.writeFileSync(outPath, JSON.stringify(doc) + "\n");
' "$WORK/peers.json" "$DOMAIN"

MOCK_ARGS=(
    --auto-confirm
    --no-session-auth
    --peer-file "$WORK/peers.json"
    --ledger "$WORK/ledger.json"
)
if [ "$MODE" = "s5" ]; then
    MOCK_ARGS+=(--proxy-apex "http://localtest.me:8080")
fi

node "$IOS_E2E_DIR/mock-gateway.mjs" \
    "${MOCK_ARGS[@]}" \
    >"$WORK/mock-gateway.log" 2>&1 &
MOCK_PID="$!"

if ! wait_for_line 10 "$WORK/mock-gateway.log" '^mock-gateway: ready origin=http://127\.0\.0\.1:[0-9]+$'; then
    echo "verdict $VERDICT_TIER mock-gateway-start 2 PREREQ mock-gateway did not become ready" >&2
    cat "$WORK/mock-gateway.log" >&2
    exit 2
fi

MOCK_ORIGIN="$(sed -n 's/^mock-gateway: ready origin=\(http:\/\/127\.0\.0\.1:[0-9]*\).*/\1/p' "$WORK/mock-gateway.log" | head -n 1)"
MOCK_PORT="${MOCK_ORIGIN##*:}"

"$WG_PEER_BIN" --client-key "$CLIENT_PUB" --port 18081 --forward "8080=127.0.0.1:$MOCK_PORT" --log-forward \
    >"$WORK/peer-p1.log" 2>&1 &
P1_PID="$!"

"$WG_PEER_BIN" --client-key "$CLIENT_PUB" --port 18082 --forward "8080=127.0.0.1:$MOCK_PORT" --log-forward \
    >"$WORK/peer-p2.log" 2>&1 &
P2_PID="$!"

if ! wait_for_line 10 "$WORK/peer-p1.log" '^peer: ready '; then
    echo "verdict $VERDICT_TIER wg-peer-p1 2 PREREQ p1 did not become ready" >&2
    cat "$WORK/peer-p1.log" >&2
    exit 2
fi
if ! wait_for_line 10 "$WORK/peer-p2.log" '^peer: ready '; then
    echo "verdict $VERDICT_TIER wg-peer-p2 2 PREREQ p2 did not become ready" >&2
    cat "$WORK/peer-p2.log" >&2
    exit 2
fi

node "$IOS_E2E_DIR/ios-wireguard-oracle.mjs" fixture "$WORK/peers.json" "$DOMAIN" \
    "$WORK/peer-p1.log" "$WORK/peer-p2.log"

P1_COMBINED_LOG="$WORK/peer-p1.log"
HARNESS_RC=0

if [ "$MODE" = "s5" ]; then
    (
        cd "$REPO"
        CHAN_ANDROID_E2E_MOCK_ORIGIN="$MOCK_ORIGIN" \
        CHAN_ANDROID_E2E_CLIENT_PRIV="$CLIENT_PRIV" \
        CHAN_ANDROID_E2E_PROBE_RED="$PROBE_RED" \
        CHAN_IOS_E2E_MOCK_ORIGIN="$MOCK_ORIGIN" \
        CHAN_IOS_E2E_CLIENT_PRIV="$CLIENT_PRIV" \
        CHAN_IOS_E2E_PROBE_RED="$PROBE_RED" \
            cargo test --manifest-path "$REPO/Cargo.toml" -p "$S5_CRATE" --lib \
            -- --ignored wireguard::tests::live_wg_peer_s5_stopped_recovery --nocapture
    ) >"$WORK/harness.log" 2>&1 || HARNESS_RC="$?"
elif [ "$HAS_ANDROID_HARNESS" -eq 1 ]; then
    (
        cd "$REPO"
        CHAN_ANDROID_E2E_MOCK_ORIGIN="$MOCK_ORIGIN" \
        CHAN_ANDROID_E2E_CLIENT_PRIV="$CLIENT_PRIV" \
        CHAN_ANDROID_E2E_PROBE_RED="$PROBE_RED" \
        CHAN_IOS_E2E_MOCK_ORIGIN="$MOCK_ORIGIN" \
        CHAN_IOS_E2E_CLIENT_PRIV="$CLIENT_PRIV" \
        CHAN_IOS_E2E_PROBE_RED="$PROBE_RED" \
            cargo test --manifest-path "$REPO/Cargo.toml" -p chan-android --test android_e2e_harness \
            -- --ignored live_wg_peer_matrix --nocapture
    ) >"$WORK/harness.log" 2>&1 || HARNESS_RC="$?"
else
    # Standalone live loopback WireGuard proof over wg-peer + wg-connect + mock-gateway.mjs
    # when chan-android's Rust integration harness is not yet in this branch's Cargo workspace.
    node --input-type=module -e '
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [mockOrigin, clientPub, clientPriv, probeRedStr, workDir, wgConnectBin, oraclePath] = process.argv.slice(1);
const probeRed = probeRedStr === "1";
const { verifyEnrollmentRedeemMatch } = await import(pathToFileURL(oraclePath).href);

const discResp = await fetch(`${mockOrigin}/.well-known/chan-gateway`);
assert.equal(discResp.status, 200, "discovery must return 200");
const disc = await discResp.json();
assert.equal(disc.wireguard?.mobile_enrollment, true);

const verifier = "android-live-wg-verifier-0123456789abcdefgh";
const challenge = createHash("sha256").update(verifier).digest("base64url");
const authUrl = new URL(disc.mobile_authorize_url);
authUrl.searchParams.set("redirect_uri", "chan://auth/callback");
authUrl.searchParams.set("state", "android-live-wg-state");
authUrl.searchParams.set("label", "android-live-e2e");
authUrl.searchParams.set("code_challenge", challenge);
authUrl.searchParams.set("code_challenge_method", "S256");
authUrl.searchParams.set("scopes", "mobile.account");
authUrl.searchParams.set("expires_in", "3600");
authUrl.searchParams.set("wireguard_public_key", clientPub);

const authResp = await fetch(authUrl, { redirect: "manual" });
assert.equal(authResp.status, 302, "authorize must redirect to chan://auth/callback");
const callback = new URL(authResp.headers.get("location"));
assert.equal(`${callback.protocol}//${callback.host}${callback.pathname}`, "chan://auth/callback");
const code = callback.searchParams.get("code");
assert.ok(code, "callback missing authorization code");

const redeemResp = await fetch(`${mockOrigin}/mobile/authorize/redeem`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ code, code_verifier: probeRed ? "mutated-wrong-verifier" : verifier }),
});
assert.equal(redeemResp.status, 200, `redeem failed with HTTP ${redeemResp.status}`);
const redeemed = await redeemResp.json();
verifyEnrollmentRedeemMatch(disc, redeemed);
assert.equal(redeemed.wireguard.ingresses.length, 2, "expected 2 ingresses");

const writeConf = (filePath, ingress) => {
    const keepalive = redeemed.wireguard.persistent_keepalive
        ? `PersistentKeepalive = ${redeemed.wireguard.persistent_keepalive}\n`
        : "";
    const text =
        `[Interface]\nPrivateKey = ${clientPriv}\nAddress = ${redeemed.wireguard.addresses[0]}\n\n` +
        `[Peer]\nPublicKey = ${ingress.server_public_key}\nEndpoint = ${ingress.endpoint}\n` +
        `AllowedIPs = ${redeemed.wireguard.allowed_ips[0]}\n${keepalive}`;
    fs.writeFileSync(filePath, text, { mode: 0o600 });
};

for (const ingress of redeemed.wireguard.ingresses) {
    const confPath = path.join(workDir, `${ingress.id}.conf`);
    writeConf(confPath, ingress);
    const res = spawnSync(
        wgConnectBin,
        [confPath, "10.7.0.2:8080", `/api/library/windows?via=${ingress.id}`, "--timeout", "10"],
        { encoding: "utf8" },
    );
    assert.equal(res.status, 0, `wg-connect ${ingress.id} failed:\n${res.stdout}\n${res.stderr}`);
    assert.match(res.stdout, /response 1: HTTP\/1\.1 200 OK/, `expected 200 OK via ${ingress.id}`);
}
' "$MOCK_ORIGIN" "$CLIENT_PUB" "$CLIENT_PRIV" "$PROBE_RED" "$WORK" "$WG_CONNECT_BIN" "$IOS_E2E_DIR/ios-wireguard-oracle.mjs" \
        >"$WORK/harness.log" 2>&1 || HARNESS_RC="$?"

    if [ "$HARNESS_RC" -eq 0 ] && [ "$PROBE_RED" -eq 0 ]; then
        # Stop p1, verify retired p1 refuses traffic while sibling p2 stays live, then restart p1.
        kill_child "$P1_PID"
        P1_PID=""

        RETIRED_RC=0
        "$WG_CONNECT_BIN" "$WORK/p1.conf" 10.7.0.2:8080 "/api/library/windows?via=p1-retired" --timeout 2 \
            >>"$WORK/harness.log" 2>&1 || RETIRED_RC="$?"
        if [ "$RETIRED_RC" -eq 0 ]; then
            echo "stopped p1 unexpectedly succeeded" >>"$WORK/harness.log"
            HARNESS_RC=1
        fi

        if [ "$HARNESS_RC" -eq 0 ]; then
            SIBLING_OUT="$("$WG_CONNECT_BIN" "$WORK/p2.conf" 10.7.0.2:8080 "/api/library/windows?via=p2-sibling" --timeout 10 2>&1)" || HARNESS_RC="$?"
            printf '%s\n' "$SIBLING_OUT" >>"$WORK/harness.log"
            if [ "$HARNESS_RC" -eq 0 ] && ! printf '%s\n' "$SIBLING_OUT" | grep -q 'response 1: HTTP/1\.1 200 OK'; then
                HARNESS_RC=1
            fi
        fi

        if [ "$HARNESS_RC" -eq 0 ]; then
            "$WG_PEER_BIN" --client-key "$CLIENT_PUB" --port 18081 --forward "8080=127.0.0.1:$MOCK_PORT" --log-forward \
                >"$WORK/peer-p1-restarted.log" 2>&1 &
            P1_PID="$!"
            if ! wait_for_line 10 "$WORK/peer-p1-restarted.log" '^peer: ready '; then
                echo "restarted p1 did not become ready" >>"$WORK/harness.log"
                HARNESS_RC=1
            fi
        fi

        if [ "$HARNESS_RC" -eq 0 ]; then
            node "$IOS_E2E_DIR/ios-wireguard-oracle.mjs" fixture "$WORK/peers.json" "$DOMAIN" \
                "$WORK/peer-p1-restarted.log" "$WORK/peer-p2.log" >>"$WORK/harness.log" 2>&1 || HARNESS_RC="$?"
        fi

        if [ "$HARNESS_RC" -eq 0 ]; then
            node --input-type=module -e '
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [clientPriv, workDir, wgConnectBin, oraclePath] = process.argv.slice(1);
const { parsePeerReady } = await import(pathToFileURL(oraclePath).href);
const p1Info = parsePeerReady(fs.readFileSync(path.join(workDir, "peer-p1-restarted.log"), "utf8"));
const p1Conf = path.join(workDir, "p1-recovered.conf");
fs.writeFileSync(
    p1Conf,
    `[Interface]\nPrivateKey = ${clientPriv}\nAddress = 10.7.0.1/32\n\n` +
        `[Peer]\nPublicKey = ${p1Info.public_key}\nEndpoint = ${p1Info.endpoint}\n` +
        `AllowedIPs = 10.7.0.2/32\nPersistentKeepalive = 5\n`,
    { mode: 0o600 },
);
for (const [conf, via] of [
    [p1Conf, "p1-recovered"],
    [path.join(workDir, "p2.conf"), "p2-recovered"],
]) {
    const res = spawnSync(
        wgConnectBin,
        [conf, "10.7.0.2:8080", `/api/library/windows?via=${via}`, "--timeout", "10"],
        { encoding: "utf8" },
    );
    assert.equal(res.status, 0, `wg-connect ${via} failed:\n${res.stdout}\n${res.stderr}`);
    assert.match(res.stdout, /response 1: HTTP\/1\.1 200 OK/, `expected 200 OK via ${via}`);
}
' "$CLIENT_PRIV" "$WORK" "$WG_CONNECT_BIN" "$IOS_E2E_DIR/ios-wireguard-oracle.mjs" \
                >>"$WORK/harness.log" 2>&1 || HARNESS_RC="$?"
        fi

        P1_COMBINED_LOG="$WORK/peer-p1-combined.log"
        cat "$WORK/peer-p1.log" "$WORK/peer-p1-restarted.log" >"$P1_COMBINED_LOG" 2>/dev/null || cp "$WORK/peer-p1.log" "$P1_COMBINED_LOG"
    fi
fi

if [ "$PROBE_RED" = 1 ]; then
    if [ "$HARNESS_RC" -ne 0 ]; then
        if [ "$MODE" != "s5" ] && [ "$HAS_ANDROID_HARNESS" -eq 0 ] && ! grep -Fq 'redeem failed with HTTP 410' "$WORK/harness.log"; then
            echo "verdict $VERDICT_TIER wg-live-probe-red 2 PREREQ probe-red failed for an unexpected reason (see $WORK/harness.log)" >&2
            cat "$WORK/harness.log" >&2
            exit 2
        fi
        echo "verdict $VERDICT_TIER wg-live-probe-red 1 FAIL red probe correctly detected injected failure ($SHA)"
        cleanup
        trap - EXIT
        rm -rf "${WORK:?}"
        exit 1
    fi
    echo "verdict $VERDICT_TIER wg-live-probe-red 0 PASS unexpected pass in --probe-red mode ($SHA)" >&2
    exit 0
fi

if [ "$HARNESS_RC" -ne 0 ]; then
    echo "verdict $VERDICT_TIER wg-live-$MODE 1 FAIL live WireGuard test ($MODE) failed (work kept at $WORK)" >&2
    cat "$WORK/harness.log" >&2
    exit 1
fi

if [ "$PROBE_RED_LEDGER" = 1 ]; then
    printf 'request: from=10.7.0.1:49999 line=GET /api/library/windows?via=p2 HTTP/1.1\n' >>"$P1_COMBINED_LOG"
fi

LEDGER_RC=0
node --input-type=module -e '
import fs from "node:fs";
import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";

const [mode, ledgerPath, p1LogPath, p2LogPath, oraclePath] = process.argv.slice(1);
const { parsePeerRequests, verifyPeerRouting } = await import(pathToFileURL(oraclePath).href);
const ledger = JSON.parse(fs.readFileSync(ledgerPath, "utf8"));
const queries = ledger.requests.map((r) => `${r.path}${r.query}`);
const p1Reqs = parsePeerRequests(fs.readFileSync(p1LogPath, "utf8"));
const p2Reqs = parsePeerRequests(fs.readFileSync(p2LogPath, "utf8"));
const emptyBefore = { p1: [], p2: [] };
const after = { p1: p1Reqs, p2: p2Reqs };

if (mode === "s5") {
    assert.ok(queries.includes("/api/library/windows?via=s5-p1-initial"), "missing s5-p1-initial request");
    assert.ok(queries.includes("/api/library/windows?via=s5-p2-initial"), "missing s5-p2-initial request");
    assert.ok(queries.includes("/api/library/windows?via=s5-p2-sibling"), "missing s5-p2-sibling request");
    assert.ok(!queries.includes("/api/library/windows?via=s5-p1-stopped"), "stopped p1 leaked a request");
    assert.ok(queries.includes("/api/library/windows?via=s5-p1-recovered"), "missing s5-p1-recovered request");
    assert.ok(queries.includes("/api/library/windows?via=s5-p2-recovered"), "missing s5-p2-recovered request");
    verifyPeerRouting(emptyBefore, after, "p1", "/api/library/windows?via=s5-p1-initial");
    verifyPeerRouting(emptyBefore, after, "p2", "/api/library/windows?via=s5-p2-initial");
    verifyPeerRouting(emptyBefore, after, "p2", "/api/library/windows?via=s5-p2-sibling");
    verifyPeerRouting(emptyBefore, after, "none", "/api/library/windows?via=s5-p1-stopped");
    verifyPeerRouting(emptyBefore, after, "p1", "/api/library/windows?via=s5-p1-recovered");
    verifyPeerRouting(emptyBefore, after, "p2", "/api/library/windows?via=s5-p2-recovered");
} else {
    assert.ok(queries.includes("/api/library/windows?via=p1"), "missing p1 proxied request");
    assert.ok(queries.includes("/api/library/windows?via=p2"), "missing p2 proxied request");
    assert.ok(queries.includes("/api/library/windows?via=p2-sibling"), "missing p2 sibling request after p1 retirement");
    assert.ok(!queries.includes("/api/library/windows?via=p1-retired"), "retired p1 leaked a request");
    assert.ok(queries.includes("/api/library/windows?via=p1-recovered"), "missing p1-recovered request");
    assert.ok(queries.includes("/api/library/windows?via=p2-recovered"), "missing p2-recovered request");
    verifyPeerRouting(emptyBefore, after, "p1", "/api/library/windows?via=p1");
    verifyPeerRouting(emptyBefore, after, "p2", "/api/library/windows?via=p2");
    verifyPeerRouting(emptyBefore, after, "p2", "/api/library/windows?via=p2-sibling");
    verifyPeerRouting(emptyBefore, after, "none", "/api/library/windows?via=p1-retired");
    verifyPeerRouting(emptyBefore, after, "p1", "/api/library/windows?via=p1-recovered");
    verifyPeerRouting(emptyBefore, after, "p2", "/api/library/windows?via=p2-recovered");
}
' "$MODE" "$WORK/ledger.json" "$P1_COMBINED_LOG" "$WORK/peer-p2.log" "$IOS_E2E_DIR/ios-wireguard-oracle.mjs" >"$WORK/ledger-check.log" 2>&1 || LEDGER_RC="$?"

if [ "$PROBE_RED_LEDGER" = 1 ]; then
    if [ "$LEDGER_RC" -ne 0 ]; then
        if ! grep -Fq 'wrong peer' "$WORK/ledger-check.log"; then
            echo "verdict $VERDICT_TIER wg-live-ledger-probe-red 2 PREREQ ledger probe-red failed for an unexpected reason (see $WORK/ledger-check.log)" >&2
            cat "$WORK/ledger-check.log" >&2
            exit 2
        fi
        echo "verdict $VERDICT_TIER wg-live-ledger-probe-red 1 FAIL ledger oracle correctly rejected wrong-peer leak ($SHA)"
        cleanup
        trap - EXIT
        rm -rf "${WORK:?}"
        exit 1
    fi
    echo "verdict $VERDICT_TIER wg-live-ledger-probe-red 0 PASS unexpected pass in --probe-red-ledger mode ($SHA)" >&2
    exit 0
fi

if [ "$LEDGER_RC" -ne 0 ]; then
    echo "verdict $VERDICT_TIER wg-live-ledger 1 FAIL ledger verification failed (work kept at $WORK)" >&2
    cat "$WORK/ledger-check.log" >&2
    exit 1
fi

if [ "$MODE" = "s5" ]; then
    echo "verdict tier4 wg-live-s5 0 PASS real wg-peer stopped-tunnel detection, sibling survival, and foreground recovery verified at $SHA"
else
    echo "verdict tier2 wg-live-matrix 0 PASS real wg-peer handshake, PKCE enrollment, sibling survival, and p1 restart verified at $SHA"
fi
cleanup
trap - EXIT
rm -rf "${WORK:?}"
exit 0
