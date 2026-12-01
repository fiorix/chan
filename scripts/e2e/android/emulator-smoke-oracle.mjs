// Fail-closed Tier 4 oracle for Android Emulator smoke, built-APK inspection,
// navigation/cookie ledger validation, and live WebView 124 IME PTY byte capture.
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { verifyWindowNavigationParams } from "../ios/ios-wireguard-oracle.mjs";

export const REQUIRED_EMU_VERDICTS = [
    "emu-apk-manifest",
    "emu-apk-resources",
    "emu-boot-sandbox-proxy",
    "emu-launcher-insets-external-url",
    "emu-gateway-pkce-keystore",
    "emu-relaunch-reconnect",
    "emu-oauth-dismiss-cancel",
    "emu-process-death-signin",
    "emu-wireguard-cookies-fail-closed",
    "emu-back-navigation",
    "emu-keyboard-visibility",
    "emu-ime-byte-capture",
    "emu-chrome-devserver-f1",
    "emu-no-crash",
];

export const REQUIRED_EMU_RED_VERDICTS = [
    "emu-red-tampered-oauth-state",
    "emu-red-broken-host-cookie",
    "emu-red-retired-wg-route",
    "emu-red-tampered-keystore",
];

const REQUIRED_BACKUP_DOMAINS = [
    "root",
    "file",
    "database",
    "sharedpref",
    "external",
    "device_root",
    "device_file",
    "device_database",
    "device_sharedpref",
];

const ALLOWED_DUMP_RECEIVERS = new Set(["androidx.profileinstaller.ProfileInstallReceiver"]);
const ANDROIDX_DYNAMIC_RECEIVER_PERM = "app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION";
const SIGNATURE_PROTECTION_LEVEL = 0x2;

export function parseAaptXmlTree(rawText) {
    const lines = String(rawText ?? "").split(/\r?\n/);
    const root = { tag: "__root__", indent: -1, attrs: Object.create(null), children: [] };
    const stack = [root];

    for (const line of lines) {
        if (!line.trim()) continue;
        const indent = line.length - line.trimStart().length;
        const trimmed = line.trim();

        const elemMatch = /^E:\s+([^\s(]+)/.exec(trimmed);
        if (elemMatch) {
            const node = { tag: elemMatch[1], indent, attrs: Object.create(null), children: [] };
            while (stack.length > 1 && stack[stack.length - 1].indent >= indent) {
                stack.pop();
            }
            stack[stack.length - 1].children.push(node);
            stack.push(node);
            continue;
        }

        const attrMatch = /^A:\s+([^\s(=]+)(?:\([^)]*\))?=(.+)$/.exec(trimmed);
        if (attrMatch) {
            while (stack.length > 1 && stack[stack.length - 1].indent >= indent) {
                stack.pop();
            }
            const cur = stack[stack.length - 1];
            const key = attrMatch[1];
            const rawVal = attrMatch[2].trim();
            const unprefixed = rawVal.replace(/^\(type 0x[0-9a-fA-F]+\)/, "");
            const quoted = /^"((?:[^"\\]|\\.)*)"/.exec(rawVal);
            let value;
            if (quoted) {
                value = quoted[1].replace(/\\"/g, '"').replace(/\\\\/g, "\\");
            } else if (/^\(type 0x12\)0x0\b/.test(rawVal) || rawVal === "false") {
                value = false;
            } else if (/^\(type 0x12\)0xffffffff\b/.test(rawVal) || /^\(type 0x12\)0x1\b/.test(rawVal) || rawVal === "true") {
                value = true;
            } else {
                const hexMatch = /^0x([0-9a-fA-F]+)\b/.exec(unprefixed);
                const decMatch = /^(-?\d+)\b/.exec(unprefixed);
                if (hexMatch && !rawVal.startsWith("@")) {
                    value = Number.parseInt(hexMatch[1], 16);
                } else if (decMatch && !rawVal.startsWith("@")) {
                    value = Number.parseInt(decMatch[1], 10);
                } else {
                    value = rawVal;
                }
            }
            cur.attrs[key] = value;
            continue;
        }

        const textMatch = /^T:\s+(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)')/.exec(trimmed);
        if (textMatch) {
            while (stack.length > 1 && stack[stack.length - 1].indent >= indent) {
                stack.pop();
            }
            const cur = stack[stack.length - 1];
            const rawTxt = textMatch[1] ?? textMatch[2] ?? "";
            const txt = rawTxt.replace(/\\"/g, '"').replace(/\\'/g, "'").replace(/\\\\/g, "\\").trim();
            if (txt) {
                cur.text = cur.text ? `${cur.text}${txt}` : txt;
            }
        }
    }

    return root.children[0] ?? null;
}

