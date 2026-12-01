import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import https from "node:https";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createAndroidMockGateway } from "./android-mock-gateway.mjs";
import {
    EXPECTED_IME_CASES,
    REQUIRED_EMU_RED_VERDICTS,
    REQUIRED_EMU_VERDICTS,
    verifyApkManifestTree,
    verifyApkResourceConfigs,
    verifyEmulatorLedger,
    verifyEmulatorVerdicts,
    verifyPtyByteCapture,
} from "./emulator-smoke-oracle.mjs";
import { createMockTerminalServer } from "./mock-terminal-server.mjs";

const THIS_DIR = dirname(fileURLToPath(import.meta.url));
const ORACLE_BIN = join(THIS_DIR, "emulator-smoke-oracle.mjs");

const GOOD_MANIFEST_TREE = `
N: android=http://schemas.android.com/apk/res/android (line=2)
  E: manifest (line=2)
    A: package="app.chan.android" (Raw: "app.chan.android")
    E: uses-permission (line=3)
      A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.permission.INTERNET" (Raw: "android.permission.INTERNET")
    E: permission (line=4)
      A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION" (Raw: "app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION")
      A: http://schemas.android.com/apk/res/android:protectionLevel(0x01010009)=(type 0x11)0x2
    E: uses-permission (line=5)
      A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION" (Raw: "app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION")
    E: application (line=6)
      A: http://schemas.android.com/apk/res/android:allowBackup(0x01010280)=(type 0x12)0x0
      A: http://schemas.android.com/apk/res/android:debuggable(0x0101000f)=(type 0x12)0xffffffff
      A: http://schemas.android.com/apk/res/android:usesCleartextTraffic(0x010104ec)=(type 0x12)0x0
      A: http://schemas.android.com/apk/res/android:networkSecurityConfig(0x01010527)=@0x7f130001
      A: http://schemas.android.com/apk/res/android:dataExtractionRules(0x0101063e)=@0x7f130000
      E: activity (line=14)
        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.MainActivity" (Raw: "app.chan.android.MainActivity")
        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff
        A: http://schemas.android.com/apk/res/android:windowSoftInputMode(0x0101022b)=(type 0x11)0x10
        E: intent-filter (line=20)
          E: action (line=21)
            A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.intent.action.MAIN" (Raw: "android.intent.action.MAIN")
          E: category (line=22)
            A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.intent.category.LAUNCHER" (Raw: "android.intent.category.LAUNCHER")
      E: activity (line=26)
        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.AuthCallbackActivity" (Raw: "app.chan.android.AuthCallbackActivity")
        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff
        A: http://schemas.android.com/apk/res/android:noHistory(0x0101022d)=(type 0x12)0xffffffff
        E: intent-filter (line=30)
          E: action (line=31)
            A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.intent.action.VIEW" (Raw: "android.intent.action.VIEW")
          E: data (line=34)
            A: http://schemas.android.com/apk/res/android:scheme(0x01010027)="chan" (Raw: "chan")
            A: http://schemas.android.com/apk/res/android:host(0x01010028)="auth" (Raw: "auth")
            A: http://schemas.android.com/apk/res/android:path(0x0101002a)="/callback" (Raw: "/callback")
      E: receiver (line=40)
        A: http://schemas.android.com/apk/res/android:name(0x01010003)="androidx.profileinstaller.ProfileInstallReceiver" (Raw: "androidx.profileinstaller.ProfileInstallReceiver")
        A: http://schemas.android.com/apk/res/android:permission(0x01010006)="android.permission.DUMP" (Raw: "android.permission.DUMP")
        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff
`;

const GOOD_RESOURCES_DUMP = `
Package name=app.chan.android id=7f
  type xml id=13 entryCount=2
    resource 0x7f130000 xml/data_extraction_rules
      () (file) res/xml/data_extraction_rules.xml type=XML
    resource 0x7f130001 xml/network_security_config
      () (file) res/xml/network_security_config.xml type=XML
`;

const GOOD_NETSEC_TREE = `
E: network-security-config (line=2)
  E: base-config (line=3)
    A: cleartextTrafficPermitted=(type 0x12)0x0
    E: trust-anchors (line=4)
      E: certificates (line=5)
        A: src="system" (Raw: "system")
  E: domain-config (line=8)
    A: cleartextTrafficPermitted=(type 0x12)0xffffffff
    E: domain (line=9)
      A: includeSubdomains=(type 0x12)0x0
      T: "127.0.0.1"
    E: domain (line=10)
      A: includeSubdomains=(type 0x12)0x0
      T: "localhost"
`;

