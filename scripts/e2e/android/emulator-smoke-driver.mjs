// Live Tier 4 Android Emulator smoke & red-probe driver.
// Orchestrates ADB, WebView 124 CDP, android-mock-gateway, and mock-terminal-server
// inside an isolated private ADB/emulator topology (never touches default ADB 5037
// or the host devserver).
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { connectToCdp } from "./emulator-cdp-driver.mjs";

const PKG = "app.chan.android";
const MAIN_ACTIVITY = `${PKG}/.MainActivity`;
const AUTH_ACTIVITY = `${PKG}/.AuthCallbackActivity`;

function parseArgs(argv) {
    const out = {
        adbBin: "adb",
        adbPort: 5047,
        serial: "emulator-5580",
        cdpPort: 19229,
        identityPort: 0,
        identityPort2: 0,
        identityPort3: 0,
        tenantPort: 0,
        controlPort: 0,
        terminalPort: 0,
        devLauncherPort: 0,
        workDir: "",
        webBundleIdFile: "",
        sha: "unknown",
        runLiveRedProbes: false,
    };
    for (let i = 0; i < argv.length; i += 1) {
        const a = argv[i];
        if (a === "--adb") out.adbBin = argv[++i];
        else if (a === "--adb-port") out.adbPort = Number(argv[++i]);
        else if (a === "--serial") out.serial = argv[++i];
        else if (a === "--cdp-port") out.cdpPort = Number(argv[++i]);
        else if (a === "--identity-port") out.identityPort = Number(argv[++i]);
        else if (a === "--identity-port-2") out.identityPort2 = Number(argv[++i]);
        else if (a === "--identity-port-3") out.identityPort3 = Number(argv[++i]);
        else if (a === "--tenant-port") out.tenantPort = Number(argv[++i]);
        else if (a === "--control-port") out.controlPort = Number(argv[++i]);
        else if (a === "--terminal-port") out.terminalPort = Number(argv[++i]);
        else if (a === "--dev-launcher-port") out.devLauncherPort = Number(argv[++i]);
        else if (a === "--work-dir") out.workDir = argv[++i];
        else if (a === "--web-bundle-id") out.webBundleIdFile = argv[++i];
        else if (a === "--sha") out.sha = argv[++i];
        else if (a === "--live-red-probes") out.runLiveRedProbes = true;
        else throw new Error(`unknown argument: ${a}`);
    }
    return out;
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

class Adb {
    constructor(bin, port, serial) {
        this.bin = bin;
        this.port = String(port);
        this.serial = serial;
    }

    run(args, { allowFail = false, timeout = 30_000, binary = false } = {}) {
        try {
            const out = execFileSync(this.bin, ["-P", this.port, "-s", this.serial, ...args], {
                encoding: binary ? "buffer" : "utf8",
                timeout,
                env: {
                    ...process.env,
                    ANDROID_ADB_SERVER_PORT: this.port,
                    ADB_SERVER_SOCKET: `tcp:localhost:${this.port}`,
                },
            });
            return binary ? out : String(out).trim();
        } catch (err) {
            if (allowFail) return binary ? Buffer.alloc(0) : "";
            const stderr = err.stderr ? String(err.stderr).trim() : err.message;
            throw new Error(`adb ${args.join(" ")} failed: ${stderr}`);
        }
    }

    shell(cmd, opts = {}) {
        return this.run(["shell", cmd], opts);
    }

    pidOf(pkg = PKG) {
        const out = this.shell(`pidof -s ${pkg}`, { allowFail: true });
        return /^\d+$/.test(out) ? out : null;
    }

    async waitPid(pkg = PKG, timeoutMs = 20_000) {
        const deadline = Date.now() + timeoutMs;
        while (Date.now() < deadline) {
            const pid = this.pidOf(pkg);
            if (pid) return pid;
            await sleep(250);
        }
        throw new Error(`timed out waiting for PID of ${pkg}`);
    }

    screencap(destPath) {
        const png = this.run(["exec-out", "screencap", "-p"], { binary: true, timeout: 15_000 });
        if (png.length > 0) writeFileSync(destPath, png);
    }
}

async function httpJson(url, { method = "GET", body = null } = {}) {
    const res = await fetch(url, {
        method,
        headers: body !== null ? { "content-type": "application/json" } : undefined,
        body: body !== null ? JSON.stringify(body) : undefined,
    });
    const text = await res.text();
    let parsed = null;
    try {
        parsed = JSON.parse(text);
    } catch {
        parsed = text;
    }
    if (!res.ok) {
        throw new Error(`${method} ${url} -> HTTP ${res.status}: ${text}`);
    }
    return parsed;
}

function readLogcat(logcatPath) {
    return existsSync(logcatPath) ? readFileSync(logcatPath, "utf8") : "";
}

async function waitLogcatMatch(logcatPath, pattern, offset = 0, timeoutMs = 20_000) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
        const text = readLogcat(logcatPath).slice(offset);
        if (pattern.test(text)) return text;
        await sleep(250);
    }
    throw new Error(`timed out waiting for logcat match ${pattern}`);
}

async function attachAppCdp(adb, cdpPort, urlIncludes = null) {
    const pid = await adb.waitPid(PKG, 25_000);
    adb.run(["forward", `tcp:${cdpPort}`, `localabstract:webview_devtools_remote_${pid}`]);
    const conn = await connectToCdp({ port: cdpPort, urlIncludes, timeoutMs: 25_000 });
    return { ...conn, pid };
}

async function launcherFetch(client, path, { method = "GET", body = undefined } = {}) {
    const res = await client.evalJson(
        `(async () => {
            const p = new URLSearchParams(location.search);
            const tok = p.get("t") || p.get("token") || "";
            const headers = {};
            if (tok) headers.authorization = "Bearer " + tok;
            const body = ${body === undefined ? "undefined" : JSON.stringify(body)};
            if (body !== undefined) headers["content-type"] = "application/json";
            const r = await fetch(${JSON.stringify(path)}, {
                method: ${JSON.stringify(method)},
                headers,
                body: body === undefined ? undefined : JSON.stringify(body),
            });
            const text = await r.text();
            let json = null;
            try { json = JSON.parse(text); } catch {}
            return { ok: r.ok, status: r.status, text, json };
        })()`,
    );
    return res;
}

async function openRemoteTerminalFromLauncher(client, devserverId) {
    try {
        const res = await launcherFetch(
            client,
            `/api/library/devservers/${encodeURIComponent(devserverId)}/terminal`,
            { method: "POST" },
        );
        assert.ok(res.ok, `openDevserverTerminal failed: ${JSON.stringify(res)}`);
        return res;
    } catch (err) {
        if (!/Inspected target navigated or closed/.test(String(err))) {
            throw err;
        }
        return { ok: true, navigatedDuringFetch: true };
    }
}

async function waitUntil(fn, { timeoutMs = 20_000, pollMs = 300, label = "condition" } = {}) {
    const deadline = Date.now() + timeoutMs;
    let lastErr = null;
    while (Date.now() < deadline) {
        try {
            const val = await fn();
            if (val) return val;
            lastErr = null;
        } catch (err) {
            lastErr = err;
        }
        await sleep(pollMs);
    }
    throw new Error(`timed out waiting for ${label}: ${lastErr?.message ?? "false"}`);
}

function dumpUiXml(adb, tmpName = "u10-ui.xml") {
    return adb.shell(
        `uiautomator dump /data/local/tmp/${tmpName} >/dev/null 2>&1 && cat /data/local/tmp/${tmpName}`,
        { allowFail: true, timeout: 10_000 },
    );
}

function tapUiNode(adb, xml, labels) {
    if (!xml) return null;
    for (const label of labels) {
        const escaped = label.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
        const re = new RegExp(`(?:text|content-desc)="${escaped}"[^>]*bounds="\\[(\\d+),(\\d+)\\]\\[(\\d+),(\\d+)\\]"`);
        const m = re.exec(xml);
        if (m) {
            const x = Math.round((Number(m[1]) + Number(m[3])) / 2);
            const y = Math.round((Number(m[2]) + Number(m[4])) / 2);
            adb.shell(`input tap ${x} ${y}`, { allowFail: true });
            return { label, x, y };
        }
    }
    return null;
}

function dismissChromeFreIfPresent(adb, xml = null) {
    const dump = xml ?? dumpUiXml(adb, "fre-ui.xml");
    return Boolean(
        tapUiNode(adb, dump, [
            "Use without an account",
            "Accept &amp; continue",
            "Accept and continue",
            "No thanks",
            "No, thanks",
            "Got it",
        ]),
    );
}

function readWebViewBoundsPx(adb) {
    const xml = dumpUiXml(adb, "webview-bounds.xml");
    const nodeMatch = /<node\b[^>]*class="android\.webkit\.WebView"[^>]*>/.exec(xml);
    if (nodeMatch) {
        const tag = nodeMatch[0];
        const b = /bounds="\[(\d+),(\d+)\]\[(\d+),(\d+)\]"/.exec(tag);
        const f = /focused="(true|false)"/.exec(tag);
        if (b) {
            return {
                left: Number(b[1]),
                top: Number(b[2]),
                right: Number(b[3]),
                bottom: Number(b[4]),
                focused: f ? f[1] === "true" : null,
                source: "uiautomator",
            };
        }
    }
    return { left: 0, top: 128, right: 1080, bottom: 2337, focused: null, source: "fallback" };
}

function parseInputMethodState(dumpsysText) {
    const shownMatch = /mInputShown=(true|false)/.exec(dumpsysText);
    const inputTypeMatch = /inputType=0x([0-9a-fA-F]+)/.exec(dumpsysText);
    const rootViewMatch = /mCurRootView=([^\n]+)/.exec(dumpsysText);
    const servedViewMatch = /mServedView=([^\n]+)/.exec(dumpsysText);
    return {
        mInputShown: shownMatch ? shownMatch[1] === "true" : false,
        inputTypeHex: inputTypeMatch ? `0x${inputTypeMatch[1]}` : null,
        inputType: inputTypeMatch ? Number.parseInt(inputTypeMatch[1], 16) : null,
        mCurRootView: rootViewMatch ? rootViewMatch[1].trim() : null,
        mServedView: servedViewMatch ? servedViewMatch[1].trim() : null,
    };
}

function isMainActivityFocused(focusLine) {
    return /app\.chan\.android\/(?:app\.chan\.android)?\.MainActivity\b/.test(String(focusLine || ""));
}

function probeNativeFocusState(adb) {
    const winDump = adb.shell("dumpsys window 2>/dev/null | grep -E 'mCurrentFocus|mFocusedApp' | head -n 6", {
        allowFail: true,
    });
    const currentFocusMatch = /mCurrentFocus=([^\n]+)/.exec(winDump);
    const focusedAppMatch = /mFocusedApp=([^\n]+)/.exec(winDump);
    const im = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
    const topDump = adb.shell("dumpsys activity top 2>/dev/null | grep 'RustWebView' || true", { allowFail: true });
    const webViewLine = topDump.split(/\r?\n/).find((l) => l.includes("RustWebView"))?.trim() || null;
    return {
        mCurrentFocus: currentFocusMatch ? currentFocusMatch[1].trim() : null,
        mFocusedApp: focusedAppMatch ? focusedAppMatch[1].trim() : null,
        rustWebViewLine: webViewLine,
        im,
    };
}

async function probeViewportAndInsets(client) {
    return await client.evalJson(`(() => {
        const probe = document.createElement("div");
        probe.style.cssText = "position:fixed;visibility:hidden;pointer-events:none;"
            + "padding-top:env(safe-area-inset-top, 0px);"
            + "padding-right:env(safe-area-inset-right, 0px);"
            + "padding-bottom:env(safe-area-inset-bottom, 0px);"
            + "padding-left:env(safe-area-inset-left, 0px);";
        document.body.appendChild(probe);
        const cs = getComputedStyle(probe);
        const env = {
            top: cs.paddingTop,
            right: cs.paddingRight,
            bottom: cs.paddingBottom,
            left: cs.paddingLeft,
        };
        probe.remove();
        const rootCs = getComputedStyle(document.documentElement);
        return {
            ua: navigator.userAgent,
            dpr: window.devicePixelRatio,
            innerWidth: window.innerWidth,
            innerHeight: window.innerHeight,
            vvWidth: window.visualViewport ? window.visualViewport.width : null,
            vvHeight: window.visualViewport ? window.visualViewport.height : null,
            vvOffsetTop: window.visualViewport ? window.visualViewport.offsetTop : null,
            env,
            vvKeyboardInset: rootCs.getPropertyValue("--vv-keyboard-inset").trim(),
            hasFocus: document.hasFocus(),
        };
    })()`);
}