function getAttr(node, name) {
    if (!node || !node.attrs) return undefined;
    if (name in node.attrs) return node.attrs[name];
    const prefixed = `http://schemas.android.com/apk/res/android:${name}`;
    if (prefixed in node.attrs) return node.attrs[prefixed];
    const shortPrefixed = `android:${name}`;
    if (shortPrefixed in node.attrs) return node.attrs[shortPrefixed];
    return undefined;
}

function childrenByTag(node, tag) {
    return (node?.children ?? []).filter((c) => c.tag === tag);
}

export function verifyApkManifestTree(xmlTreeText, { requireRelease = false } = {}) {
    const manifest = parseAaptXmlTree(xmlTreeText);
    assert.ok(manifest && manifest.tag === "manifest", "built APK AndroidManifest.xml root must be <manifest>");

    const permissions = manifest.children
        .filter((c) => c.tag === "uses-permission" || c.tag === "uses-permission-sdk-23")
        .map((c) => getAttr(c, "name"));
    assert.ok(
        permissions.includes("android.permission.INTERNET"),
        `built APK manifest must request INTERNET permission (got ${JSON.stringify(permissions)})`,
    );
    const extraPerms = permissions.filter((p) => p !== "android.permission.INTERNET");
    for (const perm of extraPerms) {
        assert.equal(
            perm,
            ANDROIDX_DYNAMIC_RECEIVER_PERM,
            `built APK manifest requested disallowed permission ${perm} (got ${JSON.stringify(permissions)})`,
        );
    }
    const declaredPerms = manifest.children.filter((c) => c.tag === "permission");
    for (const dp of declaredPerms) {
        assert.equal(
            getAttr(dp, "name"),
            ANDROIDX_DYNAMIC_RECEIVER_PERM,
            `built APK manifest declared unexpected permission ${getAttr(dp, "name")}`,
        );
        assert.equal(
            Number(getAttr(dp, "protectionLevel")),
            SIGNATURE_PROTECTION_LEVEL,
            `built APK permission ${ANDROIDX_DYNAMIC_RECEIVER_PERM} must use signature protectionLevel (0x2), got ${getAttr(dp, "protectionLevel")}`,
        );
    }
    if (extraPerms.includes(ANDROIDX_DYNAMIC_RECEIVER_PERM)) {
        assert.ok(
            declaredPerms.some((dp) => getAttr(dp, "name") === ANDROIDX_DYNAMIC_RECEIVER_PERM),
            `built APK requests ${ANDROIDX_DYNAMIC_RECEIVER_PERM} without a matching signature <permission> declaration`,
        );
    }

    const app = childrenByTag(manifest, "application")[0];
    assert.ok(app, "built APK AndroidManifest.xml missing <application>");
    assert.equal(getAttr(app, "allowBackup"), false, "built APK allowBackup must be false");
    assert.equal(getAttr(app, "usesCleartextTraffic"), false, "built APK usesCleartextTraffic must be false");
    assert.ok(getAttr(app, "networkSecurityConfig") !== undefined, "built APK missing networkSecurityConfig");
    assert.ok(getAttr(app, "dataExtractionRules") !== undefined, "built APK missing dataExtractionRules");
    if (requireRelease) {
        const debuggable = getAttr(app, "debuggable");
        assert.ok(
            debuggable === undefined || debuggable === false,
            `release APK must not set android:debuggable=${JSON.stringify(debuggable)}`,
        );
    }

    let mainActivity = null;
    let authActivity = null;

    for (const child of app.children) {
        const tag = child.tag;
        if (!["activity", "activity-alias", "service", "receiver", "provider"].includes(tag)) continue;
        const name = String(getAttr(child, "name") ?? "");
        const exported = getAttr(child, "exported");
        assert.ok(
            exported === undefined || typeof exported === "boolean",
            `built APK ${tag} ${name} must declare boolean android:exported, not ${JSON.stringify(exported)}`,
        );
        const hasIntentFilter = childrenByTag(child, "intent-filter").length > 0;
        const effectivelyExported = exported === true || (exported === undefined && hasIntentFilter);

        if (tag === "service") {
            assert.ok(!effectivelyExported, `built APK must not export service ${name}`);
            for (const f of childrenByTag(child, "intent-filter")) {
                for (const act of childrenByTag(f, "action")) {
                    assert.notEqual(
                        getAttr(act, "name"),
                        "android.net.VpnService",
                        `built APK must not declare VpnService (${name})`,
                    );
                }
            }
            continue;
        }
        if (tag === "provider") {
            assert.ok(!effectivelyExported, `built APK must not export provider ${name}`);
            continue;
        }
        if (tag === "activity-alias") {
            assert.ok(!effectivelyExported, `built APK must not export activity-alias ${name}`);
            continue;
        }
        if (tag === "receiver") {
            if (effectivelyExported) {
                const perm = getAttr(child, "permission");
                assert.ok(
                    ALLOWED_DUMP_RECEIVERS.has(name) && perm === "android.permission.DUMP",
                    `built APK exported receiver ${name} is not allowed (permission=${String(perm)})`,
                );
            }
            continue;
        }
        if (tag === "activity") {
            if (name === ".MainActivity" || name === "app.chan.android.MainActivity") {
                mainActivity = child;
            } else if (name === ".AuthCallbackActivity" || name === "app.chan.android.AuthCallbackActivity") {
                authActivity = child;
            } else {
                assert.ok(!effectivelyExported, `built APK must not export extra activity ${name}`);
            }
        }
    }

    assert.ok(mainActivity, "built APK missing MainActivity");
    assert.equal(getAttr(mainActivity, "exported"), true, "MainActivity must be exported");
    const softInput = Number(getAttr(mainActivity, "windowSoftInputMode") ?? 0);
    assert.ok((softInput & 0x10) !== 0, `MainActivity windowSoftInputMode must include adjustResize (0x10), got 0x${softInput.toString(16)}`);

    assert.ok(authActivity, "built APK missing AuthCallbackActivity");
    assert.equal(getAttr(authActivity, "exported"), true, "AuthCallbackActivity must be exported");
    assert.equal(getAttr(authActivity, "noHistory"), true, "AuthCallbackActivity must set noHistory=true");
    const authFilters = childrenByTag(authActivity, "intent-filter");
    assert.equal(authFilters.length, 1, "AuthCallbackActivity must have exactly one intent-filter");
    const dataNodes = childrenByTag(authFilters[0], "data");
    assert.equal(dataNodes.length, 1, "AuthCallbackActivity must pin one exact <data> element");
    assert.equal(getAttr(dataNodes[0], "scheme"), "chan", "AuthCallbackActivity scheme must be chan");
    assert.equal(getAttr(dataNodes[0], "host"), "auth", "AuthCallbackActivity host must be auth");
    assert.equal(getAttr(dataNodes[0], "path"), "/callback", "AuthCallbackActivity path must be /callback");
    assert.equal(getAttr(dataNodes[0], "pathPrefix"), undefined, "AuthCallbackActivity must not use pathPrefix");
    assert.equal(getAttr(dataNodes[0], "pathPattern"), undefined, "AuthCallbackActivity must not use pathPattern");

    const exportedActivities = app.children
        .filter((c) => c.tag === "activity" && getAttr(c, "exported") === true)
        .map((c) => String(getAttr(c, "name")));

    return {
        permissions,
        exportedActivities,
        debuggable: getAttr(app, "debuggable") === true,
    };
}