const GOOD_BACKUP_TREE = `
E: data-extraction-rules (line=2)
  E: cloud-backup (line=3)
    E: exclude (line=4)
      A: domain="root" (Raw: "root")
      A: path="." (Raw: ".")
    E: exclude (line=5)
      A: domain="file" (Raw: "file")
      A: path="." (Raw: ".")
    E: exclude (line=6)
      A: domain="database" (Raw: "database")
      A: path="." (Raw: ".")
    E: exclude (line=7)
      A: domain="sharedpref" (Raw: "sharedpref")
      A: path="." (Raw: ".")
    E: exclude (line=8)
      A: domain="external" (Raw: "external")
      A: path="." (Raw: ".")
    E: exclude (line=9)
      A: domain="device_root" (Raw: "device_root")
      A: path="." (Raw: ".")
    E: exclude (line=10)
      A: domain="device_file" (Raw: "device_file")
      A: path="." (Raw: ".")
    E: exclude (line=11)
      A: domain="device_database" (Raw: "device_database")
      A: path="." (Raw: ".")
    E: exclude (line=12)
      A: domain="device_sharedpref" (Raw: "device_sharedpref")
      A: path="." (Raw: ".")
  E: device-transfer (line=14)
    E: exclude (line=15)
      A: domain="root" (Raw: "root")
      A: path="." (Raw: ".")
    E: exclude (line=16)
      A: domain="file" (Raw: "file")
      A: path="." (Raw: ".")
    E: exclude (line=17)
      A: domain="database" (Raw: "database")
      A: path="." (Raw: ".")
    E: exclude (line=18)
      A: domain="sharedpref" (Raw: "sharedpref")
      A: path="." (Raw: ".")
    E: exclude (line=19)
      A: domain="external" (Raw: "external")
      A: path="." (Raw: ".")
    E: exclude (line=20)
      A: domain="device_root" (Raw: "device_root")
      A: path="." (Raw: ".")
    E: exclude (line=21)
      A: domain="device_file" (Raw: "device_file")
      A: path="." (Raw: ".")
    E: exclude (line=22)
      A: domain="device_database" (Raw: "device_database")
      A: path="." (Raw: ".")
    E: exclude (line=23)
      A: domain="device_sharedpref" (Raw: "device_sharedpref")
      A: path="." (Raw: ".")
`;

test("verifyApkManifestTree accepts clean debug APK and rejects AAR-merged permissions, weakened/missing dynamic permission, receivers, and release debuggable", () => {
    const res = verifyApkManifestTree(GOOD_MANIFEST_TREE);
    assert.deepEqual(res.permissions, [
        "android.permission.INTERNET",
        "app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION",
    ]);
    assert.equal(res.debuggable, true);

    assert.throws(() => verifyApkManifestTree(GOOD_MANIFEST_TREE, { requireRelease: true }), /debuggable/);

    const extraPerm = GOOD_MANIFEST_TREE.replace(
        "E: application (line=6)",
        'E: uses-permission (line=5)\n      A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.permission.ACCESS_NETWORK_STATE"\n    E: application (line=6)',
    );
    assert.throws(() => verifyApkManifestTree(extraPerm), /disallowed permission/);

    const weakenedDynPerm = GOOD_MANIFEST_TREE.replace(
        "protectionLevel(0x01010009)=(type 0x11)0x2",
        "protectionLevel(0x01010009)=(type 0x11)0x0",
    );
    assert.throws(() => verifyApkManifestTree(weakenedDynPerm), /signature protectionLevel/);

    const missingDynDecl = GOOD_MANIFEST_TREE.replace(
        /    E: permission \(line=4\)[\s\S]*?protectionLevel\(0x01010009\)=\(type 0x11\)0x2\n/,
        "",
    );
    assert.throws(() => verifyApkManifestTree(missingDynDecl), /without a matching signature <permission>/);

    const unguardedReceiver = GOOD_MANIFEST_TREE.replace(
        'A: http://schemas.android.com/apk/res/android:permission(0x01010006)="android.permission.DUMP" (Raw: "android.permission.DUMP")',
        "",
    );
    assert.throws(() => verifyApkManifestTree(unguardedReceiver), /exported receiver/);
});