async function run() {
    const cfg = parseArgs(process.argv.slice(2));
    assert.ok(cfg.workDir, "--work-dir is required");
    const shotsDir = join(cfg.workDir, "screenshots");
    mkdirSync(shotsDir, { recursive: true });
    const verdictFile = join(cfg.workDir, "emu-verdicts.txt");
    const logcatPath = join(cfg.workDir, "logcat.txt");
    const probesFile = join(cfg.workDir, "dom-probes.json");
    const imeFile = join(cfg.workDir, "ime-observations.json");
    const ctrlBase = `http://127.0.0.1:${cfg.controlPort}`;
    const termBase = `https://localhost:${cfg.terminalPort}`;
    const adb = new Adb(cfg.adbBin, cfg.adbPort, cfg.serial);

    const probes = {};
    const imeObs = {};
    if (cfg.webBundleIdFile && existsSync(cfg.webBundleIdFile)) {
        const bundleId = JSON.parse(readFileSync(cfg.webBundleIdFile, "utf8"));
        probes.webBundleIdentity = bundleId;
        imeObs.webBundleIdentity = bundleId;
    }
    let failures = 0;

    function emitVerdict(name, ok, detail) {
        const line = `verdict tier4 ${name} ${ok ? "0 PASS" : "1 FAIL"} ${detail} (${cfg.sha})`;
        appendFileSync(verdictFile, line + "\n");
        console.log(line);
        if (!ok) failures += 1;
    }

    async function step(name, fn) {
        try {
            const detail = await fn();
            emitVerdict(name, true, detail ?? "ok");
            return true;
        } catch (err) {
            const msg = String(err?.message ?? err).replace(/\s+/g, " ").slice(0, 240);
            emitVerdict(name, false, msg);
            return false;
        }
    }

    let cdp = null;
    let launcherUrl = null;
    let primaryGatewayId = null;
    let devserverId = null;

    try {
        // Leg 1a: Cold boot, sandbox CHAN_HOME, proxy log confirmation.
        await step("emu-boot-sandbox-proxy", async () => {
            adb.shell(`am start -W -n ${MAIN_ACTIVITY}`);
            const conn = await attachAppCdp(adb, cfg.cdpPort);
            cdp = conn.client;
            await cdp.waitForCondition("document.readyState === 'complete' && document.body.innerText.length > 0", {
                label: "launcher render",
                timeoutMs: 25_000,
            });
            launcherUrl = await cdp.evalJson("location.href");
            const chanDir = adb.shell(`ls -d /data/user/0/${PKG}/files/.chan`);
            assert.equal(chanDir, `/data/user/0/${PKG}/files/.chan`, "missing sandbox .chan directory");
            const log = await waitLogcatMatch(logcatPath, /Android WebView proxy confirmed/, 0, 20_000);
            assert.ok(!log.includes("/var/tmp/chan-"), "logcat contains /var/tmp/chan- fallback warning");
            return `pid=${conn.pid} sandbox=${chanDir} proxy=confirmed`;
        });

        // Leg 1b: UA, launcher desktop-control hiding, native insets, open_external_url.
        await step("emu-launcher-insets-external-url", async () => {
            assert.ok(cdp, "CDP not connected");
            const vp = await probeViewportAndInsets(cdp);
            probes.launcherViewport = vp;
            assert.match(vp.ua, /Android/i, `expected Android UA, got ${vp.ua}`);
            assert.match(vp.ua, /;\s*wv\)/, `expected Android WebView UA (; wv)), got ${vp.ua}`);
            assert.equal(vp.env.top, "0px", `expected env top 0px, got ${vp.env.top}`);
            assert.equal(vp.env.bottom, "0px", `expected env bottom 0px, got ${vp.env.bottom}`);
            assert.equal(vp.env.left, "0px", `expected env left 0px, got ${vp.env.left}`);
            assert.equal(vp.env.right, "0px", `expected env right 0px, got ${vp.env.right}`);
            assert.ok(vp.innerHeight < 900 && vp.innerHeight > 600, `unexpected native-padded height: ${vp.innerHeight}`);

            const launcherDom = await cdp.evalJson(`(() => ({
                hasDeck: Boolean(document.querySelector(".launcher-surface.deck")),
                hasKeyBar: Boolean(document.querySelector(".key-bar")),
                hasLocalSlot: Boolean(document.querySelector('.slot[data-key="local"]')),
                hasNewLocalTerm: Boolean(document.querySelector('button[aria-label="New local terminal"]')),
                hasNewLocalWs: Boolean(document.querySelector('button[aria-label="New local workspace"]')),
                hasFileInput: Boolean(document.querySelector('input[type="file"]')),
                cardLabels: [...document.querySelectorAll('.slot[data-key]')].map((el) => el.getAttribute("data-key")),
            }))()`);
            probes.launcherDom = launcherDom;
            assert.equal(launcherDom.hasDeck, true, "Android launcher deck surface missing");
            assert.equal(launcherDom.hasKeyBar, false, "Android launcher must hide desktop KeyBar");
            assert.equal(launcherDom.hasLocalSlot, false, 'Android launcher must hide "This machine" local card');
            assert.equal(launcherDom.hasNewLocalTerm, false, 'Android launcher must hide "New local terminal"');
            assert.equal(launcherDom.hasNewLocalWs, false, 'Android launcher must hide "New local workspace"');
            assert.equal(launcherDom.hasFileInput, false, "Android launcher must not expose wg-quick file picker");

            const extRes = await cdp.evalJson(`(async () => {
                const invoke = window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke;
                if (typeof invoke !== "function") return { missingInvoke: true };
                const attempt = async (url) => {
                    try { await invoke("open_external_url", { url }); return { ok: true }; }
                    catch (e) { return { ok: false, err: String(e) }; }
                };
                const badFile = await attempt("file:///etc/hosts");
                const badJs = await attempt("javascript:alert(1)");
                const goodHttps = await attempt("https://localhost:${cfg.identityPort}/mobile/authorize/consent");
                return { badFile, badJs, goodHttps };
            })()`);
            probes.openExternalUrl = extRes;
            assert.ok(!extRes.missingInvoke, "__TAURI_INTERNALS__.invoke missing");
            assert.equal(extRes.badFile.ok, false, "open_external_url must reject file://");
            assert.equal(extRes.badJs.ok, false, "open_external_url must reject javascript:");
            assert.equal(extRes.goodHttps.ok, true, `open_external_url must accept https:// (${extRes.goodHttps.err})`);
            await sleep(500);
            adb.shell(`am start -W -n ${MAIN_ACTIVITY}`);
            await sleep(500);
            adb.screencap(join(shotsDir, "leg1-launcher.png"));
            return `ua=webview viewport=${vp.innerWidth}x${vp.innerHeight} env=0px external_url=verified`;
        });

        // Leg 2: Gateway PKCE S256 sign-in + AuthCallbackActivity + ChanKeystore custody + plaintext scan.
        await step("emu-gateway-pkce-keystore", async () => {
            assert.ok(cdp, "CDP not connected");
            const gwUrl = `https://localhost:${cfg.identityPort}`;
            const added = await launcherFetch(cdp, "/api/library/gateways", {
                method: "POST",
                body: { url: gwUrl, label: "U10 Gateway" },
            });
            assert.ok(added.ok && added.json?.id, `addGateway failed: ${JSON.stringify(added)}`);
            primaryGatewayId = added.json.id;

            const genKey = await launcherFetch(
                cdp,
                `/api/library/gateways/${encodeURIComponent(primaryGatewayId)}/wireguard-key`,
                { method: "POST" },
            );
            const tlsLines = readLogcat(logcatPath)
                .split(/\r?\n/)
                .filter((line) => line.includes("chan_tls"));
            const sysMatch = tlsLines.map((l) => /\bsystem=(\d+)/.exec(l)).find(Boolean);
            const bunMatch = tlsLines.map((l) => /\bbundled=(\d+)/.exec(l)).find(Boolean);
            probes.chanTlsInit = {
                lines: tlsLines,
                systemRoots: sysMatch ? Number(sysMatch[1]) : null,
                bundledRoots: bunMatch ? Number(bunMatch[1]) : null,
                warnings: tlsLines.filter((l) => /\bWARN\b/.test(l)),
                note:
                    sysMatch === undefined
                        ? "default_log_filter() filters chan_tls INFO; private-CA HTTPS discovery success plus zero chan_tls WARN proves Android system store trust"
                        : null,
            };
            assert.ok(
                genKey.ok && genKey.json?.wireguard_public_key,
                `generateWireguardKey failed: ${JSON.stringify(genKey)} (chan_tls_warnings=${JSON.stringify(probes.chanTlsInit.warnings)})`,
            );
            assert.equal(
                probes.chanTlsInit.warnings.length,
                0,
                `chan-tls logged loader warnings: ${JSON.stringify(probes.chanTlsInit.warnings)}`,
            );
            if (probes.chanTlsInit.systemRoots !== null) {
                assert.ok(
                    probes.chanTlsInit.systemRoots > 0,
                    `chan-tls reported system=0 roots (warnings=${JSON.stringify(probes.chanTlsInit.warnings)})`,
                );
            }
            const clientPubKey = genKey.json.wireguard_public_key;

            const cfgRaw = adb.shell(`cat /data/user/0/${PKG}/files/.chan/desktop/config.json`);
            const cfgDoc = JSON.parse(cfgRaw);
            const cfgGw = (cfgDoc.gateways || []).find((x) => x.id === primaryGatewayId);
            assert.equal(
                cfgGw?.wireguard_public_key,
                clientPubKey,
                "desktop/config.json wireguard_public_key mismatch",
            );

            const wgInfo = await httpJson(`${ctrlBase}/_test/start-wg-peer`, {
                method: "POST",
                body: { client_public_key: clientPubKey },
            });
            probes.wgPeer = wgInfo;

            const connRes = await launcherFetch(cdp, `/api/library/gateways/${encodeURIComponent(primaryGatewayId)}/connect`, {
                method: "POST",
            });
            assert.ok(connRes.ok, `connectGateway failed: ${JSON.stringify(connRes)}`);

            const authState = await waitUntil(
                async () => {
                    const st = await httpJson(`${ctrlBase}/_test/state`);
                    if (st.latestConsentId) return st;
                    dismissChromeFreIfPresent(adb);
                    return null;
                },
                { label: "gateway /mobile/authorize hit", timeoutMs: 35_000, pollMs: 600 },
            );
            assert.equal(authState.latestAuthorize.code_challenge_method, "S256");
            assert.equal(authState.latestAuthorize.redirect_uri, "chan://auth/callback");
            assert.ok(authState.latestAuthorize.label.startsWith("chan-android"), "authorize label must start with chan-android");
            assert.equal(
                authState.latestAuthorize.wireguard_public_key,
                clientPubKey,
                "authorize request must carry generated wireguard_public_key",
            );

            const confirmed = await httpJson(`${ctrlBase}/_test/confirm-latest`, { method: "POST" });
            adb.shell(`am start -a android.intent.action.VIEW -d '${confirmed.callbackUrl}' ${AUTH_ACTIVITY}`);

            const roster = await waitUntil(
                async () => {
                    const g = await launcherFetch(cdp, "/api/library/gateways");
                    const gwRow = Array.isArray(g.json) ? g.json.find((x) => x.id === primaryGatewayId) : null;
                    if (!gwRow || gwRow.status !== "connected") return null;
                    const r = await launcherFetch(cdp, "/api/library/devservers");
                    if (!r.ok || !Array.isArray(r.json)) return null;
                    return r.json.find((d) => d.label === "e2e-box" && d.gateway_id === primaryGatewayId) || null;
                },
                { label: "connected gateway and devserver roster e2e-box", timeoutMs: 25_000 },
            );
            devserverId = roster.id;
            probes.rosterDevserver = roster;
            adb.screencap(join(shotsDir, "leg2-connected-roster.png"));

            const patXml = adb.shell(`cat /data/user/0/${PKG}/shared_prefs/chan.gateway.pat.v1.xml`);
            assert.match(patXml, /chan\.pat\.v1\./, "missing chan.pat.v1.* keystore entry");

            const finalState = await httpJson(`${ctrlBase}/_test/state`);
            assert.ok(finalState.issuedTokens.length > 0, "no PAT token issued");
            for (const tok of finalState.issuedTokens) {
                const hits = adb.shell(`grep -rn '${tok}' /data/user/0/${PKG}/ 2>/dev/null || true`, { allowFail: true });
                assert.equal(hits, "", `plaintext PAT leaked inside app sandbox: ${hits}`);
            }
            return `gateway=${primaryGatewayId} devserver=${devserverId} chan_tls_warn=${probes.chanTlsInit?.warnings?.length ?? 0} chan_tls_system=${probes.chanTlsInit?.systemRoots ?? "info-filtered"} pat_plaintext_hits=0`;
        });

        // Leg 3: Force-stop relaunch reconnects from ChanKeystore without browser sign-in.
        // Switch discovery from [p1, p2] to [p1] before relaunch so startup discovery
        // retires p2 cleanly while retaining *.p2.localtest.me as a protected destination
        // for the fail-closed check in Leg 5.
        await step("emu-relaunch-reconnect", async () => {
            const beforeState = await httpJson(`${ctrlBase}/_test/state`);
            const authCountBefore = beforeState.ledger.authorizeCalls.length;
            const discCountBefore = beforeState.ledger.discoveryCalls.length;
            await httpJson(`${ctrlBase}/_test/fault`, { method: "POST", body: { ingressMode: "p1-only" } });
            cdp?.close();
            cdp = null;
            adb.shell(`am force-stop ${PKG}`);
            await sleep(500);
            adb.shell(`am start -W -n ${MAIN_ACTIVITY}`);
            const conn = await attachAppCdp(adb, cfg.cdpPort);
            cdp = conn.client;
            await cdp.waitForCondition('location.hostname === "127.0.0.1"', {
                label: "relaunch loopback launcher",
                timeoutMs: 20_000,
            });
            launcherUrl = await cdp.evalJson("location.href");

            await waitUntil(
                async () => {
                    const g = await launcherFetch(cdp, "/api/library/gateways");
                    const gwRow = Array.isArray(g.json) ? g.json.find((x) => x.id === primaryGatewayId) : null;
                    if (!gwRow || gwRow.status !== "connected") return null;
                    const r = await launcherFetch(cdp, "/api/library/devservers");
                    return (
                        r.ok &&
                        Array.isArray(r.json) &&
                        r.json.some((d) => d.label === "e2e-box" && d.gateway_id === primaryGatewayId)
                    );
                },
                { label: "relaunch automatic reconnect", timeoutMs: 25_000 },
            );
            const afterState = await httpJson(`${ctrlBase}/_test/state`);
            assert.equal(
                afterState.ledger.authorizeCalls.length,
                authCountBefore,
                "relaunch should reconnect from ChanKeystore without new browser sign-in",
            );
            assert.ok(
                afterState.ledger.discoveryCalls.length > discCountBefore,
                "relaunch should re-read gateway discovery to reconcile active ingresses",
            );
            return `relaunch_pid=${conn.pid} authorize_delta=0 discovery_delta=${afterState.ledger.discoveryCalls.length - discCountBefore}`;
        });

        // Leg 4a: Custom Tab dismissal cancellation (250ms grace window).
        let secondGwId = null;
        await step("emu-oauth-dismiss-cancel", async () => {
            assert.ok(cdp, "CDP not connected");
            assert.ok(cfg.identityPort2 > 0, "--identity-port-2 is required for distinct Leg 4 origin");
            const added = await launcherFetch(cdp, "/api/library/gateways", {
                method: "POST",
                body: { url: `https://localhost:${cfg.identityPort2}`, label: "Dismiss GW" },
            });
            assert.ok(added.ok && added.json?.id, `add second gateway failed: ${JSON.stringify(added)}`);
            secondGwId = added.json.id;

            const prevCount = (await httpJson(`${ctrlBase}/_test/state`)).ledger.authorizeCalls.length;
            await launcherFetch(cdp, `/api/library/gateways/${encodeURIComponent(secondGwId)}/connect`, { method: "POST" });
            await waitUntil(
                async () => (await httpJson(`${ctrlBase}/_test/state`)).ledger.authorizeCalls.length > prevCount,
                { label: "second gateway authorize", timeoutMs: 20_000 },
            );
            await sleep(600);
            adb.shell("input keyevent KEYCODE_BACK");
            await sleep(300);
            adb.shell(`am start -W -n ${MAIN_ACTIVITY}`);

            const gwRow = await waitUntil(
                async () => {
                    const r = await launcherFetch(cdp, "/api/library/gateways");
                    const row = (r.json || []).find((g) => g.id === secondGwId);
                    if (
                        row &&
                        !row.pending_signin &&
                        row.status !== "connecting" &&
                        /cancel/i.test(String(row.last_error || ""))
                    ) {
                        return row;
                    }
                    return null;
                },
                { label: "cancelled sign-in state", timeoutMs: 15_000 },
            );
            return `status=${gwRow.status} last_error=${gwRow.last_error}`;
        });

        // Leg 4b: Process death during browser sign-in leg (expected: in-memory attempt lost; late callback not delivered).
        await step("emu-process-death-signin", async () => {
            assert.ok(cdp && secondGwId, "second gateway missing");
            const beforeState = await httpJson(`${ctrlBase}/_test/state`);
            const prevAuth = beforeState.ledger.authorizeCalls.length;
            const prevRedeem = beforeState.ledger.redeemCalls.length;

            await launcherFetch(cdp, `/api/library/gateways/${encodeURIComponent(secondGwId)}/connect`, { method: "POST" });
            await waitUntil(
                async () => (await httpJson(`${ctrlBase}/_test/state`)).ledger.authorizeCalls.length > prevAuth,
                { label: "process-death gateway authorize", timeoutMs: 20_000 },
            );
            const confirmed = await httpJson(`${ctrlBase}/_test/confirm-latest`, { method: "POST" });

            // Kill process while browser sign-in leg is active.
            cdp.close();
            cdp = null;
            adb.shell(`am force-stop ${PKG}`);
            await sleep(500);

            // Deliver callback on cold start; expected contract: attempt is lost, callback not delivered.
            adb.shell(`am start -a android.intent.action.VIEW -d '${confirmed.callbackUrl}' ${AUTH_ACTIVITY}`);
            const conn = await attachAppCdp(adb, cfg.cdpPort);
            cdp = conn.client;
            await cdp.waitForCondition('location.hostname === "127.0.0.1"', {
                label: "cold-start loopback launcher after process death",
                timeoutMs: 20_000,
            });
            launcherUrl = await cdp.evalJson("location.href");
            await sleep(2_000);

            const afterState = await httpJson(`${ctrlBase}/_test/state`);
            assert.equal(
                afterState.ledger.redeemCalls.length,
                prevRedeem,
                "late callback after process death must NOT be redeemed",
            );
            const gws = await launcherFetch(cdp, "/api/library/gateways");
            const row = (gws.json || []).find((g) => g.id === secondGwId);
            assert.ok(row && row.status !== "connected", `killed attempt must not connect (got ${row?.status})`);

            // Confirm a fresh explicit Connect on that same gateway still succeeds cleanly.
            const freshAuthBefore = (await httpJson(`${ctrlBase}/_test/state`)).ledger.authorizeCalls.length;
            await launcherFetch(cdp, `/api/library/gateways/${encodeURIComponent(secondGwId)}/connect`, { method: "POST" });
            await waitUntil(
                async () => (await httpJson(`${ctrlBase}/_test/state`)).ledger.authorizeCalls.length > freshAuthBefore,
                { label: "fresh reconnect authorize after process death", timeoutMs: 20_000 },
            );
            const freshConfirmed = await httpJson(`${ctrlBase}/_test/confirm-latest`, { method: "POST" });
            adb.shell(`am start -a android.intent.action.VIEW -d '${freshConfirmed.callbackUrl}' ${AUTH_ACTIVITY}`);
            await waitUntil(
                async () => {
                    const r = await launcherFetch(cdp, "/api/library/gateways");
                    const g = (r.json || []).find((x) => x.id === secondGwId);
                    return g && g.status === "connected" ? g : null;
                },
                { label: "fresh explicit Connect after process death", timeoutMs: 20_000 },
            );

            await launcherFetch(cdp, `/api/library/gateways/${encodeURIComponent(secondGwId)}`, { method: "DELETE" });
            secondGwId = null;
            return "process_death_attempt_lost=true late_callback_redeem_delta=0 fresh_connect_recovered=true";
        });

        // Leg 5: WireGuard ProxyController + __Host- cookies + fail-closed probe.
        await step("emu-wireguard-cookies-fail-closed", async () => {
            assert.ok(cdp && devserverId, "devserver missing");
            const connDs = await launcherFetch(cdp, `/api/library/devservers/${encodeURIComponent(devserverId)}/connect`, {
                method: "POST",
            });
            assert.ok(connDs.ok, `connectDevserver failed: ${JSON.stringify(connDs)}`);
            await waitUntil(
                async () => {
                    const r = await launcherFetch(cdp, "/api/library/devservers");
                    return (
                        r.ok &&
                        Array.isArray(r.json) &&
                        r.json.some((d) => d.id === devserverId && d.status === "connected")
                    );
                },
                { label: "devserver status=connected over WireGuard", timeoutMs: 25_000 },
            );
            await openRemoteTerminalFromLauncher(cdp, devserverId);

            await cdp.waitForCondition(
                'location.hostname.endsWith(".p1.localtest.me") && Boolean(document.getElementById("tenant-heading"))',
                { label: "remote tenant page render over WireGuard", timeoutMs: 25_000 },
            );
            adb.screencap(join(shotsDir, "leg5-remote-tenant.png"));

            const state = await httpJson(`${ctrlBase}/_test/state`);
            assert.ok(state.ledger.tenantWgHits > 0, `expected WireGuard tenant arrival hits > 0, got ${state.ledger.tenantWgHits}`);
            assert.equal(state.ledger.tenantDirectHits, 0, "tenant received direct non-WireGuard hit");
            const lastNav = state.ledger.navigations[state.ledger.navigations.length - 1];
            assert.ok(lastNav && lastNav.hasHostGateCookie && lastNav.hasHostCsrfCookie, "missing __Host- cookies on remote nav");

            // Control fetch: an unprotected host resolving to 127.0.0.1 on the reversed
            // tenantPort must succeed over mode: "no-cors" and reach tenantDirectServer,
            // proving the direct network path and TLS trust work for non-protected hosts.
            const controlHitsBefore = state.ledger.directControlHits;
            const controlUrl = `https://public.localtest.me:${cfg.tenantPort}/_probe/direct-control`;
            const controlProbe = await cdp.evalJson(`(async () => {
                try {
                    const r = await fetch(${JSON.stringify(controlUrl)}, { mode: "no-cors" });
                    return { ok: true, type: r.type, status: r.status };
                } catch (e) {
                    return { ok: false, err: String(e) };
                }
            })()`);
            const afterControlState = await httpJson(`${ctrlBase}/_test/state`);
            const controlHitsDelta = afterControlState.ledger.directControlHits - controlHitsBefore;

            // Fail-closed fetch: denied.p2.localtest.me resolves to 127.0.0.1 and is directly
            // reachable on the same reversed tenantPort with a valid SAN cert, but p2 was
            // retired while *.p2.localtest.me remains protected in ConnectProxy.
            const deniedUrl = `https://denied.p2.localtest.me:${cfg.tenantPort}/probe`;
            const deniedProbe = await cdp.evalJson(`(async () => {
                try {
                    const r = await fetch(${JSON.stringify(deniedUrl)}, { mode: "no-cors" });
                    return { ok: true, type: r.type, status: r.status };
                } catch (e) {
                    return { ok: false, err: String(e) };
                }
            })()`);
            const afterDeniedState = await httpJson(`${ctrlBase}/_test/state`);
            probes.leg5FailClosed = {
                controlUrl,
                controlProbe,
                controlHitsDelta,
                deniedUrl,
                deniedProbe,
                tenantWgHits: afterDeniedState.ledger.tenantWgHits,
                tenantDirectHits: afterDeniedState.ledger.tenantDirectHits,
            };
            assert.equal(
                controlProbe.ok,
                true,
                `direct-path control fetch failed (${JSON.stringify(controlProbe)})`,
            );
            assert.equal(
                controlHitsDelta,
                1,
                `direct-path control fetch did not reach tenantDirectServer (delta=${controlHitsDelta})`,
            );
            assert.equal(
                deniedProbe.ok,
                false,
                `protected unrouted destination ${deniedUrl} must fail closed (${JSON.stringify(deniedProbe)})`,
            );
            assert.equal(
                afterDeniedState.ledger.tenantDirectHits,
                0,
                `protected unrouted destination leaked a direct hit (${afterDeniedState.ledger.tenantDirectHits})`,
            );
            return `url=${lastNav.path} host_cookies=true wg_hits=${afterDeniedState.ledger.tenantWgHits} direct_hits=0 control_ok=true protected_unrouted_denied=true`;
        });

        // Leg 6: Strengthened System Back detectors (ReviewA7 F1 + followup 4).
        await step("emu-back-navigation", async () => {
            assert.ok(cdp && devserverId, "CDP not connected on remote tenant");
            // Case A: Back from remote window -> Page.getNavigationHistory has no forward entry + nativeBack log.
            const logOffA = readLogcat(logcatPath).length;
            adb.shell("input keyevent KEYCODE_BACK");
            await cdp.waitForCondition('location.hostname === "127.0.0.1"', {
                label: "return to loopback Computers via Back",
                timeoutMs: 15_000,
            });
            const histA = await cdp.getNavigationHistory();
            probes.backHistoryA = histA;
            assert.equal(
                histA.currentIndex,
                histA.entries.length - 1,
                `remote Back left forward history entry (index=${histA.currentIndex} len=${histA.entries.length})`,
            );
            await waitLogcatMatch(logcatPath, /Android nativeBack: navigate to launcher/, logOffA, 10_000);

            // Case B: Open remote again, return via real in-page Computers control, then Back backgrounds task.
            await openRemoteTerminalFromLauncher(cdp, devserverId);
            await cdp.waitForCondition(
                'location.hostname.endsWith(".p1.localtest.me") && Boolean(document.getElementById("return-computers"))',
                { label: "remote tenant page for in-page return", timeoutMs: 20_000 },
            );
            await cdp.evalJson('setTimeout(() => document.getElementById("return-computers").click(), 0); true');
            await cdp.waitForCondition('location.hostname === "127.0.0.1"', {
                label: "in-page Computers return",
                timeoutMs: 15_000,
            });

            const pidBefore = adb.pidOf(PKG);
            const logOffB = readLogcat(logcatPath).length;
            adb.shell("input keyevent KEYCODE_BACK");
            await waitLogcatMatch(logcatPath, /Android nativeBack: background launcher/, logOffB, 10_000);
            const bgLogSlice = await waitLogcatMatch(
                logcatPath,
                /ActivityTaskManager.*moveTaskToBack:.*app\.chan\.android/,
                logOffB,
                10_000,
            );
            const moveTaskToBackLine =
                bgLogSlice
                    .split(/\r?\n/)
                    .find((l) => /ActivityTaskManager.*moveTaskToBack:.*app\.chan\.android/.test(l))
                    ?.trim() ?? null;
            await sleep(700);
            const pidAfter = adb.pidOf(PKG);
            assert.equal(pidAfter, pidBefore, "Back on Computers must keep process alive via moveTaskToBack(true)");
            const bgFocus = probeNativeFocusState(adb);
            const topDump = adb.shell("dumpsys activity activities 2>/dev/null | grep -E 'topResumedActivity|mResumedActivity' | head -n 3", {
                allowFail: true,
            });
            probes.backBgEvidence = {
                moveTaskToBackLine,
                mCurrentFocus: bgFocus.mCurrentFocus,
                topDump,
            };
            assert.ok(Boolean(moveTaskToBackLine), "missing ActivityTaskManager moveTaskToBack logcat evidence");
            assert.ok(
                Boolean(bgFocus.mCurrentFocus) && !isMainActivityFocused(bgFocus.mCurrentFocus),
                `MainActivity must yield window focus on background (mCurrentFocus=${JSON.stringify(bgFocus.mCurrentFocus)}, top=${JSON.stringify(topDump)})`,
            );
            if (topDump.length > 0) {
                assert.ok(!isMainActivityFocused(topDump), `MainActivity should be backgrounded (top=${topDump})`);
            }
            const histBg = await cdp.getNavigationHistory();
            probes.backBgHistory = histBg;
            const bgEntryUrl = histBg.entries[histBg.currentIndex]?.url ?? "";
            assert.match(bgEntryUrl, /^http:\/\/127\.0\.0\.1:/, `Back on Computers must stay on loopback (${bgEntryUrl})`);
            const urlWhileBg = await cdp.evalJson("location.href");
            assert.match(urlWhileBg, /^http:\/\/127\.0\.0\.1:/, `Back on Computers must not reload remote (${urlWhileBg})`);

            // Case C: Stop/start resume keeps Back priority ahead of Tauri AppPlugin.
            adb.shell(`am start -W -n ${MAIN_ACTIVITY}`);
            await waitUntil(
                async () => isMainActivityFocused(probeNativeFocusState(adb).mCurrentFocus),
                { label: "MainActivity foreground focus after stop/start resume", timeoutMs: 12_000 },
            );
            await sleep(1_000);
            await waitUntil(
                async () => {
                    await openRemoteTerminalFromLauncher(cdp, devserverId);
                    return true;
                },
                { label: "open remote tenant after stop/start resume", timeoutMs: 15_000, pollMs: 500 },
            );
            await cdp.waitForCondition('location.hostname.endsWith(".p1.localtest.me")', {
                label: "remote tenant after resume",
                timeoutMs: 20_000,
            });
            const logOffC = readLogcat(logcatPath).length;
            adb.shell("input keyevent KEYCODE_BACK");
            await cdp.waitForCondition('location.hostname === "127.0.0.1"', {
                label: "Back after stop/start resume",
                timeoutMs: 15_000,
            });
            const histC = await cdp.getNavigationHistory();
            probes.backHistoryC = histC;
            assert.equal(histC.currentIndex, histC.entries.length - 1, "Back after stop/start left forward entry");
            await waitLogcatMatch(logcatPath, /Android nativeBack: navigate to launcher/, logOffC, 10_000);
            return `caseA_idx=${histA.currentIndex}/${histA.entries.length} caseB_bg_pid=${pidAfter} caseC_idx=${histC.currentIndex}/${histC.entries.length}`;
        });

        // Leg 7a: WebView 124 keyboard visibility (native resize, zero vv overlap, prompt + MobileTerminalBar clear).
        // Kept independent of earlier gateway/Back outcomes: foregrounds MainActivity, confirms focused window,
        // reattaches CDP if needed, and records pre-tap and post-tap native/DOM/IME/bar observations.
        await step("emu-keyboard-visibility", async () => {
            adb.shell(`am start -W -n ${MAIN_ACTIVITY}`);
            await sleep(400);
            if (!cdp) {
                const conn = await attachAppCdp(adb, cfg.cdpPort);
                cdp = conn.client;
            } else {
                try {
                    await cdp.evalJson("1");
                } catch {
                    cdp.close();
                    const conn = await attachAppCdp(adb, cfg.cdpPort);
                    cdp = conn.client;
                }
            }
            const focusWin = await waitUntil(
                async () => {
                    const st = probeNativeFocusState(adb);
                    return isMainActivityFocused(st.mCurrentFocus) ? st : null;
                },
                { label: "MainActivity focused window before terminal tap", timeoutMs: 10_000 },
            );

            const termUrl = `${termBase}/?kind=terminal&w=w-u10&h=0123456789abcdef0123456789abcdef`;
            await cdp.navigate(termUrl, 25_000);
            await cdp.waitForCondition(
                'Boolean(document.querySelector("canvas")) && Boolean(document.querySelector("textarea"))',
                { label: "terminal canvas and textarea mount", timeoutMs: 25_000 },
            );
            await sleep(800);
            const initialMountNative = probeNativeFocusState(adb);
            const initialMountViewport = await probeViewportAndInsets(cdp);
            probes.terminalInitialOnMount = {
                native: initialMountNative,
                viewport: initialMountViewport,
            };
            if (initialMountNative.im.mInputShown) {
                // TerminalTab auto-focused on mount on the focused RustWebView; dismiss once
                // so the closed-vs-open screenshot pair proves tap-to-open from a closed IME.
                adb.shell("input keyevent KEYCODE_BACK");
                await waitUntil(
                    async () => {
                        const im = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
                        const vp = await probeViewportAndInsets(cdp);
                        return !im.mInputShown && vp.innerHeight > 700 ? true : null;
                    },
                    { label: "initial auto-opened IME dismiss before closed baseline", timeoutMs: 10_000 },
                );
                await sleep(400);
            }
            await cdp.evalJson(`(() => {
                window.__u10FocusIn = [];
                document.addEventListener("focusin", (ev) => {
                    window.__u10FocusIn.push(ev.target && ev.target.tagName ? ev.target.tagName : "unknown");
                }, true);
                return true;
            })()`);

            const closed = await probeViewportAndInsets(cdp);
            const webViewBounds = readWebViewBoundsPx(adb);
            const preTapNative = probeNativeFocusState(adb);
            const preTapDom = await cdp.evalJson(`({
                hasFocus: document.hasFocus(),
                activeTag: document.activeElement?.tagName ?? null,
                barMounted: Boolean(document.querySelector(".mobile-terminal-bar")),
            })`);
            probes.terminalClosed = closed;
            probes.terminalPreTap = {
                foregroundCheck: focusWin.mCurrentFocus,
                webViewBounds,
                native: preTapNative,
                dom: preTapDom,
            };
            adb.screencap(join(shotsDir, "leg7a-terminal-kbd-closed.png"));

            // Tap terminal canvas via real Android input tap using WebView screen origin (left, top) and DPR.
            const tapCoords = await cdp.evalJson(`(() => {
                const c = document.querySelector("canvas");
                const r = c.getBoundingClientRect();
                const dpr = window.devicePixelRatio || 1;
                return {
                    cssLeft: r.left,
                    cssTop: r.top,
                    cssWidth: r.width,
                    cssHeight: r.height,
                    dpr,
                    dx: Math.round((r.left + r.width / 2) * dpr),
                    dy: Math.round((r.top + Math.min(r.height / 3, 120)) * dpr),
                };
            })()`);
            const tapX = webViewBounds.left + tapCoords.dx;
            const tapY = webViewBounds.top + tapCoords.dy;
            probes.terminalTap = { webViewBounds, tapCoords, x: tapX, y: tapY };
            adb.shell(`input tap ${tapX} ${tapY}`);

            let imState = null;
            try {
                imState = await waitUntil(
                    async () => {
                        const st = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
                        if (!st.mInputShown) return null;
                        const vp = await probeViewportAndInsets(cdp);
                        return vp.innerHeight < closed.innerHeight - 150 ? st : null;
                    },
                    { label: "Gboard mInputShown=true and native IME shrink", timeoutMs: 15_000 },
                );
            } catch {
                imState = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
            }
            await sleep(600);
            const postTapNative = probeNativeFocusState(adb);
            const open = await probeViewportAndInsets(cdp);
            const layout = await cdp.evalJson(`(() => {
                const canvas = document.querySelector("canvas");
                const bar = document.querySelector(".mobile-terminal-bar");
                const cr = canvas ? canvas.getBoundingClientRect() : null;
                const br = bar ? bar.getBoundingClientRect() : null;
                return {
                    innerHeight: window.innerHeight,
                    hasFocus: document.hasFocus(),
                    activeTag: document.activeElement?.tagName ?? null,
                    focusInEvents: window.__u10FocusIn || [],
                    barMounted: Boolean(bar),
                    canvasRect: cr ? { top: cr.top, bottom: cr.bottom, height: cr.height } : null,
                    barRect: br ? { top: br.top, bottom: br.bottom, height: br.height } : null,
                };
            })()`);
            probes.terminalOpen = { imState, native: postTapNative, open, layout };
            adb.screencap(join(shotsDir, "leg7a-terminal-kbd-open.png"));

            assert.equal(imState.mInputShown, true, `Gboard did not open (mInputShown=false, served=${postTapNative.im.mServedView})`);
            assert.ok(
                open.innerHeight < closed.innerHeight - 150,
                `expected native IME shrink from ${closed.innerHeight}, got ${open.innerHeight}`,
            );
            assert.ok(
                Math.abs(open.innerHeight - (open.vvHeight ?? open.innerHeight)) <= 2,
                `layout and visual viewport must shrink together (inner=${open.innerHeight} vv=${open.vvHeight})`,
            );
            assert.ok(
                open.vvKeyboardInset === "" || open.vvKeyboardInset === "0px",
                `expected --vv-keyboard-inset 0px on native IME resize, got ${JSON.stringify(open.vvKeyboardInset)}`,
            );
            assert.ok(
                layout.canvasRect && layout.canvasRect.height > 40 && layout.canvasRect.bottom <= open.innerHeight + 2,
                `terminal canvas occluded: ${JSON.stringify(layout.canvasRect)} vs innerHeight=${open.innerHeight}`,
            );
            assert.ok(
                layout.barRect && layout.barRect.height > 20 && layout.barRect.bottom <= open.innerHeight + 2,
                `MobileTerminalBar occluded or unmounted: ${JSON.stringify(layout.barRect)} hasFocus=${layout.hasFocus} active=${layout.activeTag} focusin=${JSON.stringify(layout.focusInEvents)} vs innerHeight=${open.innerHeight}`,
            );

            // Dismiss keyboard and confirm viewport restores cleanly.
            adb.shell("input keyevent KEYCODE_BACK");
            const restored = await waitUntil(
                async () => {
                    const cur = await probeViewportAndInsets(cdp);
                    return Math.abs(cur.innerHeight - closed.innerHeight) <= 2 ? cur : null;
                },
                { label: "viewport restore after IME dismiss", timeoutMs: 12_000 },
            );
            probes.terminalRestored = restored;
            return `closed=${closed.innerHeight} open=${open.innerHeight} restored=${restored.innerHeight} vv_inset=${open.vvKeyboardInset || "0px"} inputType=${imState.inputTypeHex} bar=mounted`;
        });

        // Leg 7b: Live WebView 124 IME byte capture (Gboard taps + CDP O2/O3/O5/O7/O8/O9/O11 + N3 observation).
        await step("emu-ime-byte-capture", async () => {
            assert.ok(cdp, "CDP not connected");
            const setMarker = (name) =>
                cdp.evalJson(
                    `fetch("/_test/marker", { method: "POST", headers: {"content-type":"application/json"}, body: JSON.stringify({ case: ${JSON.stringify(name)} }) }).then(r => r.ok)`,
                );

            // Install a non-intrusive DOM event observer so raw WebView 124 composition/input
            // events are recorded alongside server-side PTY stdin bytes.
            await cdp.evalJson(`(() => {
                window.__u10ImeLog = [];
                const logEv = (ev) => {
                    if (window.__u10ImeLog.length > 500) return;
                    window.__u10ImeLog.push({
                        t: ev.type,
                        it: ev.inputType || null,
                        d: ev.data ?? null,
                        k: ev.key ?? null,
                        tag: ev.target && ev.target.tagName ? ev.target.tagName : null,
                        val: ev.target && typeof ev.target.value === "string" ? ev.target.value : null,
                    });
                };
                for (const name of ["compositionstart", "compositionupdate", "compositionend", "beforeinput", "input", "keydown"]) {
                    document.addEventListener(name, logEv, true);
                }
                return true;
            })()`);

            const focusTextarea = () =>
                cdp.evalJson(`(() => {
                    const visible = [...document.querySelectorAll("textarea")].find((el) => {
                        const cs = getComputedStyle(el);
                        if (cs.visibility === "hidden" || cs.display === "none") return false;
                        const r = el.getBoundingClientRect();
                        return r.width > 0 || r.height > 0;
                    });
                    const ta = visible || document.querySelector("textarea");
                    if (ta) ta.focus();
                    return document.activeElement?.tagName;
                })()`);
            const clickBarButton = (key) =>
                cdp.evalJson(`(async () => {
                    const sel = '.mobile-terminal-bar button[data-mobile-key="' + ${JSON.stringify(key.toLowerCase())} + '"]';
                    const b = [...document.querySelectorAll(sel)].find((el) => {
                        const cs = getComputedStyle(el);
                        return cs.visibility !== "hidden" && cs.display !== "none";
                    }) || document.querySelector(sel);
                    if (!b) throw new Error("missing mobile bar button: " + ${JSON.stringify(key)});
                    b.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, cancelable: true, pointerType: "touch" }));
                    b.click();
                    await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
                    return b.getAttribute("data-latch-mode") || "clicked";
                })()`);

            // Real Gboard soft-keyboard tap by screen coordinates (never adb input text).
            // Leg 7a dismissed Gboard at the end of its closed-open-restored cycle, so
            // explicitly re-open Gboard by tapping the terminal canvas and confirm
            // mInputShown=true before tapping the 'g' key and Spacebar to commit.
            const ptyLogPath = join(cfg.workDir, "pty-bytes.jsonl");
            const closedHeight = probes.terminalClosed?.innerHeight ?? 842;
            const webViewBounds = probes.terminalPreTap?.webViewBounds ?? readWebViewBoundsPx(adb);
            let imBeforeTap = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
            if (!imBeforeTap.mInputShown) {
                assert.ok(probes.terminalTap, "terminal tap coordinates missing from keyboard visibility leg");
                adb.shell(`input tap ${probes.terminalTap.x} ${probes.terminalTap.y}`);
                imBeforeTap = await waitUntil(
                    async () => {
                        const st = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
                        if (!st.mInputShown) return null;
                        const vp = await probeViewportAndInsets(cdp);
                        return vp.innerHeight < closedHeight - 150 ? st : null;
                    },
                    { label: "Gboard open before real key tap", timeoutMs: 12_000 },
                );
                await sleep(400);
            }
            const gboardOpenVp = await probeViewportAndInsets(cdp);
            adb.screencap(join(shotsDir, "leg7b-gboard-open.png"));
            const dpr = gboardOpenVp.dpr || 2.625;
            const kbdTop = webViewBounds.top + Math.round(gboardOpenVp.innerHeight * dpr);
            const kbdHeight = Math.max(400, webViewBounds.bottom - kbdTop);
            const screenW = Math.max(webViewBounds.right, 1080);
            // Measured on the API 35 portrait Gboard QWERTY layout (1080x2400):
            // 'g' center sits at x=50%, y=42.7% of keyboard height; Spacebar at x=55%, y=80.8%.
            const gKey = { x: Math.round(screenW * 0.5), y: Math.round(kbdTop + kbdHeight * 0.427) };
            const spaceKey = { x: Math.round(screenW * 0.55), y: Math.round(kbdTop + kbdHeight * 0.808) };

            await setMarker("GboardTap");
            adb.shell(`input tap ${gKey.x} ${gKey.y}`);
            await sleep(300);
            const midTapDom = await cdp.evalJson(`({
                hasFocus: document.hasFocus(),
                activeTag: document.activeElement?.tagName ?? null,
                taVal: document.querySelector("textarea")?.value ?? null,
                eventsSoFar: (window.__u10ImeLog || []).length,
            })`);
            adb.shell(`input tap ${spaceKey.x} ${spaceKey.y}`);
            await sleep(500);
            const gboardDomEvents = await cdp.evalJson("(window.__u10ImeLog || []).slice()");
            const afterTapDom = await cdp.evalJson(`({
                hasFocus: document.hasFocus(),
                activeTag: document.activeElement?.tagName,
                taVal: document.querySelector("textarea")?.value ?? null,
                barMounted: Boolean(document.querySelector(".mobile-terminal-bar")),
            })`);
            const gboardPtyEntries = existsSync(ptyLogPath)
                ? readFileSync(ptyLogPath, "utf8")
                      .split(/\r?\n/)
                      .map((l) => l.trim())
                      .filter(Boolean)
                      .map((l) => JSON.parse(l))
                      .filter((e) => e.case === "GboardTap")
                : [];
            const gboardPtyHex = gboardPtyEntries.map((e) => String(e.hex || "")).join("");
            const gboardPtyText = Buffer.from(gboardPtyHex, "hex").toString("latin1");
            imeObs.afterGboardTap = afterTapDom;
            imeObs.gboardTap = {
                mInputShownBefore: imBeforeTap.mInputShown,
                inputTypeHex: imBeforeTap.inputTypeHex,
                kbdTop,
                kbdHeight,
                gKey,
                spaceKey,
                midTapDom,
                afterTapDom,
                domEventsDuringTap: gboardDomEvents,
                ptyHex: gboardPtyHex,
                ptyText: gboardPtyText,
            };
            assert.equal(
                gboardPtyText,
                "g ",
                `real Gboard key tap must reach PTY as exact bytes "g " (6720), got ${JSON.stringify(gboardPtyText)} (${gboardPtyHex}) domEvents=${JSON.stringify(gboardDomEvents)}`,
            );

            // Dismiss Gboard before the CDP composition matrix so O2..O11 start from a clean baseline.
            adb.shell("input keyevent KEYCODE_BACK");
            await waitUntil(
                async () => {
                    const st = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
                    return !st.mInputShown ? true : null;
                },
                { label: "Gboard dismiss after real key tap", timeoutMs: 8_000 },
            );
            await sleep(250);

            // O2: Ctrl(oneshot) + imeSetComposition("r") + insertText("1") + insertText("%") => "\x121%"
            await setMarker("O2");
            await focusTextarea();
            await clickBarButton("Ctrl");
            await cdp.imeSetComposition("r");
            await sleep(150);
            await cdp.insertText("1");
            await cdp.insertText("%");
            await sleep(150);

            // O3: imeSetComposition("hel") + Ctrl + imeSetComposition("r") => "hel\x12"
            await setMarker("O3");
            await focusTextarea();
            await cdp.imeSetComposition("hel");
            await sleep(100);
            await clickBarButton("Ctrl");
            await cdp.imeSetComposition("r");
            await sleep(150);

            // O5: imeSetComposition("ls") + Ctrl 3x (oneshot->locked->off) + Enter + "1" => "ls\r1"
            await setMarker("O5");
            await focusTextarea();
            await cdp.imeSetComposition("ls");
            await clickBarButton("Ctrl");
            await clickBarButton("Ctrl");
            await clickBarButton("Ctrl");
            await cdp.dispatchKeyEvent({ type: "keyDown", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13, text: "\r" });
            await cdp.dispatchKeyEvent({ type: "keyUp", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 });
            await cdp.insertText("1");
            await sleep(150);

            // O7: Ctrl + imeSetComposition("hi") -> shrink "h" -> clear -> imeSetComposition("r") => "\x12" (zero \x08)
            await setMarker("O7");
            await focusTextarea();
            await clickBarButton("Ctrl");
            await cdp.imeSetComposition("hi");
            await cdp.imeSetComposition("h");
            await cdp.insertText("");
            await cdp.imeSetComposition("r");
            await sleep(150);

            // O8: hardware keydown "r" under bar Ctrl + hardware Ctrl+r => "\x12\x12"
            await setMarker("O8");
            await focusTextarea();
            await clickBarButton("Ctrl");
            await cdp.dispatchKeyEvent({ type: "keyDown", key: "r", code: "KeyR", windowsVirtualKeyCode: 82, text: "r" });
            await cdp.dispatchKeyEvent({ type: "keyUp", key: "r", code: "KeyR", windowsVirtualKeyCode: 82 });
            await cdp.dispatchKeyEvent({ type: "keyDown", key: "r", code: "KeyR", windowsVirtualKeyCode: 82, modifiers: 2 });
            await cdp.dispatchKeyEvent({ type: "keyUp", key: "r", code: "KeyR", windowsVirtualKeyCode: 82, modifiers: 2 });
            await sleep(150);

            // O9/P1: locked Ctrl -> "a", "a", "e" -> unlock -> "1" => "\x01\x01\x051"
            await setMarker("O9");
            await focusTextarea();
            await clickBarButton("Ctrl");
            await clickBarButton("Ctrl");
            await cdp.imeSetComposition("a");
            await sleep(80);
            await cdp.imeSetComposition("a");
            await sleep(80);
            await cdp.imeSetComposition("e");
            await sleep(80);
            await clickBarButton("Ctrl");
            await cdp.insertText("1");
            await sleep(150);

            // O11/N2: open second terminal tab via Pane hamburger menu, lock Ctrl, switch tabs, send "a" then "b" => "\x01\x02"
            await setMarker("O11-setup");
            const addedTab = await cdp.evalJson(`(async () => {
                // In window-tab-bar mode the pane's .tabs strip (including its hamburger trigger)
                // is portaled into .window-tab-bar .slot outside .pane.
                const menuBtn =
                    document.querySelector('.tabs button.hamburger-trigger[aria-label="Menu"]') ||
                    document.querySelector('button.hamburger-trigger[aria-label="Menu"]');
                if (!menuBtn) return "no-menu-btn";
                menuBtn.click();
                await new Promise((r) => setTimeout(r, 200));
                const menu = document.querySelector(".hamburger-menu");
                if (!menu) return "no-hamburger-menu";
                const item = [...menu.querySelectorAll("button")].find((b) => {
                    const lbl = b.querySelector(".menu-row-label");
                    return (lbl ? lbl.textContent : b.textContent || "").trim() === "New terminal";
                });
                if (!item) return "no-new-terminal-item";
                item.click();
                return "menu-new-terminal";
            })()`);
            assert.equal(addedTab, "menu-new-terminal", `failed to invoke New terminal from pane menu (${addedTab})`);
            await cdp.waitForCondition(
                'document.querySelectorAll(\'[role="tab"]\').length >= 2 && document.querySelectorAll("textarea").length >= 2',
                {
                    label: "second terminal tab mount for O11",
                    timeoutMs: 15_000,
                },
            );
            await sleep(500);
            await focusTextarea();
            await cdp.waitForCondition(
                '[...document.querySelectorAll(\'.mobile-terminal-bar button[data-mobile-key="ctrl"]\')].some((el) => getComputedStyle(el).visibility !== "hidden")',
                { label: "second terminal MobileTerminalBar mount", timeoutMs: 10_000 },
            );
            imeObs.tabSwitchActiveElement = await cdp.evalJson(`({
                addedTab: ${JSON.stringify(addedTab)},
                tabCount: document.querySelectorAll('[role="tab"]').length,
                activeTag: document.activeElement?.tagName,
                activeClass: document.activeElement?.className || "",
            })`);

            const clickTabByIndex = async (idx) => {
                const pt = await cdp.evalJson(`(() => {
                    const tabs = [...document.querySelectorAll('[role="tab"]')];
                    const t = tabs[${idx}];
                    if (!t) return null;
                    const r = t.getBoundingClientRect();
                    return { x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) };
                })()`);
                assert.ok(pt, `missing tab at index ${idx}`);
                await cdp.clickPoint(pt.x, pt.y);
                await cdp.waitForCondition(
                    `document.querySelectorAll('[role="tab"]')[${idx}]?.getAttribute("aria-selected") === "true"`,
                    { label: `tab ${idx} aria-selected=true`, timeoutMs: 10_000 },
                );
            };

            await setMarker("O11");
            await clickBarButton("Ctrl");
            const lockMode = await clickBarButton("Ctrl");
            assert.equal(lockMode, "locked", `expected locked Ctrl before tab switch, got ${lockMode}`);
            await clickTabByIndex(0);
            await sleep(250);
            await clickTabByIndex(1);
            await sleep(350);
            imeObs.afterTabSwitchActiveElement = await cdp.evalJson(`(() => {
                const ctrlBtn = [...document.querySelectorAll('.mobile-terminal-bar button[data-mobile-key="ctrl"]')].find(
                    (el) => getComputedStyle(el).visibility !== "hidden",
                );
                const ae = document.activeElement;
                const aeCs = ae ? getComputedStyle(ae) : null;
                return {
                    activeTag: ae?.tagName ?? null,
                    activeClass: ae?.className || "",
                    activeTextareaVisible:
                        ae?.tagName === "TEXTAREA" &&
                        Boolean(aeCs && aeCs.visibility !== "hidden" && aeCs.display !== "none"),
                    hasFocus: document.hasFocus(),
                    visibleBarMounted: Boolean(ctrlBtn),
                    ctrlLatchMode: ctrlBtn?.getAttribute("data-latch-mode") ?? null,
                };
            })()`);
            imeObs.afterTabSwitchMInputShown = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
            imeObs.o11RefocusedAfterSwitch = false;
            assert.equal(
                imeObs.afterTabSwitchActiveElement.activeTag,
                "TEXTAREA",
                `O11 tab switch must focus terminal <textarea> without script refocusing (got ${JSON.stringify(imeObs.afterTabSwitchActiveElement)})`,
            );
            assert.equal(
                imeObs.afterTabSwitchActiveElement.activeTextareaVisible,
                true,
                `O11 focused <textarea> must belong to the visible active tab (got ${JSON.stringify(imeObs.afterTabSwitchActiveElement)})`,
            );
            await cdp.imeSetComposition("a");
            await sleep(100);
            await cdp.imeSetComposition("b");
            await sleep(150);
            await clickBarButton("Ctrl");

            // N3 / P10 observation only (no code change until measured on WebView 124).
            await setMarker("N3-obs");
            await focusTextarea();
            await cdp.imeSetComposition("ls");
            await cdp.insertText("ls");
            await sleep(100);
            imeObs.n3TextareaValueAfterCommit = await cdp.evalJson(`(() => {
                const visible = [...document.querySelectorAll("textarea")].find((el) => {
                    const cs = getComputedStyle(el);
                    if (cs.visibility === "hidden" || cs.display === "none") return false;
                    const r = el.getBoundingClientRect();
                    return r.width > 0 || r.height > 0;
                });
                return (visible || document.querySelector("textarea"))?.value ?? null;
            })()`);
            imeObs.domEvents = await cdp.evalJson("window.__u10ImeLog || []");

            // Non-gating observation: hide the soft keyboard with Android Back (rather
            // than the in-app Hide keyboard button), then background and resume the app
            // to record whether Android WebView restores the soft keyboard on resume.
            const readTermDomState = () =>
                cdp.evalJson(`(() => {
                    const ae = document.activeElement;
                    const ctrlBtn = [...document.querySelectorAll('.mobile-terminal-bar button[data-mobile-key="ctrl"]')].find(
                        (el) => getComputedStyle(el).visibility !== "hidden",
                    );
                    return {
                        activeTag: ae?.tagName ?? null,
                        activeClass: ae?.className || "",
                        hasFocus: document.hasFocus(),
                        visibilityState: document.visibilityState,
                        innerHeight: window.innerHeight,
                        barMounted: Boolean(ctrlBtn),
                    };
                })()`);

            let imBeforeBack = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
            if (!imBeforeBack.mInputShown) {
                assert.ok(probes.terminalTap, "terminal tap coordinates missing before Android Back hide observation");
                adb.shell(`input tap ${probes.terminalTap.x} ${probes.terminalTap.y}`);
                imBeforeBack = await waitUntil(
                    async () => {
                        const st = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
                        if (!st.mInputShown) return null;
                        const vp = await probeViewportAndInsets(cdp);
                        return vp.innerHeight < closedHeight - 150 ? st : null;
                    },
                    { label: "Gboard open before Android Back hide observation", timeoutMs: 12_000 },
                );
                await sleep(300);
            }
            const domBeforeBack = await readTermDomState();

            adb.shell("input keyevent KEYCODE_BACK");
            const imAfterBack = await waitUntil(
                async () => {
                    const st = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
                    if (st.mInputShown) return null;
                    const vp = await probeViewportAndInsets(cdp);
                    return vp.innerHeight >= closedHeight - 40 ? st : null;
                },
                { label: "Gboard hidden via Android Back", timeoutMs: 10_000 },
            );
            await sleep(300);
            const domAfterBack = await readTermDomState();
            adb.screencap(join(shotsDir, "leg7b-back-hidden.png"));

            adb.shell("input keyevent KEYCODE_HOME");
            const focusWhileBg = await waitUntil(
                async () => {
                    const nf = probeNativeFocusState(adb);
                    return nf.mCurrentFocus && !isMainActivityFocused(nf.mCurrentFocus) ? nf : null;
                },
                { label: "MainActivity backgrounded via Home", timeoutMs: 10_000 },
            );
            await sleep(800);
            const imWhileBg = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
            let bgVisibility = null;
            try {
                bgVisibility = await cdp.evalJson("document.visibilityState");
            } catch {
                bgVisibility = "eval-unavailable";
            }

            adb.shell(`am start -W -n ${MAIN_ACTIVITY}`);
            const focusAfterResume = await waitUntil(
                async () => {
                    const nf = probeNativeFocusState(adb);
                    return isMainActivityFocused(nf.mCurrentFocus) ? nf : null;
                },
                { label: "MainActivity foreground focus after resume", timeoutMs: 12_000 },
            );
            await cdp.waitForCondition('document.visibilityState === "visible"', {
                label: "WebView document.visibilityState visible after resume",
                timeoutMs: 8_000,
            });
            await sleep(1_500);
            const imAfterResume = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
            const domAfterResume = await readTermDomState();
            adb.screencap(join(shotsDir, "leg7b-back-hide-resumed.png"));

            imeObs.backHideResume = {
                beforeBack: { ...imBeforeBack, ...domBeforeBack },
                afterBack: { ...imAfterBack, ...domAfterBack },
                whileBackgrounded: {
                    mCurrentFocus: focusWhileBg.mCurrentFocus,
                    mInputShown: imWhileBg.mInputShown,
                    visibilityState: bgVisibility,
                },
                afterResume: {
                    mCurrentFocus: focusAfterResume.mCurrentFocus,
                    ...imAfterResume,
                    ...domAfterResume,
                    keyboardReturned: Boolean(imAfterResume.mInputShown),
                },
            };

            if (imAfterResume.mInputShown) {
                adb.shell("input keyevent KEYCODE_BACK");
                await waitUntil(
                    async () => {
                        const st = parseInputMethodState(adb.shell("dumpsys input_method", { allowFail: true }));
                        return !st.mInputShown ? true : null;
                    },
                    { label: "dismiss Gboard after back-hide/resume observation", timeoutMs: 8_000 },
                );
            }

            return `captured GboardTap(6720)+O2/O3/O5/O7/O8/O9/O11(no-refocus) n3_residue=${JSON.stringify(imeObs.n3TextareaValueAfterCommit)} back_hide_resume_kbd=${imAfterResume.mInputShown}`;
        });

        // Leg 7c: Chrome-on-Android F1 devserver launcher check.
        await step("emu-chrome-devserver-f1", async () => {
            const devUrl = `http://localhost:${cfg.devLauncherPort}/`;
            const hasChrome = adb.shell("pm list packages com.android.chrome", { allowFail: true }).includes("com.android.chrome");
            assert.ok(hasChrome, "com.android.chrome is not installed in the AVD");

            adb.shell(`am start -W -a android.intent.action.VIEW -d '${devUrl}' com.android.chrome`);
            let xmlDump = "";
            let advancedToLocal = false;
            for (let attempt = 0; attempt < 12; attempt += 1) {
                await sleep(1_000);
                xmlDump = dumpUiXml(adb, "chrome-ui.xml");
                if (dismissChromeFreIfPresent(adb, xmlDump)) {
                    continue;
                }
                if (xmlDump.includes("New local terminal") && xmlDump.includes("New local workspace")) {
                    break;
                }
                if (!advancedToLocal && (xmlDump.includes("All windows") || xmlDump.includes("Next card"))) {
                    if (tapUiNode(adb, xmlDump, ["Next card"])) {
                        advancedToLocal = true;
                        continue;
                    }
                }
                if (attempt === 4 && !xmlDump.includes("Computers") && !xmlDump.includes("All windows")) {
                    adb.shell(`am start -W -a android.intent.action.VIEW -d '${devUrl}' com.android.chrome`);
                }
            }
            adb.screencap(join(shotsDir, "leg7c-chrome-devserver.png"));
            probes.chromeDevserverDumpLen = xmlDump.length;
            probes.chromeDevserverHasNewLocalTerm = xmlDump.includes("New local terminal");
            probes.chromeDevserverHasNewLocalWs = xmlDump.includes("New local workspace");
            probes.chromeDevserverHasThisMachineCard =
                /(?:text|content-desc)="This machine"/.test(xmlDump);
            assert.ok(
                probes.chromeDevserverHasNewLocalTerm && probes.chromeDevserverHasNewLocalWs,
                `Chrome-on-Android devserver surface must render local controls (term=${probes.chromeDevserverHasNewLocalTerm} ws=${probes.chromeDevserverHasNewLocalWs} card=${probes.chromeDevserverHasThisMachineCard} len=${xmlDump.length})`,
            );
            return `chrome_installed=true this_machine_card=${probes.chromeDevserverHasThisMachineCard} local_controls=visible`;
        });

        // Optional live Tier 4 red probes inside the same emulator session.
        // Order keeps the primary gateway connected for cookie/route probes before corrupting keystore.
        if (cfg.runLiveRedProbes) {
            probes.redProbes = {};
            const rustLogLinesSince = (offset) =>
                readLogcat(logcatPath)
                    .slice(offset)
                    .split(/\r?\n/)
                    .filter((l) => l.includes("RustStdoutStderr") || l.includes("ChanAndroidBridge") || l.includes("ChanKeystore"))
                    .filter((l) => !l.includes("s_glBindAttribLocation"))
                    .slice(-40);

            const ensureLoopbackLauncher = async (label) => {
                assert.ok(launcherUrl, "launcherUrl missing");
                adb.shell(`am start -W -n ${MAIN_ACTIVITY}`);
                await sleep(500);
                cdp?.close();
                const conn = await attachAppCdp(adb, cfg.cdpPort);
                cdp = conn.client;
                const curHost = await cdp.evalJson("location.hostname");
                if (curHost !== "127.0.0.1") {
                    await cdp.navigate(launcherUrl, 15_000);
                    await cdp.waitForCondition('location.hostname === "127.0.0.1"', {
                        label,
                        timeoutMs: 15_000,
                    });
                }
                const authCheck = await launcherFetch(cdp, "/api/library/gateways");
                assert.equal(authCheck.ok, true, `launcher bearer token invalid before ${label} (${authCheck.status})`);
            };

            await step("emu-red-tampered-oauth-state", async () => {
                assert.ok(cfg.identityPort3 > 0, "--identity-port-3 is required for virgin tampered-state gateway");
                await ensureLoopbackLauncher("tampered OAuth state probe");
                const added = await launcherFetch(cdp, "/api/library/gateways", {
                    method: "POST",
                    body: { url: `https://localhost:${cfg.identityPort3}`, label: "Tamper State GW" },
                });
                assert.ok(added.ok && added.json?.id, `add tamper-state gateway failed: ${JSON.stringify(added)}`);
                const tamperGwId = added.json.id;

                try {
                    const logOff = readLogcat(logcatPath).length;
                    const startPendingSignin = async (phaseLabel) => {
                        const stBefore = await httpJson(`${ctrlBase}/_test/state`);
                        const prevAuth = stBefore.ledger.authorizeCalls.length;
                        const prevRedeem = stBefore.ledger.redeemCalls.length;
                        const conn = await launcherFetch(cdp, `/api/library/gateways/${encodeURIComponent(tamperGwId)}/connect`, {
                            method: "POST",
                        });
                        assert.ok(conn.ok, `${phaseLabel} connect failed: ${JSON.stringify(conn)}`);
                        await waitUntil(
                            async () => {
                                const st = await httpJson(`${ctrlBase}/_test/state`);
                                if (st.ledger.authorizeCalls.length <= prevAuth || !st.latestConsentId) {
                                    dismissChromeFreIfPresent(adb);
                                    return null;
                                }
                                const g = await launcherFetch(cdp, "/api/library/gateways");
                                const row = (g.json || []).find((x) => x.id === tamperGwId);
                                return row && row.pending_signin === true ? { st, row } : null;
                            },
                            { label: `${phaseLabel} pending_signin=true`, timeoutMs: 25_000, pollMs: 400 },
                        );
                        const confirmed = await httpJson(`${ctrlBase}/_test/confirm-latest`, { method: "POST" });
                        return { prevRedeem, confirmed };
                    };

                    // Phase A: deliver a real code paired with a wrong state while sign-in is pending.
                    // Rust classify_callback must ignore the mismatch without redeeming; AuthLifecycle's
                    // 250ms return-from-browser grace then settles the orphaned sign-in as cancelled.
                    const phaseA = await startPendingSignin("tampered-only");
                    const tamperedUrlA = `chan://auth/callback?code=${encodeURIComponent(phaseA.confirmed.code)}&state=wrong-tampered-state`;
                    adb.shell(`am start -a android.intent.action.VIEW -d '${tamperedUrlA}' ${AUTH_ACTIVITY}`);
                    await sleep(1_200);
                    const stateAfterA = await httpJson(`${ctrlBase}/_test/state`);
                    const gwsAfterA = await launcherFetch(cdp, "/api/library/gateways");
                    const rowAfterA = (gwsAfterA.json || []).find((x) => x.id === tamperGwId);
                    assert.equal(
                        stateAfterA.ledger.redeemCalls.length,
                        phaseA.prevRedeem,
                        "real code with tampered state must never trigger redeem",
                    );
                    assert.notEqual(rowAfterA?.status, "connected", "tampered state must never connect gateway");

                    // Phase B: on a fresh pending sign-in, deliver real code + wrong state followed
                    // immediately (inside the 250ms return-from-browser grace window) by the true
                    // callback, proving the state mismatch does not consume the PendingAuth slot.
                    const phaseB = await startPendingSignin("tampered-then-true");
                    const tamperedUrlB = `chan://auth/callback?code=${encodeURIComponent(phaseB.confirmed.code)}&state=wrong-tampered-state`;
                    adb.shell(
                        `am start -a android.intent.action.VIEW -d '${tamperedUrlB}' ${AUTH_ACTIVITY} && am start -a android.intent.action.VIEW -d '${phaseB.confirmed.callbackUrl}' ${AUTH_ACTIVITY}`,
                    );
                    const rowAfterB = await waitUntil(
                        async () => {
                            const g = await launcherFetch(cdp, "/api/library/gateways");
                            const row = (g.json || []).find((x) => x.id === tamperGwId);
                            return row && row.status === "connected" && row.pending_signin === false ? row : null;
                        },
                        { label: "true callback completes sign-in after ignored wrong state", timeoutMs: 20_000 },
                    );
                    const stateAfterB = await httpJson(`${ctrlBase}/_test/state`);
                    const newRedeems = stateAfterB.ledger.redeemCalls.slice(phaseB.prevRedeem);
                    const rustLines = rustLogLinesSince(logOff);
                    probes.redProbes.tamperedOauthState = {
                        gatewayId: tamperGwId,
                        phaseA: {
                            pendingBeforeTamper: true,
                            redeemDelta: stateAfterA.ledger.redeemCalls.length - phaseA.prevRedeem,
                            statusAfter: rowAfterA?.status ?? null,
                            pendingAfter: rowAfterA?.pending_signin ?? null,
                            lastErrorAfter: rowAfterA?.last_error ?? null,
                        },
                        phaseB: {
                            pendingBeforeTamper: true,
                            redeemDelta: newRedeems.length,
                            redeems: newRedeems,
                            statusAfter: rowAfterB.status,
                            pendingAfter: rowAfterB.pending_signin,
                        },
                        rustLines,
                    };
                    assert.equal(newRedeems.length, 1, `expected exactly 1 redeem after tampered+true callbacks, got ${newRedeems.length}`);
                    assert.equal(newRedeems[0]?.matched, true, `true callback redeem must match PKCE (${JSON.stringify(newRedeems[0])})`);
                    return `pending_tamper_redeem_delta=0 mismatch_preserves_slot=true true_callback_matched_redeems=1`;
                } finally {
                    await launcherFetch(cdp, `/api/library/gateways/${encodeURIComponent(tamperGwId)}`, {
                        method: "DELETE",
                    }).catch(() => {});
                }
            });

            await step("emu-red-broken-host-cookie", async () => {
                assert.ok(devserverId && launcherUrl, "devserver or launcherUrl missing");
                await ensureLoopbackLauncher("broken __Host- cookie probe");
                const disc = await launcherFetch(cdp, `/api/library/devservers/${encodeURIComponent(devserverId)}/disconnect`, {
                    method: "POST",
                });
                assert.equal(disc.ok, true, `disconnect devserver failed (${disc.status})`);
                await waitUntil(
                    async () => {
                        const r = await launcherFetch(cdp, "/api/library/devservers");
                        const row = (r.json || []).find((d) => d.id === devserverId);
                        return row && row.status !== "connected" ? row : null;
                    },
                    { label: "devserver disconnected before broken cookie probe", timeoutMs: 15_000 },
                );

                const countWgTenantEntries = (st) =>
                    (st.ledger.tenantRequests || []).filter(
                        (r) => r && r.method === "POST" && r.path === "/_chan/entry" && r.transport === "wireguard",
                    ).length;

                await httpJson(`${ctrlBase}/_test/fault`, { method: "POST", body: { brokenHostCookieDomain: true } });
                const logOff = readLogcat(logcatPath).length;
                const beforeState = await httpJson(`${ctrlBase}/_test/state`);
                const beforeEntries = beforeState.ledger.entryCalls.length;
                const beforeTenantEntries = countWgTenantEntries(beforeState);
                const beforeNavs = beforeState.ledger.navigations.length;
                const connRes = await launcherFetch(cdp, `/api/library/devservers/${encodeURIComponent(devserverId)}/connect`, {
                    method: "POST",
                });
                assert.notEqual(connRes.status, 401, "connect probe must not fail on stale launcher bearer token");
                await waitUntil(
                    async () => {
                        const st = await httpJson(`${ctrlBase}/_test/state`);
                        if (countWgTenantEntries(st) <= beforeTenantEntries) return null;
                        const r = await launcherFetch(cdp, "/api/library/devservers");
                        const row = (r.json || []).find((d) => d.id === devserverId);
                        return row && row.status !== "connecting" ? row : null;
                    },
                    { label: "broken __Host- cookie tenant POST /_chan/entry rejection", timeoutMs: 20_000 },
                );
                const rowsAfter = await launcherFetch(cdp, "/api/library/devservers");
                const rowAfter = (rowsAfter.json || []).find((d) => d.id === devserverId);
                const openRes = await launcherFetch(cdp, `/api/library/devservers/${encodeURIComponent(devserverId)}/terminal`, {
                    method: "POST",
                });
                const afterState = await httpJson(`${ctrlBase}/_test/state`);
                const tenantEntryDelta = countWgTenantEntries(afterState) - beforeTenantEntries;
                const rustLines = rustLogLinesSince(logOff);
                probes.redProbes.brokenHostCookie = {
                    entryDelta: afterState.ledger.entryCalls.length - beforeEntries,
                    tenantEntryDelta,
                    connStatus: connRes.status,
                    connText: connRes.text,
                    rowAfter,
                    openStatus: openRes.status,
                    openText: openRes.text,
                    tenantDirectHits: afterState.ledger.tenantDirectHits,
                    rustLines,
                };
                await httpJson(`${ctrlBase}/_test/fault`, { method: "POST", body: { brokenHostCookieDomain: false } });
                assert.equal(
                    tenantEntryDelta,
                    1,
                    `broken cookie probe must hit WireGuard tenant POST /_chan/entry exactly once (delta=${tenantEntryDelta})`,
                );
                assert.equal(connRes.status, 409, `expected HTTP 409 on broken cookie refusal, got ${connRes.status}`);
                assert.match(
                    connRes.text,
                    /gateway did not return a devserver session cookie/,
                    `unexpected broken-cookie refusal text: ${connRes.text}`,
                );
                assert.notEqual(rowAfter?.status, "connected", "broken non-__Host- cookie must not connect devserver");
                assert.equal(openRes.ok, false, `broken non-__Host- cookie unexpectedly allowed terminal open (${openRes.status})`);
                assert.notEqual(openRes.status, 401, "open refusal must be devserver rejection, not stale launcher token");
                assert.equal(afterState.ledger.tenantDirectHits, 0, "broken cookie probe must not dial direct");
                assert.equal(afterState.ledger.navigations.length, beforeNavs, "broken non-__Host- cookie must fail closed");
                return `broken_host_cookie_rejected=true tenant_entry_delta=${tenantEntryDelta} conn_status=${connRes.status} devserver_status=${rowAfter?.status} open_status=${openRes.status}`;
            });

            await step("emu-red-retired-wg-route", async () => {
                assert.ok(primaryGatewayId && devserverId && cdp, "gateway, devserver, or CDP missing");
                const logOff = readLogcat(logcatPath).length;
                const beforeState = await httpJson(`${ctrlBase}/_test/state`);
                assert.equal(beforeState.wg.active, true, "wg-peer must remain running during ingress retirement probe");
                const beforeDisc = beforeState.ledger.discoveryCalls.length;
                const beforeWgHits = beforeState.ledger.tenantWgHits;
                const beforeNavs = beforeState.ledger.navigations.length;
                const beforeControlHits = beforeState.ledger.directControlHits;

                // Retire p1 in discovery while leaving wg-peer running and tenantPort reversed to
                // tenantDirectServer. Reconnect the gateway so it reads updated discovery ([p2]).
                await httpJson(`${ctrlBase}/_test/fault`, { method: "POST", body: { ingressMode: "p2-only" } });
                const gwDisc = await launcherFetch(cdp, `/api/library/gateways/${encodeURIComponent(primaryGatewayId)}/disconnect`, {
                    method: "POST",
                });
                assert.equal(gwDisc.ok, true, `disconnect primary gateway failed (${gwDisc.status})`);
                await waitUntil(
                    async () => {
                        const g = await launcherFetch(cdp, "/api/library/gateways");
                        const row = (g.json || []).find((x) => x.id === primaryGatewayId);
                        return row && row.status === "disconnected" ? row : null;
                    },
                    { label: "primary gateway disconnected before discovery re-read", timeoutMs: 15_000 },
                );
                const gwConn = await launcherFetch(cdp, `/api/library/gateways/${encodeURIComponent(primaryGatewayId)}/connect`, {
                    method: "POST",
                });
                assert.equal(gwConn.ok, true, `reconnect primary gateway failed (${gwConn.status})`);
                const refreshedRoster = await waitUntil(
                    async () => {
                        const st = await httpJson(`${ctrlBase}/_test/state`);
                        if (st.ledger.discoveryCalls.length <= beforeDisc) return null;
                        const g = await launcherFetch(cdp, "/api/library/gateways");
                        const gwRow = (g.json || []).find((x) => x.id === primaryGatewayId);
                        if (!gwRow || gwRow.status !== "connected") return null;
                        const r = await launcherFetch(cdp, "/api/library/devservers");
                        return (r.json || []).find((d) => d.label === "e2e-box" && d.gateway_id === primaryGatewayId) || null;
                    },
                    { label: "gateway reconnected after reading discovery without p1", timeoutMs: 25_000 },
                );
                const retiredDevId = refreshedRoster.id;

                // Prove the direct TCP+TLS path on tenantPort is live right now via public.localtest.me.
                const controlUrl = `https://public.localtest.me:${cfg.tenantPort}/_probe/direct-control`;
                const controlProbe = await cdp.evalJson(`(async () => {
                    try {
                        const r = await fetch(${JSON.stringify(controlUrl)}, { mode: "no-cors" });
                        return { ok: true, type: r.type, status: r.status };
                    } catch (e) {
                        return { ok: false, err: String(e) };
                    }
                })()`);

                // Attempt to connect the devserver hosted on retired p1 while wg-peer is still running.
                const connRes = await launcherFetch(cdp, `/api/library/devservers/${encodeURIComponent(retiredDevId)}/connect`, {
                    method: "POST",
                });
                assert.notEqual(connRes.status, 401, "retired-route connect must not fail on stale launcher bearer token");
                const rowsAfter = await launcherFetch(cdp, "/api/library/devservers");
                const rowAfter = (rowsAfter.json || []).find((d) => d.id === retiredDevId);
                const openRes = await launcherFetch(cdp, `/api/library/devservers/${encodeURIComponent(retiredDevId)}/terminal`, {
                    method: "POST",
                });

                // Also verify WebView cannot dial the retired p1 host directly via reversed tenantPort.
                const retiredUrl = `https://alice--0123456789ab.p1.localtest.me:${cfg.tenantPort}/probe`;
                const retiredWebViewProbe = await cdp.evalJson(`(async () => {
                    try {
                        const r = await fetch(${JSON.stringify(retiredUrl)}, { mode: "no-cors" });
                        return { ok: true, type: r.type, status: r.status };
                    } catch (e) {
                        return { ok: false, err: String(e) };
                    }
                })()`);

                const st = await httpJson(`${ctrlBase}/_test/state`);
                const rustLines = rustLogLinesSince(logOff);
                probes.redProbes.retiredWgRoute = {
                    wgPeerStillActive: st.wg.active,
                    discoveryDelta: st.ledger.discoveryCalls.length - beforeDisc,
                    lastDiscovery: st.ledger.discoveryCalls[st.ledger.discoveryCalls.length - 1] ?? null,
                    directControlProbe: controlProbe,
                    directControlDelta: st.ledger.directControlHits - beforeControlHits,
                    connStatus: connRes.status,
                    connText: connRes.text,
                    rowAfter,
                    openStatus: openRes.status,
                    openText: openRes.text,
                    retiredWebViewProbe,
                    tenantWgHitsDelta: st.ledger.tenantWgHits - beforeWgHits,
                    tenantDirectHits: st.ledger.tenantDirectHits,
                    rustLines,
                };
                await httpJson(`${ctrlBase}/_test/fault`, { method: "POST", body: { ingressMode: "p1-only" } });

                assert.equal(st.wg.active, true, "wg-peer must stay active throughout retired-route probe");
                assert.equal(controlProbe.ok, true, `direct control probe failed (${JSON.stringify(controlProbe)})`);
                assert.equal(
                    st.ledger.directControlHits - beforeControlHits,
                    1,
                    "direct control probe must hit tenantDirectServer",
                );
                assert.equal(connRes.status, 409, `expected HTTP 409 on retired route connect, got ${connRes.status}`);
                assert.match(
                    connRes.text,
                    /WireGuard: no active ingress for this destination/,
                    `expected product ingress-retirement refusal, got ${connRes.text}`,
                );
                assert.notEqual(rowAfter?.status, "connected", "retired WireGuard route must not connect devserver");
                assert.equal(openRes.ok, false, `retired WireGuard route unexpectedly opened (${openRes.status})`);
                assert.notEqual(openRes.status, 401, "retired-route open refusal must not be stale launcher token");
                assert.equal(
                    retiredWebViewProbe.ok,
                    false,
                    `WebView fetch to retired p1 host must fail closed (${JSON.stringify(retiredWebViewProbe)})`,
                );
                assert.equal(st.ledger.tenantDirectHits, 0, "retired WireGuard route must never dial direct");
                assert.equal(st.ledger.tenantWgHits, beforeWgHits, "retired p1 route must not send traffic to running wg-peer");
                assert.equal(st.ledger.navigations.length, beforeNavs, "retired WireGuard route must never navigate");
                return `peer_active=true direct_control_ok=true conn_status=409 refusal=no_active_ingress direct_hits=0 wg_delta=0`;
            });

            await step("emu-red-tampered-keystore", async () => {
                cdp?.close();
                cdp = null;
                adb.shell(`am force-stop ${PKG}`);
                const patPath = `/data/user/0/${PKG}/shared_prefs/chan.gateway.pat.v1.xml`;
                const raw = adb.shell(`cat ${patPath}`);
                const mutatedPayloads = [];
                const mutated = raw.replace(
                    /(<string\s+name="([^"]+)">)([^<]+)(<\/string>)/g,
                    (_, open, _key, val, close) => {
                        const trimmed = val.trim();
                        const idx = Math.min(8, Math.max(0, trimmed.length - 4));
                        const flipped =
                            trimmed.slice(0, idx) + (trimmed[idx] === "A" ? "B" : "A") + trimmed.slice(idx + 1);
                        mutatedPayloads.push(flipped);
                        return `${open}${flipped}${close}`;
                    },
                );
                assert.ok(
                    mutatedPayloads.length >= 1 && mutated !== raw,
                    `failed to mutate <string> ciphertext in pat xml (count=${mutatedPayloads.length})`,
                );
                adb.shell(`cat > ${patPath} <<'EOF'\n${mutated}\nEOF`);
                const logOff = readLogcat(logcatPath).length;
                adb.shell(`am start -W -n ${MAIN_ACTIVITY}`);
                const conn = await attachAppCdp(adb, cfg.cdpPort);
                cdp = conn.client;
                await cdp.waitForCondition('location.hostname === "127.0.0.1"', {
                    label: "loopback launcher after keystore tamper",
                    timeoutMs: 20_000,
                });
                let afterXml = "";
                let remainingMutated = mutatedPayloads.length;
                try {
                    await waitUntil(
                        async () => {
                            afterXml = adb.shell(`cat ${patPath}`, { allowFail: true });
                            remainingMutated = mutatedPayloads.filter((p) => afterXml.includes(p)).length;
                            return remainingMutated < mutatedPayloads.length ? true : null;
                        },
                        { label: "PatStore forget(alias) after AES-GCM tamper", timeoutMs: 12_000, pollMs: 300 },
                    );
                } catch {
                    afterXml = adb.shell(`cat ${patPath}`, { allowFail: true });
                    remainingMutated = mutatedPayloads.filter((p) => afterXml.includes(p)).length;
                }
                const gwsAfter = await launcherFetch(cdp, "/api/library/gateways");
                const slice = readLogcat(logcatPath).slice(logOff);
                const rustLines = rustLogLinesSince(logOff);
                probes.redProbes.tamperedKeystore = {
                    mutatedEntries: mutatedPayloads.length,
                    remainingCorruptEntries: remainingMutated,
                    gatewaysAfter: gwsAfter.json,
                    rustLines,
                };
                assert.ok(!/FATAL EXCEPTION|panicked at|SIGSEGV|SIGABRT/.test(slice), "corrupt keystore caused crash");
                const primaryAfter = Array.isArray(gwsAfter.json)
                    ? gwsAfter.json.find((g) => g.id === primaryGatewayId)
                    : null;
                assert.notEqual(primaryAfter?.status, "connected", "corrupt keystore PAT must not auto-connect gateway");
                assert.ok(
                    remainingMutated < mutatedPayloads.length,
                    `corrupt PAT entry was not forgotten by PatStore (before=${mutatedPayloads.length} after=${remainingMutated})`,
                );
                return `corrupt_keystore_no_crash=true gateway_status=${primaryAfter?.status ?? "missing"} forgotten_entries=${mutatedPayloads.length - remainingMutated}/${mutatedPayloads.length}`;
            });
        }

        // Leg 8: Crash/panic scan across the entire session logcat.
        await step("emu-no-crash", async () => {
            const fullLog = readLogcat(logcatPath);
            const crashMatch = /(FATAL EXCEPTION|AndroidRuntime:.*Exception|panicked at|RUST_BACKTRACE|SIGSEGV|SIGABRT)/.exec(fullLog);
            assert.equal(crashMatch, null, `crash/panic detected in logcat: ${crashMatch?.[0]}`);
            return `logcat_bytes=${fullLog.length} crashes=0`;
        });
    } finally {
        cdp?.close();
        probes.chanTlsAllLines = readLogcat(logcatPath)
            .split(/\r?\n/)
            .filter((line) => line.includes("chan_tls"));
        writeFileSync(probesFile, JSON.stringify(probes, null, 2) + "\n");
        writeFileSync(imeFile, JSON.stringify(imeObs, null, 2) + "\n");
    }

    process.exit(failures === 0 ? 0 : 1);
}

run().catch((err) => {
    console.error(`emulator-smoke-driver fatal: ${err.stack || err.message}`);
    process.exit(1);
});