export function extractResourceEntriesFromAaptDump(resourcesDumpText, resourceName) {
    const lines = String(resourcesDumpText ?? "").split(/\r?\n/);
    const entries = [];
    let inTarget = false;

    for (const line of lines) {
        const resHeader = /^\s*resource\s+0x[0-9a-fA-F]+\s+([^\s]+)\s*$/.exec(line);
        if (resHeader) {
            inTarget = resHeader[1] === resourceName || resHeader[1].endsWith(`:${resourceName}`);
            continue;
        }
        if (!inTarget) continue;
        if (/^\s*(?:type|Package)\b/.test(line)) {
            inTarget = false;
            continue;
        }
        const entryMatch = /^\s*\(([^)]*)\)\s+\(file\)\s+([^\s]+)\s+type=XML\b/.exec(line);
        if (entryMatch) {
            entries.push({ config: entryMatch[1] || "default", path: entryMatch[2], kind: "file" });
            continue;
        }
        const aliasMatch = /^\s*\(([^)]*)\)\s+(@[^\s]+|[^\s].*)$/.exec(line);
        if (aliasMatch) {
            entries.push({ config: aliasMatch[1] || "default", path: aliasMatch[2].trim(), kind: "other" });
        }
    }
    return entries;
}

export function verifyPackagedNetworkSecurityTree(xmlTreeText) {
    const root = parseAaptXmlTree(xmlTreeText);
    assert.ok(root && root.tag === "network-security-config", "packaged network_security_config root invalid");
    assert.equal(
        childrenByTag(root, "debug-overrides").length,
        0,
        "packaged network_security_config must not contain debug-overrides",
    );
    const baseConfigs = childrenByTag(root, "base-config");
    assert.equal(baseConfigs.length, 1, "packaged network_security_config must have exactly one base-config");
    assert.equal(
        getAttr(baseConfigs[0], "cleartextTrafficPermitted"),
        false,
        "packaged base-config must forbid cleartext",
    );
    const certs = childrenByTag(baseConfigs[0], "trust-anchors").flatMap((ta) => childrenByTag(ta, "certificates"));
    assert.ok(certs.length > 0, "packaged base-config must declare system trust-anchors");
    for (const cert of certs) {
        assert.equal(getAttr(cert, "src"), "system", `packaged trust-anchor must be system only (got ${getAttr(cert, "src")})`);
    }
    const domains = [];
    for (const dc of childrenByTag(root, "domain-config")) {
        assert.equal(childrenByTag(dc, "domain-config").length, 0, "packaged domain-config must not nest");
        assert.equal(childrenByTag(dc, "trust-anchors").length, 0, "packaged domain-config must not override trust-anchors");
        for (const d of childrenByTag(dc, "domain")) {
            assert.equal(getAttr(d, "includeSubdomains"), false, `domain ${d.text} must set includeSubdomains=false`);
            domains.push(d.text);
        }
    }
    assert.deepEqual(
        [...domains].sort(),
        ["127.0.0.1", "localhost"],
        `packaged domain-config must allow only 127.0.0.1 and localhost (got ${JSON.stringify(domains)})`,
    );
}