test("verifyApkResourceConfigs accepts default-only security XMLs and rejects qualified overrides or user CA", () => {
    const trees = {
        "res/xml/network_security_config.xml": GOOD_NETSEC_TREE,
        "res/xml/data_extraction_rules.xml": GOOD_BACKUP_TREE,
    };
    const res = verifyApkResourceConfigs(GOOD_RESOURCES_DUMP, trees);
    assert.equal(res.networkSecurityPath, "res/xml/network_security_config.xml");

    const qualifiedDump = GOOD_RESOURCES_DUMP.replace(
        "() (file) res/xml/network_security_config.xml type=XML",
        "() (file) res/xml/network_security_config.xml type=XML\n      (v28) (file) res/xml-v28/network_security_config.xml type=XML",
    );
    assert.throws(() => verifyApkResourceConfigs(qualifiedDump, trees), /expected exactly 1/);

    const userCaTree = GOOD_NETSEC_TREE.replace('src="system" (Raw: "system")', 'src="user" (Raw: "user")');
    assert.throws(
        () => verifyApkResourceConfigs(GOOD_RESOURCES_DUMP, { ...trees, "res/xml/network_security_config.xml": userCaTree }),
        /system only/,
    );
});

test("verifyEmulatorVerdicts requires every Tier 4 verdict and enforces red probes under liveRedProbes", () => {
    const corePass = REQUIRED_EMU_VERDICTS.map((v) => `verdict tier4 ${v} 0 PASS ok`).join("\n");
    const allPass = [...REQUIRED_EMU_VERDICTS, ...REQUIRED_EMU_RED_VERDICTS]
        .map((v) => `verdict tier4 ${v} 0 PASS ok`)
        .join("\n");

    const res = verifyEmulatorVerdicts(corePass);
    assert.equal(res.passCount, REQUIRED_EMU_VERDICTS.length);

    const redRes = verifyEmulatorVerdicts(allPass, { liveRedProbes: true });
    assert.equal(redRes.requiredCount, REQUIRED_EMU_VERDICTS.length + REQUIRED_EMU_RED_VERDICTS.length);

    assert.throws(
        () => verifyEmulatorVerdicts(corePass, { liveRedProbes: true }),
        /missing required Emulator PASS verdict.*emu-red-tampered-oauth-state/,
    );
    for (const redName of REQUIRED_EMU_RED_VERDICTS) {
        const droppedOne = [...REQUIRED_EMU_VERDICTS, ...REQUIRED_EMU_RED_VERDICTS.filter((x) => x !== redName)]
            .map((v) => `verdict tier4 ${v} 0 PASS ok`)
            .join("\n");
        assert.throws(
            () => verifyEmulatorVerdicts(droppedOne, { liveRedProbes: true }),
            new RegExp(`missing required Emulator PASS verdict.*${redName}`),
        );
    }

    const missingOne = REQUIRED_EMU_VERDICTS.slice(1)
        .map((v) => `verdict tier4 ${v} 0 PASS ok`)
        .join("\n");
    assert.throws(() => verifyEmulatorVerdicts(missingOne), /missing required Emulator PASS verdict/);

    assert.throws(() => verifyEmulatorVerdicts(`${corePass}\nverdict tier4 extra 1 FAIL boom`), /contain FAIL/);
    assert.throws(() => verifyEmulatorVerdicts(`${corePass}\nverdict tier4 extra 1 FAIL`), /contain FAIL/);
});