export function verifyPackagedDataExtractionTree(xmlTreeText) {
    const root = parseAaptXmlTree(xmlTreeText);
    assert.ok(root && root.tag === "data-extraction-rules", "packaged data_extraction_rules root invalid");
    for (const sectionName of ["cloud-backup", "device-transfer"]) {
        const sections = childrenByTag(root, sectionName);
        assert.equal(sections.length, 1, `packaged data_extraction_rules must have one <${sectionName}>`);
        assert.equal(
            childrenByTag(sections[0], "include").length,
            0,
            `packaged <${sectionName}> must have zero <include> rules`,
        );
        const excluded = new Set(
            childrenByTag(sections[0], "exclude")
                .filter((e) => getAttr(e, "path") === ".")
                .map((e) => getAttr(e, "domain")),
        );
        for (const domain of REQUIRED_BACKUP_DOMAINS) {
            assert.ok(excluded.has(domain), `packaged <${sectionName}> missing exclude domain=${domain}`);
        }
    }
}

export function verifyApkResourceConfigs(resourcesDumpText, xmlTreesByPath) {
    const netsecEntries = extractResourceEntriesFromAaptDump(resourcesDumpText, "xml/network_security_config");
    assert.equal(
        netsecEntries.length,
        1,
        `expected exactly 1 xml/network_security_config entry (default only), got ${JSON.stringify(netsecEntries)}`,
    );
    assert.equal(netsecEntries[0].kind, "file", `xml/network_security_config must be a file, not alias (${JSON.stringify(netsecEntries[0])})`);
    assert.equal(
        netsecEntries[0].config,
        "default",
        `xml/network_security_config must have default config only, got (${netsecEntries[0].config})`,
    );
    const netsecTree = xmlTreesByPath[netsecEntries[0].path];
    assert.ok(netsecTree, `missing xmltree for packaged ${netsecEntries[0].path}`);
    verifyPackagedNetworkSecurityTree(netsecTree);

    const backupEntries = extractResourceEntriesFromAaptDump(resourcesDumpText, "xml/data_extraction_rules");
    assert.equal(
        backupEntries.length,
        1,
        `expected exactly 1 xml/data_extraction_rules entry (default only), got ${JSON.stringify(backupEntries)}`,
    );
    assert.equal(backupEntries[0].kind, "file", `xml/data_extraction_rules must be a file, not alias (${JSON.stringify(backupEntries[0])})`);
    assert.equal(
        backupEntries[0].config,
        "default",
        `xml/data_extraction_rules must have default config only, got (${backupEntries[0].config})`,
    );
    const backupTree = xmlTreesByPath[backupEntries[0].path];
    assert.ok(backupTree, `missing xmltree for packaged ${backupEntries[0].path}`);
    verifyPackagedDataExtractionTree(backupTree);

    return {
        networkSecurityPath: netsecEntries[0].path,
        dataExtractionPath: backupEntries[0].path,
    };
}