test("emulator-smoke-oracle CLI check-all --live-red-probes rejects missing red-probe verdicts", () => {
    const dir = mkdtempSync(join(tmpdir(), "chan-emu-oracle-cli-"));
    try {
        const coreFile = join(dir, "core.txt");
        const fullFile = join(dir, "full.txt");
        const ledgerFile = join(dir, "ledger.json");
        const ptyFile = join(dir, "pty.jsonl");

        const corePass = REQUIRED_EMU_VERDICTS.map((v) => `verdict tier4 ${v} 0 PASS ok`).join("\n") + "\n";
        const fullPass =
            [...REQUIRED_EMU_VERDICTS, ...REQUIRED_EMU_RED_VERDICTS]
                .map((v) => `verdict tier4 ${v} 0 PASS ok`)
                .join("\n") + "\n";
        writeFileSync(coreFile, corePass);
        writeFileSync(fullFile, fullPass);
        writeFileSync(
            ledgerFile,
            JSON.stringify({
                authorizeCalls: [
                    { redirect_uri: "chan://auth/callback", code_challenge_method: "S256", label: "chan-android @ emu" },
                ],
                redeemCalls: [{ code_present: true, matched: true }],
                entryCalls: [{ path: "/terminal/index.html", devserver_id: "0123456789abcdef0001" }],
                tenantWgHits: 2,
                tenantDirectHits: 0,
                tenantRequests: [{ transport: "wireguard", method: "POST", path: "/_chan/entry" }],
                navigations: [
                    {
                        url: "https://alice--0123456789ab.p1.localtest.me:8443/terminal/index.html?kind=control&w=w-ctrl&lib=lib-e2e001&h=0123456789abcdef0123456789abcdef",
                        params: {
                            kind: "control",
                            w: "w-ctrl",
                            lib: "lib-e2e001",
                            h: "0123456789abcdef0123456789abcdef",
                        },
                        hasHostGateCookie: true,
                        hasHostCsrfCookie: true,
                    },
                ],
            }),
        );
        writeFileSync(
            ptyFile,
            Object.entries(EXPECTED_IME_CASES)
                .map(([k, v]) => JSON.stringify({ case: k, hex: Buffer.from(v, "latin1").toString("hex") }))
                .join("\n") + "\n",
        );

        const out = execFileSync(process.execPath, [ORACLE_BIN, "check-all", fullFile, ledgerFile, ptyFile, "0", "--live-red-probes"], {
            encoding: "utf8",
        });
        assert.match(out, /required 18/);

        assert.throws(
            () =>
                execFileSync(process.execPath, [ORACLE_BIN, "check-all", coreFile, ledgerFile, ptyFile, "0", "--live-red-probes"], {
                    encoding: "utf8",
                    stdio: ["ignore", "pipe", "pipe"],
                }),
            (err) => err.status === 1 && /emu-red-tampered-oauth-state/.test(String(err.stderr)),
        );
    } finally {
        rmSync(dir, { recursive: true, force: true });
    }
});

test("verifyEmulatorLedger enforces Android label, S256, WireGuard tenant arrival, __Host- cookies on every nav, zero direct hits, and clean window params", () => {
    const goodLedger = {
        authorizeCalls: [
            { redirect_uri: "chan://auth/callback", code_challenge_method: "S256", label: "chan-android @ emu" },
        ],
        redeemCalls: [{ code_present: true, matched: true }],
        entryCalls: [{ path: "/terminal/index.html", devserver_id: "0123456789abcdef0001" }],
        tenantWgHits: 3,
        tenantDirectHits: 0,
        tenantRequests: [{ transport: "wireguard", method: "POST", path: "/_chan/entry" }],
        navigations: [
            {
                url: "https://alice--0123456789ab.p1.localtest.me:8443/terminal/index.html?kind=control&w=w-ctrl&lib=lib-e2e001&h=0123456789abcdef0123456789abcdef",
                params: {
                    kind: "control",
                    w: "w-ctrl",
                    lib: "lib-e2e001",
                    h: "0123456789abcdef0123456789abcdef",
                },
                hasHostGateCookie: true,
                hasHostCsrfCookie: true,
            },
        ],
    };
    assert.equal(verifyEmulatorLedger(goodLedger).navigationCount, 1);

    assert.throws(() => verifyEmulatorLedger({ ...goodLedger, tenantDirectHits: 1 }), /direct non-WireGuard hits/);
    assert.throws(
        () => verifyEmulatorLedger({ ...goodLedger, tenantDirectHits: undefined }),
        /numeric tenantDirectHits/,
    );
    assert.throws(() => verifyEmulatorLedger({ ...goodLedger, tenantWgHits: 0 }), /WireGuard tenant arrival hits/);
    assert.throws(
        () => verifyEmulatorLedger({ ...goodLedger, tenantRequests: [] }),
        /WireGuard tenant POST \/_chan\/entry/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [
                    goodLedger.navigations[0],
                    { ...goodLedger.navigations[0], hasHostGateCookie: false },
                ],
            }),
        /__Host-devserver_gate/,
    );
});

test("verifyPtyByteCapture enforces real GboardTap and exact IME latch byte sequences", () => {
    const goodJsonl = Object.entries(EXPECTED_IME_CASES)
        .map(([k, v]) => JSON.stringify({ case: k, hex: Buffer.from(v, "latin1").toString("hex") }))
        .join("\n");
    const res = verifyPtyByteCapture(goodJsonl);
    assert.equal(res.GboardTap, "6720");
    assert.equal(res.O2, "123125");

    const missingGboard = Object.entries(EXPECTED_IME_CASES)
        .filter(([k]) => k !== "GboardTap")
        .map(([k, v]) => JSON.stringify({ case: k, hex: Buffer.from(v, "latin1").toString("hex") }))
        .join("\n");
    assert.throws(() => verifyPtyByteCapture(missingGboard), /missing case GboardTap/);

    const leakedR = goodJsonl.replace('"123125"', JSON.stringify(Buffer.from("\x12r1%", "latin1").toString("hex")));
    assert.throws(() => verifyPtyByteCapture(leakedR), /IME case O2 PTY byte mismatch/);

    const strayBs = goodJsonl.replace(
        JSON.stringify({ case: "O7", hex: "12" }),
        JSON.stringify({ case: "O7", hex: "0812" }),
    );
    assert.throws(() => verifyPtyByteCapture(strayBs), /IME case O7 PTY byte mismatch/);

    const brokenTabLatch = goodJsonl.replace(
        JSON.stringify({ case: "O11", hex: "0102" }),
        JSON.stringify({ case: "O11", hex: "0162" }),
    );
    assert.throws(() => verifyPtyByteCapture(brokenTabLatch), /IME case O11 PTY byte mismatch/);
});

test("android-mock-gateway counts direct vs WireGuard tenant traffic strictly by arrival socket and keeps retired discovery valid", async () => {
    const dir = mkdtempSync(join(tmpdir(), "chan-mock-gw-arrival-"));
    try {
        execFileSync(
            "openssl",
            [
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-keyout",
                join(dir, "k.pem"),
                "-out",
                join(dir, "c.pem"),
            ],
            { stdio: "ignore" },
        );
        const tls = { key: readFileSync(join(dir, "k.pem")), cert: readFileSync(join(dir, "c.pem")) };
        const gw = createAndroidMockGateway({ tls });
        await Promise.all([
            new Promise((r) => gw.identityServer.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.identityServer2.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.identityServer3.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.tenantWgServer.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.tenantDirectServer.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.controlServer.listen(0, "127.0.0.1", r)),
        ]);

        const httpsGet = (port, path, hostHeader) =>
            new Promise((resolve, reject) => {
                const req = https.request(
                    {
                        hostname: "127.0.0.1",
                        port,
                        path,
                        method: "GET",
                        headers: { host: hostHeader },
                        rejectUnauthorized: false,
                    },
                    (res) => {
                        let body = "";
                        res.on("data", (c) => {
                            body += c;
                        });
                        res.on("end", () => resolve({ status: res.statusCode, body }));
                    },
                );
                req.on("error", reject);
                req.end();
            });

        try {
            const idPort = gw.identityServer.address().port;
            const wgPort = gw.tenantWgServer.address().port;
            const directPort = gw.tenantDirectServer.address().port;

            // Even with wg.active=true, a direct socket hit on a protected host must increment tenantDirectHits.
            gw.state.wg.active = true;
            const ctrl = await httpsGet(directPort, "/_probe/direct-control", `public.localtest.me:${directPort}`);
            assert.equal(ctrl.status, 200);
            assert.equal(gw.state.ledger.directControlHits, 1);
            assert.equal(gw.state.ledger.tenantDirectHits, 0);

            const leakedDirect = await httpsGet(directPort, "/probe", `denied.p2.localtest.me:${directPort}`);
            assert.equal(leakedDirect.status, 200);
            assert.equal(gw.state.ledger.tenantDirectHits, 1);
            assert.equal(gw.state.ledger.tenantWgHits, 0);

            // Even with wg.active=false, a tunnel-socket hit increments tenantWgHits (never tenantDirectHits).
            gw.state.wg.active = false;
            const tunHit = await httpsGet(wgPort, "/probe", `alice--0123456789ab.p1.localtest.me:${directPort}`);
            assert.equal(tunHit.status, 200);
            assert.equal(gw.state.ledger.tenantWgHits, 1);
            assert.equal(gw.state.ledger.tenantDirectHits, 1);

            // Discovery modes p1-and-p2 -> p1-only -> p2-only stay structurally valid (top-level matches ingresses[0]).
            for (const [mode, expectedIds] of [
                ["p1-and-p2", ["p1", "p2"]],
                ["p1-only", ["p1"]],
                ["p2-only", ["p2"]],
            ]) {
                gw.state.faults.ingressMode = mode;
                gw.state.faults.retireIngress = mode === "p2-only";
                const disc = await httpsGet(idPort, "/.well-known/chan-gateway", `localhost:${idPort}`);
                assert.equal(disc.status, 200);
                const doc = JSON.parse(disc.body);
                assert.deepEqual(
                    doc.wireguard.ingresses.map((i) => i.id),
                    expectedIds,
                );
                assert.equal(doc.wireguard.endpoint, doc.wireguard.ingresses[0].endpoint);
                assert.equal(doc.wireguard.public_key, doc.wireguard.ingresses[0].public_key);
            }
            assert.equal(gw.state.ledger.discoveryCalls.length, 3);
        } finally {
            gw.closeAll();
        }
    } finally {
        rmSync(dir, { recursive: true, force: true });
    }
});