export function verifyEmulatorVerdicts(
    verdictText,
    { runnerRc = 0, required = REQUIRED_EMU_VERDICTS, liveRedProbes = false } = {},
) {
    const text = String(verdictText ?? "");
    assert.ok(text.trim().length > 0, "emu-verdicts.txt is empty");

    const lines = text
        .split(/\r?\n/)
        .map((line) => line.trim())
        .filter((line) => line.length > 0);

    const failLines = lines.filter((line) => /^verdict [^ ]+ [^ ]+ 1 FAIL(?:\s|$)/.test(line));
    assert.equal(failLines.length, 0, `emulator verdicts contain FAIL: ${failLines.join("; ")}`);

    const prereqLines = lines.filter((line) => /^verdict [^ ]+ [^ ]+ 2 PREREQ(?:\s|$)/.test(line));
    assert.equal(prereqLines.length, 0, `emulator verdicts contain PREREQ: ${prereqLines.join("; ")}`);

    const passLines = lines.filter((line) => /^verdict [^ ]+ [^ ]+ 0 PASS /.test(line));
    assert.ok(passLines.length > 0, "emu-verdicts.txt contains zero PASS verdicts");

    const effectiveRequired = liveRedProbes
        ? [...new Set([...required, ...REQUIRED_EMU_RED_VERDICTS])]
        : [...required];

    const missing = [];
    for (const name of effectiveRequired) {
        const pattern = new RegExp(`^verdict tier4 ${name} 0 PASS `);
        if (!lines.some((line) => pattern.test(line))) {
            missing.push(name);
        }
    }
    assert.equal(missing.length, 0, `missing required Emulator PASS verdict(s): ${missing.join(", ")}`);
    assert.equal(Number(runnerRc), 0, `emulator runner exited with rc=${runnerRc}`);
    return { passCount: passLines.length, requiredCount: effectiveRequired.length };
}

export function verifyEmulatorLedger(ledger, { libraryId = "lib-e2e001" } = {}) {
    assert.ok(ledger && typeof ledger === "object" && !Array.isArray(ledger), "ledger must be a JSON object");
    assert.ok(Array.isArray(ledger.authorizeCalls) && ledger.authorizeCalls.length > 0, "ledger missing authorizeCalls");
    assert.equal(
        ledger.authorizeCalls[0]?.has_wg_key,
        true,
        `primary Android authorize call must carry a WireGuard public key (got ${JSON.stringify(ledger.authorizeCalls[0]?.has_wg_key)})`,
    );
    for (const call of ledger.authorizeCalls) {
        assert.equal(call.redirect_uri, "chan://auth/callback", `bad authorize redirect_uri: ${call.redirect_uri}`);
        assert.equal(call.code_challenge_method, "S256", `authorize must require PKCE S256 (got ${call.code_challenge_method})`);
        assert.ok(
            typeof call.label === "string" && call.label.startsWith("chan-android"),
            `Android authorize label must start with chan-android (got ${call.label})`,
        );
    }
    assert.ok(
        Array.isArray(ledger.redeemCalls) && ledger.redeemCalls.length > 0,
        "ledger missing successful PKCE redeem",
    );
    for (const redeem of ledger.redeemCalls) {
        assert.ok(
            redeem && redeem.code_present === true && redeem.matched === true,
            `ledger contains unmatched or forged PKCE redeem: ${JSON.stringify(redeem)}`,
        );
    }
    assert.ok(Array.isArray(ledger.entryCalls) && ledger.entryCalls.length > 0, "ledger missing /_chan/entry calls");
    assert.ok(Array.isArray(ledger.navigations) && ledger.navigations.length > 0, "ledger missing remote navigations");
    assert.equal(
        typeof ledger.tenantDirectHits,
        "number",
        "ledger missing numeric tenantDirectHits counter",
    );
    assert.equal(ledger.tenantDirectHits, 0, `protected tenant received direct non-WireGuard hits: ${ledger.tenantDirectHits}`);
    assert.equal(typeof ledger.tenantWgHits, "number", "ledger missing numeric tenantWgHits counter");
    assert.ok(Array.isArray(ledger.tenantRequests), "ledger missing tenantRequests array");
    const nonWgTenantReqs = ledger.tenantRequests.filter((r) => !r || r.transport !== "wireguard");
    assert.equal(
        nonWgTenantReqs.length,
        0,
        `ledger.tenantRequests contains non-WireGuard tenant request(s): ${JSON.stringify(nonWgTenantReqs[0])}`,
    );
    assert.ok(
        ledger.tenantRequests.some((r) => r.method === "POST" && r.path === "/_chan/entry"),
        "ledger missing WireGuard tenant POST /_chan/entry exchange",
    );
    assert.equal(
        ledger.tenantWgHits,
        ledger.tenantRequests.length,
        `ledger.tenantWgHits (${ledger.tenantWgHits}) must match WireGuard tenantRequests count (${ledger.tenantRequests.length})`,
    );

    for (const nav of ledger.navigations) {
        assert.ok(nav && typeof nav.url === "string" && nav.url.length > 0, "navigation entry missing url");
        assert.equal(
            nav.transport,
            "wireguard",
            `protected navigation must arrive over WireGuard transport (got ${JSON.stringify(nav.transport)} for ${nav.url})`,
        );
        const w = nav.params?.w;
        assert.ok(typeof w === "string" && w.length > 0, `navigation missing w param: ${nav.url}`);
        assert.equal(nav.params?.client_name, undefined, `client_name must be omitted on non-tmux nav: ${nav.url}`);
        if (w === "w-ctrl") {
            verifyWindowNavigationParams(nav.url, { windowId: w, kind: "control", libraryId });
        } else if (w === "w-hidden-ws") {
            verifyWindowNavigationParams(nav.url, { windowId: w, kind: "workspace", startTerminal: true, libraryId });
        } else {
            verifyWindowNavigationParams(nav.url, { windowId: w, kind: "terminal", tmux: false, libraryId });
        }
        assert.ok(
            nav.hasHostGateCookie && nav.hasHostCsrfCookie,
            `protected navigation missing __Host-devserver_gate and __Host-devserver_csrf cookies: ${nav.url}`,
        );
    }

    return {
        authorizeCount: ledger.authorizeCalls.length,
        navigationCount: ledger.navigations.length,
    };
}