test("mock-terminal-server records RFC 6455 WebSocket PTY stdin bytes tagged by marker", async () => {
    const dir = mkdtempSync(join(tmpdir(), "chan-u10-mock-term-"));
    const ptyLog = join(dir, "pty-bytes.jsonl");
    writeFileSync(join(dir, "index.html"), "<!doctype html><html><body>ok</body></html>");
    const { server } = createMockTerminalServer({ distDir: dir, ptyLogFile: ptyLog, surface: "terminal" });
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    const { port } = server.address();
    try {
        const markRes = await fetch(`http://127.0.0.1:${port}/_test/marker`, {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ case: "O2" }),
        });
        assert.equal(markRes.status, 200);

        const ws = new WebSocket(`ws://127.0.0.1:${port}/api/terminal/ws`);
        const received = [];
        await new Promise((resolve, reject) => {
            ws.addEventListener("open", () => {
                ws.send(JSON.stringify({ type: "input", data: "\x12" }));
                ws.send(JSON.stringify({ type: "input", data: "1" }));
                ws.send(JSON.stringify({ type: "input", data: "%" }));
            });
            ws.addEventListener("message", (ev) => {
                received.push(ev.data);
                if (received.length >= 6) resolve();
            });
            ws.addEventListener("error", reject);
            setTimeout(() => resolve(), 1_000);
        });
        ws.close();

        const rawLog = readFileSync(ptyLog, "utf8");
        const parsed = verifyPtyByteCapture(rawLog, { expectedCases: { O2: "\x121%" } });
        assert.equal(parsed.O2, "123125");
    } finally {
        server.close();
        rmSync(dir, { recursive: true, force: true });
    }
});

test("mock-terminal-server devserver surface injects chan-launcher-surface meta and local workspace", async () => {
    const dir = mkdtempSync(join(tmpdir(), "chan-u10-mock-dev-"));
    writeFileSync(join(dir, "index.html"), "<!doctype html><html><head><title>x</title></head><body>ok</body></html>");
    const { server } = createMockTerminalServer({ distDir: dir, surface: "devserver" });
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    const { port } = server.address();
    try {
        const htmlText = await (await fetch(`http://127.0.0.1:${port}/`)).text();
        assert.match(htmlText, /<meta name="chan-launcher-surface" content="devserver"/);
        assert.match(htmlText, /<meta name="chan-launcher-host-os" content="linux"/);
        const wins = await (await fetch(`http://127.0.0.1:${port}/api/library/windows`)).json();
        assert.deepEqual(wins, []);
        const wss = await (await fetch(`http://127.0.0.1:${port}/api/library/workspaces`)).json();
        assert.equal(wss.length, 1);
        assert.equal(wss[0].library_id, "local");
    } finally {
        server.close();
        rmSync(dir, { recursive: true, force: true });
    }
});