export const EXPECTED_IME_CASES = {
    GboardTap: "g ",
    O2: "\x121%",
    O3: "hel\x12",
    O5: "ls\r1",
    O7: "\x12",
    O8: "\x12\x12",
    O9: "\x01\x01\x051",
    O11: "\x01\x02",
};

export const ALLOWED_EXTRA_IME_CASES = ["N3-obs"];

const PRIMARY_TAB_IME_CASES = new Set(["GboardTap", "O2", "O3", "O5", "O7", "O8", "O9"]);

export function verifyPtyByteCapture(
    jsonlText,
    { expectedCases = EXPECTED_IME_CASES, allowedExtraCases = ALLOWED_EXTRA_IME_CASES } = {},
) {
    const lines = String(jsonlText ?? "")
        .split(/\r?\n/)
        .map((l) => l.trim())
        .filter((l) => l.length > 0);
    assert.ok(lines.length > 0, "pty-bytes.jsonl is empty");

    const expectedNames = new Set(Object.keys(expectedCases));
    const allowedExtras = new Set(allowedExtraCases);
    const entries = lines.map((line) => JSON.parse(line));
    const hasSessionIds = entries.some((entry) => entry && entry.sessionId !== undefined);
    const byCase = new Map();
    const sessionsByCase = new Map();
    for (const entry of entries) {
        const caseId = String(entry.case ?? "");
        assert.ok(
            caseId.length > 0 && (expectedNames.has(caseId) || allowedExtras.has(caseId)),
            `pty-bytes.jsonl contains unexpected stray case marker: ${JSON.stringify(caseId)}`,
        );
        if (hasSessionIds) {
            assert.ok(
                typeof entry.sessionId === "string" && entry.sessionId.length > 0,
                `pty-bytes.jsonl entry for ${caseId} missing sessionId`,
            );
            const prevSession = sessionsByCase.get(caseId);
            if (prevSession !== undefined) {
                assert.equal(
                    entry.sessionId,
                    prevSession,
                    `IME case ${caseId} split across multiple PTY sessions (${prevSession} vs ${entry.sessionId})`,
                );
            } else {
                sessionsByCase.set(caseId, entry.sessionId);
            }
        }
        let text = "";
        if (typeof entry.hex === "string") {
            text = Buffer.from(entry.hex, "hex").toString("latin1");
        } else if (typeof entry.data === "string") {
            text = entry.data;
        }
        byCase.set(caseId, (byCase.get(caseId) ?? "") + text);
    }

    if (hasSessionIds) {
        let primarySession = undefined;
        for (const primaryCase of PRIMARY_TAB_IME_CASES) {
            if (sessionsByCase.has(primaryCase)) {
                primarySession = sessionsByCase.get(primaryCase);
                break;
            }
        }
        if (primarySession !== undefined) {
            for (const caseId of Object.keys(expectedCases)) {
                const sess = sessionsByCase.get(caseId);
                if (sess === undefined) continue;
                if (PRIMARY_TAB_IME_CASES.has(caseId)) {
                    assert.equal(
                        sess,
                        primarySession,
                        `IME case ${caseId} arrived on unexpected PTY session ${sess} (expected ${primarySession})`,
                    );
                } else if (caseId === "O11") {
                    assert.notEqual(
                        sess,
                        primarySession,
                        `IME case O11 must arrive on the second terminal tab session, not ${primarySession}`,
                    );
                }
            }
        }
    }

    const summary = {};
    for (const [caseId, expected] of Object.entries(expectedCases)) {
        const actual = byCase.get(caseId);
        assert.ok(actual !== undefined, `pty-bytes.jsonl missing case ${caseId}`);
        assert.equal(
            actual,
            expected,
            `IME case ${caseId} PTY byte mismatch: expected ${JSON.stringify(expected)} (${Buffer.from(expected, "latin1").toString("hex")}), got ${JSON.stringify(actual)} (${Buffer.from(actual, "latin1").toString("hex")})`,
        );
        summary[caseId] = Buffer.from(actual, "latin1").toString("hex");
    }

    return summary;
}

function readText(path, label) {
    assert.ok(path && existsSync(path), `${label} missing at ${path ?? "(unset)"}`);
    return readFileSync(path, "utf8");
}

function splitFlags(rawArgs) {
    let liveRedProbes = false;
    const positional = [];
    for (const arg of rawArgs) {
        if (arg === "--live-red-probes") {
            liveRedProbes = true;
        } else {
            positional.push(arg);
        }
    }
    return { positional, liveRedProbes };
}

function main([cmd, ...rawArgs]) {
    const { positional: args, liveRedProbes } = splitFlags(rawArgs);
    if (cmd === "check-verdicts") {
        const [verdictFile, rcArg = "0"] = args;
        const res = verifyEmulatorVerdicts(readText(verdictFile, "emu-verdicts.txt"), {
            runnerRc: Number(rcArg),
            liveRedProbes,
        });
        console.log(`verified ${res.passCount} PASS verdicts covering all ${res.requiredCount} required Emulator checks`);
    } else if (cmd === "check-ledger") {
        const [ledgerFile] = args;
        const ledger = JSON.parse(readText(ledgerFile, "ledger.json"));
        const res = verifyEmulatorLedger(ledger);
        console.log(`validated ${res.navigationCount} navigation(s) and ${res.authorizeCount} authorize call(s)`);
    } else if (cmd === "check-pty") {
        const [ptyFile] = args;
        const res = verifyPtyByteCapture(readText(ptyFile, "pty-bytes.jsonl"));
        console.log(`validated ${Object.keys(res).length} IME PTY byte capture case(s)`);
    } else if (cmd === "check-apk-manifest") {
        const [treeFile, mode = "debug"] = args;
        const res = verifyApkManifestTree(readText(treeFile, "manifest-xmltree.txt"), {
            requireRelease: mode === "release",
        });
        console.log(
            `validated APK manifest (permissions=${res.permissions.join(",")}, exported=${res.exportedActivities.join(",")}, debuggable=${res.debuggable})`,
        );
    } else if (cmd === "check-apk-resources") {
        const [resourcesDumpFile, treesJsonFile] = args;
        const dump = readText(resourcesDumpFile, "resources-dump.txt");
        const trees = JSON.parse(readText(treesJsonFile, "resource-trees.json"));
        const res = verifyApkResourceConfigs(dump, trees);
        console.log(
            `validated packaged security resources (netsec=${res.networkSecurityPath}, backup=${res.dataExtractionPath})`,
        );
    } else if (cmd === "check-all") {
        const [verdictFile, ledgerFile, ptyFile, rcArg = "0"] = args;
        const vRes = verifyEmulatorVerdicts(readText(verdictFile, "emu-verdicts.txt"), {
            runnerRc: Number(rcArg),
            liveRedProbes,
        });
        const lRes = verifyEmulatorLedger(JSON.parse(readText(ledgerFile, "ledger.json")));
        const pRes = verifyPtyByteCapture(readText(ptyFile, "pty-bytes.jsonl"));
        console.log(
            `validated ${vRes.passCount} PASS verdicts (required ${vRes.requiredCount}), ${lRes.navigationCount} navigation(s), and ${Object.keys(pRes).length} IME PTY byte case(s)`,
        );
    } else {
        throw new Error(
            "usage: emulator-smoke-oracle.mjs check-verdicts|check-ledger|check-pty|check-apk-manifest|check-apk-resources|check-all [--live-red-probes] ...",
        );
    }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
    try {
        main(process.argv.slice(2));
    } catch (error) {
        console.error(`emulator-smoke-oracle: ${String(error?.message ?? error).split("\n")[0]}`);
        process.exitCode = 1;
    }
}
