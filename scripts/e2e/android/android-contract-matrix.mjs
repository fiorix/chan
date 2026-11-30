// Structured 3-tier E2E contract verifier for chan-android.
// Verifies static Android project security/manifest/ACL/config contracts against a
// target repo root (`--repo` or `CHAN_ANDROID_E2E_REPO`), plus live in-process
// mock-gateway and WireGuard oracle checks reusing scripts/e2e/ios modules.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { EventEmitter } from "node:events";
import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { createMockGatewayServer } from "../ios/mock-gateway.mjs";
import {
    buildPeerFixture,
    verifyEnrollmentRedeemMatch,
    verifyPeerRouting,
    verifyStoppedTunnelView,
    verifyWindowNavigationParams,
} from "../ios/ios-wireguard-oracle.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const defaultRepoRoot = resolve(here, "../../..");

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

const REQUIRED_GATEWAY_COMMANDS = [
    "native_vocabulary",
    "focus_library_window",
    "create_library_window",
    "open_new_window",
    "toggle_launcher_panel",
    "show_computers_for_window",
    "reconnect_devserver_for_window",
    "abandon_devserver_for_window",
];

export const FAULT_NAMES = [
    "cleartext-base",
    "cleartext-extra-domain",
    "cleartext-subdomains",
    "cleartext-user-ca",
    "cleartext-debug-overrides",
    "manifest-allow-backup",
    "manifest-uses-cleartext",
    "manifest-vpn-permission",
    "manifest-storage-permission",
    "manifest-auth-no-history",
    "manifest-auth-bad-path",
    "manifest-auth-not-exported",
    "manifest-main-no-adjust-resize",
    "data-extraction-include",
    "data-extraction-missing-transfer",
    "cap-wildcard-remote",
    "cap-leaks-csrf",
    "cap-permission-drift",
    "cap-non-main-window",
    "app-toml-drift",
    "tauri-csp-mismatch",
    "tauri-version-mismatch",
    "tauri-min-sdk-low",
    "tauri-non-empty-windows",
    "gradle-missing-webkit",
    "gradle-min-sdk-low",
];

function decodeXmlEntities(text) {
    return text.replace(/&(amp|lt|gt|quot|apos);/g, (_, name) => {
        if (name === "amp") return "&";
        if (name === "lt") return "<";
        if (name === "gt") return ">";
        if (name === "quot") return '"';
        return "'";
    });
}

export function parseXml(rawXml) {
    let src = String(rawXml).replace(/^\uFEFF/, "");
    // Strip XML processing instructions and comments strictly, rejecting unclosed ones.
    let cleaned = "";
    let i = 0;
    while (i < src.length) {
        if (src.startsWith("<!--", i)) {
            const end = src.indexOf("-->", i + 4);
            if (end === -1) throw new Error("unterminated XML comment");
            i = end + 3;
            continue;
        }
        if (src.startsWith("<?", i)) {
            const end = src.indexOf("?>", i + 2);
            if (end === -1) throw new Error("unterminated XML processing instruction");
            i = end + 2;
            continue;
        }
        cleaned += src[i];
        i += 1;
    }

    const len = cleaned.length;
    let pos = 0;

    function skipWs() {
        while (pos < len && /\s/.test(cleaned[pos])) pos += 1;
    }

    function readName() {
        const start = pos;
        while (pos < len && /[A-Za-z0-9_.:-]/.test(cleaned[pos])) pos += 1;
        if (pos === start) throw new Error(`expected XML name at offset ${pos}`);
        return cleaned.slice(start, pos);
    }

    function parseElement() {
        if (cleaned[pos] !== "<" || cleaned[pos + 1] === "/") {
            throw new Error(`expected opening XML tag at offset ${pos}`);
        }
        pos += 1;
        const tag = readName();
        const attrs = Object.create(null);

        while (pos < len) {
            skipWs();
            if (cleaned.startsWith("/>", pos)) {
                pos += 2;
                return { tag, attrs, children: [], text: "" };
            }
            if (cleaned[pos] === ">") {
                pos += 1;
                break;
            }
            const attrName = readName();
            skipWs();
            if (cleaned[pos] !== "=") {
                throw new Error(`expected '=' after attribute ${attrName} on <${tag}>`);
            }
            pos += 1;
            skipWs();
            const quote = cleaned[pos];
            if (quote !== '"' && quote !== "'") {
                throw new Error(`expected quoted value for attribute ${attrName} on <${tag}>`);
            }
            pos += 1;
            const valStart = pos;
            while (pos < len && cleaned[pos] !== quote) pos += 1;
            if (pos >= len) {
                throw new Error(`unterminated attribute value for ${attrName} on <${tag}>`);
            }
            const val = decodeXmlEntities(cleaned.slice(valStart, pos));
            pos += 1;
            if (Object.hasOwn(attrs, attrName)) {
                throw new Error(`duplicate attribute ${attrName} on <${tag}>`);
            }
            attrs[attrName] = val;
        }

        const children = [];
        let text = "";
        while (pos < len) {
            if (cleaned.startsWith("</", pos)) {
                pos += 2;
                const closeTag = readName();
                skipWs();
                if (cleaned[pos] !== ">") {
                    throw new Error(`expected '>' for closing tag </${closeTag}>`);
                }
                pos += 1;
                if (closeTag !== tag) {
                    throw new Error(`mismatched XML closing tag </${closeTag}> for <${tag}>`);
                }
                return { tag, attrs, children, text };
            }
            if (cleaned[pos] === "<") {
                children.push(parseElement());
                continue;
            }
            const textStart = pos;
            while (pos < len && cleaned[pos] !== "<") pos += 1;
            text += decodeXmlEntities(cleaned.slice(textStart, pos));
        }
        throw new Error(`unterminated XML element <${tag}>`);
    }

    skipWs();
    const root = parseElement();
    skipWs();
    if (pos !== len) {
        throw new Error(`unexpected trailing content after </${root.tag}>`);
    }
    return root;
}

export function findChildren(node, tag) {
    return (node?.children ?? []).filter((c) => c.tag === tag);
}

export function findAll(node, tag, out = []) {
    if (!node) return out;
    if (node.tag === tag) out.push(node);
    for (const child of node.children ?? []) {
        findAll(child, tag, out);
    }
    return out;
}

export function parseJson5(rawText) {
    const src = String(rawText);
    let out = "";
    let inString = false;
    let escape = false;
    let i = 0;
    while (i < src.length) {
        const ch = src[i];
        if (inString) {
            out += ch;
            if (escape) {
                escape = false;
            } else if (ch === "\\") {
                escape = true;
            } else if (ch === '"') {
                inString = false;
            }
            i += 1;
            continue;
        }
        if (ch === '"') {
            inString = true;
            out += ch;
            i += 1;
            continue;
        }
        if (ch === "/" && src[i + 1] === "/") {
            while (i < src.length && src[i] !== "\n") i += 1;
            continue;
        }
        if (ch === "/" && src[i + 1] === "*") {
            const end = src.indexOf("*/", i + 2);
            if (end === -1) throw new Error("unterminated block comment in json5");
            i = end + 2;
            continue;
        }
        out += ch;
        i += 1;
    }
    // Strip trailing commas before ] or } outside strings.
    const normalized = out.replace(/,(\s*[}\]])/g, "$1");
    return JSON.parse(normalized);
}

export function parseAppTomlPermissions(tomlText) {
    const map = new Map();
    const blocks = String(tomlText).split(/^\[\[permission\]\]\s*$/m).slice(1);
    for (const block of blocks) {
        const idMatch = /^\s*identifier\s*=\s*"([^"]+)"/m.exec(block);
        const allowMatch = /^\s*commands\.allow\s*=\s*\[([^\]]*)\]/ms.exec(block);
        if (!idMatch || !allowMatch) continue;
        const id = idMatch[1];
        assert.ok(!map.has(id), `duplicate permission identifier ${id} in permissions/app.toml`);
        const cmds = [];
        for (const item of allowMatch[1].matchAll(/"([^"]+)"/g)) {
            cmds.push(item[1]);
        }
        map.set(id, cmds);
    }
    return map;
}

function invoke(server, method, path, body = null, headers = {}) {
    const req = new EventEmitter();
    Object.assign(req, { method, url: path, headers });
    let response;
    const res = {
        writeHead(status, resHeaders = {}) {
            response = { status, headers: resHeaders };
        },
        end(chunk = "") {
            response.body = chunk;
        },
    };
    server.emit("request", req, res);
    if (body !== null) {
        req.emit("data", typeof body === "string" ? body : JSON.stringify(body));
    }
    req.emit("end");
    return response;
}

function s256(verifier) {
    return createHash("sha256").update(verifier).digest("base64url");
}

function sortedCopy(list) {
    return [...list].sort();
}

function readSetCookies(headers) {
    const raw = headers["set-cookie"];
    if (!raw) return [];
    return Array.isArray(raw) ? raw.map(String) : [String(raw)];
}

function assertHostPrefixCookieNoDomain(setCookieLines, cookieName, { expectHttpOnly = false } = {}) {
    const line = setCookieLines.find((c) => c.startsWith(`${cookieName}=`));
    assert.ok(line, `Set-Cookie must include ${cookieName}`);
    const attrs = line
        .split(";")
        .slice(1)
        .map((part) => part.trim());
    assert.ok(
        !attrs.some((a) => /^domain=/i.test(a)),
        `${cookieName} must not set Domain= (RFC 6265bis / Chromium CookieManager __Host- contract)`,
    );
    assert.ok(
        attrs.some((a) => a === "Path=/"),
        `${cookieName} must set Path=/`,
    );
    if (expectHttpOnly) {
        assert.ok(
            attrs.some((a) => /^httponly$/i.test(a)),
            `${cookieName} must set HttpOnly`,
        );
    }
    const pair = line.split(";")[0];
    return pair.slice(cookieName.length + 1);
}

export function validateNetworkSecurityConfig(xmlText) {
    const root = parseXml(xmlText);
    assert.equal(root.tag, "network-security-config", "root must be <network-security-config>");
    assert.equal(
        findAll(root, "debug-overrides").length,
        0,
        "network_security_config.xml must not define <debug-overrides>",
    );

    const baseConfigs = findChildren(root, "base-config");
    assert.equal(baseConfigs.length, 1, "network_security_config.xml must define exactly one <base-config>");
    const baseCfg = baseConfigs[0];
    assert.equal(
        baseCfg.attrs.cleartextTrafficPermitted,
        "false",
        "<base-config> must set cleartextTrafficPermitted=\"false\"",
    );

    for (const cert of findAll(root, "certificates")) {
        assert.equal(
            cert.attrs.src,
            "system",
            `trust anchor certificate src must be "system", got "${cert.attrs.src ?? ""}"`,
        );
        assert.notEqual(
            cert.attrs.overridePins,
            "true",
            "trust anchor certificate must not set overridePins=\"true\"",
        );
    }

    const domainConfigs = findChildren(root, "domain-config");
    const cleartextDomains = [];
    for (const cfg of domainConfigs) {
        const permitsCleartext = cfg.attrs.cleartextTrafficPermitted === "true";
        for (const dom of findChildren(cfg, "domain")) {
            const host = dom.text.trim();
            if (permitsCleartext) {
                assert.equal(
                    dom.attrs.includeSubdomains,
                    "false",
                    `cleartext domain "${host}" must set includeSubdomains="false"`,
                );
                assert.ok(
                    host === "127.0.0.1" || host === "localhost",
                    `cleartext traffic forbidden for non-loopback domain "${host}"`,
                );
                cleartextDomains.push(host);
            }
        }
    }
    assert.deepEqual(
        sortedCopy(cleartextDomains),
        ["127.0.0.1", "localhost"],
        "cleartext domain-config must allow exactly 127.0.0.1 and localhost",
    );
}

export function validateDataExtractionRules(xmlText) {
    const root = parseXml(xmlText);
    assert.equal(root.tag, "data-extraction-rules", "root must be <data-extraction-rules>");
    for (const sectionName of ["cloud-backup", "device-transfer"]) {
        const sections = findChildren(root, sectionName);
        assert.equal(sections.length, 1, `data_extraction_rules.xml must contain exactly one <${sectionName}>`);
        const section = sections[0];
        assert.equal(
            findAll(section, "include").length,
            0,
            `<${sectionName}> must not contain any <include> rule`,
        );
        const excluded = new Set();
        for (const ex of findChildren(section, "exclude")) {
            if (ex.attrs.path === ".") {
                excluded.add(ex.attrs.domain);
            }
        }
        for (const requiredDomain of REQUIRED_BACKUP_DOMAINS) {
            assert.ok(
                excluded.has(requiredDomain),
                `<${sectionName}> missing <exclude domain="${requiredDomain}" path="." />`,
            );
        }
    }
}

export function validateAndroidManifest(xmlText) {
    const root = parseXml(xmlText);
    assert.equal(root.tag, "manifest", "root must be <manifest>");

    const perms = findChildren(root, "uses-permission").map((n) => n.attrs["android:name"]);
    assert.deepEqual(
        perms,
        ["android.permission.INTERNET"],
        `AndroidManifest.xml must request only android.permission.INTERNET (got ${JSON.stringify(perms)})`,
    );

    const apps = findChildren(root, "application");
    assert.equal(apps.length, 1, "AndroidManifest.xml must contain exactly one <application>");
    const app = apps[0];
    assert.equal(app.attrs["android:allowBackup"], "false", "application must set android:allowBackup=\"false\"");
    assert.equal(
        app.attrs["android:fullBackupContent"],
        "false",
        "application must set android:fullBackupContent=\"false\"",
    );
    assert.equal(
        app.attrs["android:dataExtractionRules"],
        "@xml/data_extraction_rules",
        "application must reference @xml/data_extraction_rules",
    );
    assert.equal(
        app.attrs["android:networkSecurityConfig"],
        "@xml/network_security_config",
        "application must reference @xml/network_security_config",
    );
    assert.equal(
        app.attrs["android:usesCleartextTraffic"],
        "false",
        "application must set android:usesCleartextTraffic=\"false\"",
    );

    const activities = findChildren(app, "activity");
    const mainActivity = activities.find((a) =>
        [".MainActivity", "app.chan.android.MainActivity"].includes(a.attrs["android:name"]),
    );
    assert.ok(mainActivity, "AndroidManifest.xml must declare MainActivity");
    assert.equal(mainActivity.attrs["android:exported"], "true", "MainActivity must be exported");
    assert.equal(mainActivity.attrs["android:launchMode"], "singleTask", "MainActivity must use launchMode=\"singleTask\"");
    const softInputModes = String(mainActivity.attrs["android:windowSoftInputMode"] ?? "")
        .split("|")
        .map((s) => s.trim())
        .filter(Boolean);
    assert.ok(
        softInputModes.includes("adjustResize"),
        "MainActivity windowSoftInputMode must include adjustResize",
    );
    const mainFilter = findChildren(mainActivity, "intent-filter").find(
        (f) =>
            findChildren(f, "action").some((a) => a.attrs["android:name"] === "android.intent.action.MAIN") &&
            findChildren(f, "category").some((c) => c.attrs["android:name"] === "android.intent.category.LAUNCHER"),
    );
    assert.ok(mainFilter, "MainActivity must declare MAIN/LAUNCHER intent-filter");

    const authActivity = activities.find((a) =>
        [".AuthCallbackActivity", "app.chan.android.AuthCallbackActivity"].includes(a.attrs["android:name"]),
    );
    assert.ok(authActivity, "AndroidManifest.xml must declare AuthCallbackActivity");
    assert.equal(authActivity.attrs["android:exported"], "true", "AuthCallbackActivity must be exported");
    assert.equal(authActivity.attrs["android:noHistory"], "true", "AuthCallbackActivity must set android:noHistory=\"true\"");
    assert.equal(
        authActivity.attrs["android:theme"],
        "@android:style/Theme.NoDisplay",
        "AuthCallbackActivity must use @android:style/Theme.NoDisplay",
    );

    const authFilters = findChildren(authActivity, "intent-filter");
    assert.equal(authFilters.length, 1, "AuthCallbackActivity must define exactly one intent-filter");
    const af = authFilters[0];
    assert.ok(
        findChildren(af, "action").some((a) => a.attrs["android:name"] === "android.intent.action.VIEW"),
        "AuthCallbackActivity intent-filter must handle ACTION_VIEW",
    );
    const cats = new Set(findChildren(af, "category").map((c) => c.attrs["android:name"]));
    assert.ok(cats.has("android.intent.category.DEFAULT"), "AuthCallbackActivity must include DEFAULT category");
    assert.ok(cats.has("android.intent.category.BROWSABLE"), "AuthCallbackActivity must include BROWSABLE category");
    const dataNodes = findChildren(af, "data");
    assert.equal(dataNodes.length, 1, "AuthCallbackActivity must pin exactly one <data> URI");
    const data = dataNodes[0];
    assert.equal(data.attrs["android:scheme"], "chan", "AuthCallbackActivity scheme must be chan");
    assert.equal(data.attrs["android:host"], "auth", "AuthCallbackActivity host must be auth");
    assert.equal(data.attrs["android:path"], "/callback", "AuthCallbackActivity path must be /callback");
    for (const forbiddenAttr of [
        "android:pathPrefix",
        "android:pathPattern",
        "android:pathAdvancedPattern",
        "android:port",
        "android:mimeType",
    ]) {
        assert.equal(
            data.attrs[forbiddenAttr],
            undefined,
            `AuthCallbackActivity <data> must not set ${forbiddenAttr}`,
        );
    }

    // Ensure no other activity claims the chan:// scheme.
    for (const act of activities) {
        if (act === authActivity) continue;
        for (const d of findAll(act, "data")) {
            assert.notEqual(
                d.attrs["android:scheme"],
                "chan",
                `unexpected chan:// scheme on activity ${act.attrs["android:name"]}`,
            );
        }
    }
}

export function validateCapabilitiesParity(androidCapJson, iosCapJson) {
    assert.equal(androidCapJson.identifier, "android", "capabilities/android.json identifier must be android");
    assert.deepEqual(androidCapJson.windows, ["main"], 'capabilities/android.json windows must be ["main"]');
    assert.deepEqual(androidCapJson.windows, iosCapJson.windows, "Android capability windows must match iOS");
    const androidUrls = sortedCopy(androidCapJson.remote?.urls ?? []);
    const iosUrls = sortedCopy(iosCapJson.remote?.urls ?? []);
    assert.deepEqual(androidUrls, iosUrls, "capabilities/android.json remote.urls must match capabilities/ios.json");
    assert.deepEqual(
        androidUrls,
        ["http://127.0.0.1:*", "http://localhost:*"],
        "capabilities/android.json remote.urls must permit loopback only",
    );
    assert.ok(
        !androidUrls.some((u) => u.startsWith("https://") || u.includes("*://")),
        "capabilities/android.json must not include wildcard remote URLs",
    );
    assert.deepEqual(
        sortedCopy(androidCapJson.permissions ?? []),
        sortedCopy(iosCapJson.permissions ?? []),
        "capabilities/android.json permissions must match capabilities/ios.json authority",
    );
    assert.ok(
        !androidCapJson.permissions.includes("allow-gateway-csrf-token"),
        "loopback capability must exclude remote-only allow-gateway-csrf-token",
    );
    assert.ok(
        !androidCapJson.permissions.includes("allow-focus-library-window"),
        "loopback capability must exclude remote-only allow-focus-library-window",
    );
    assert.ok(
        androidCapJson.permissions.includes("allow-mobile-deliver-pending-show-card"),
        "loopback capability must include allow-mobile-deliver-pending-show-card",
    );
    assert.ok(
        androidCapJson.permissions.includes("allow-toggle-launcher-panel"),
        "loopback capability must include allow-toggle-launcher-panel",
    );
}

export function validateAppTomlParity(androidPerms, iosPerms) {
    assert.deepEqual(
        sortedCopy(androidPerms.keys()),
        sortedCopy(iosPerms.keys()),
        "mobile/android/permissions/app.toml permission IDs must match iOS",
    );
    for (const [id, iosCmds] of iosPerms.entries()) {
        assert.deepEqual(
            androidPerms.get(id),
            iosCmds,
            `mobile/android/permissions/app.toml commands.allow mismatch for ${id}`,
        );
    }
    for (const cmd of REQUIRED_GATEWAY_COMMANDS) {
        const permId = `allow-${cmd.replaceAll("_", "-")}`;
        assert.ok(
            androidPerms.get(permId)?.includes(cmd),
            `permissions/app.toml missing required gateway command ${cmd} under ${permId}`,
        );
    }
    assert.ok(
        androidPerms.get("allow-gateway-csrf-token")?.includes("gateway_csrf_token"),
        "permissions/app.toml missing allow-gateway-csrf-token",
    );
    assert.ok(
        androidPerms.get("allow-mobile-deliver-pending-show-card")?.includes("mobile_deliver_pending_show_card"),
        "permissions/app.toml missing allow-mobile-deliver-pending-show-card",
    );
}

export function validateTauriConfParity(androidConf, iosConf) {
    assert.equal(androidConf.identifier, "app.chan.android", "Android tauri.conf identifier must be app.chan.android");
    assert.match(
        String(androidConf.version ?? ""),
        /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/,
        "Android tauri.conf version must be valid semver",
    );
    assert.equal(androidConf.version, iosConf.version, "Android tauri.conf version pin must match iOS");
    assert.equal(androidConf.app?.withGlobalTauri, true, "Android tauri.conf must set app.withGlobalTauri=true");
    assert.deepEqual(androidConf.app?.windows, [], "Android tauri.conf must set app.windows=[]");
    const androidCsp = androidConf.app?.security?.csp;
    const iosCsp = iosConf.app?.security?.csp;
    assert.ok(typeof androidCsp === "string" && androidCsp.length > 0, "Android tauri.conf CSP must be non-empty");
    assert.equal(androidCsp, iosCsp, "Android tauri.conf CSP must match iOS");
    assert.equal(androidConf.bundle?.android?.minSdkVersion, 28, "Android tauri.conf minSdkVersion must be 28");
}

export function validateBuildGradle(gradleText, expectedVersion, tauriPropertiesText = null) {
    const src = String(gradleText);
    assert.match(src, /namespace\s*=\s*"app\.chan\.android"/, "build.gradle.kts namespace must be app.chan.android");
    assert.match(
        src,
        /applicationId\s*=\s*"app\.chan\.android"/,
        "build.gradle.kts applicationId must be app.chan.android",
    );
    const minSdk = Number(/\bminSdk\s*=\s*(\d+)\b/.exec(src)?.[1]);
    const compileSdk = Number(/\bcompileSdk\s*=\s*(\d+)\b/.exec(src)?.[1]);
    const targetSdk = Number(/\btargetSdk\s*=\s*(\d+)\b/.exec(src)?.[1]);
    assert.equal(minSdk, 28, `build.gradle.kts minSdk must be 28 (got ${minSdk})`);
    assert.ok(targetSdk >= 35, `build.gradle.kts targetSdk must be >= 35 (got ${targetSdk})`);
    assert.ok(
        compileSdk >= 35 && compileSdk >= targetSdk,
        `build.gradle.kts compileSdk must be >= 35 and >= targetSdk (got compileSdk=${compileSdk}, targetSdk=${targetSdk})`,
    );
    assert.match(
        src,
        /implementation\("androidx\.webkit:webkit:1\.12\.1"\)/,
        "build.gradle.kts must pin androidx.webkit:webkit:1.12.1",
    );
    assert.match(
        src,
        /implementation\("androidx\.browser:browser:1\.8\.0"\)/,
        "build.gradle.kts must pin androidx.browser:browser:1.8.0",
    );
    assert.ok(
        src.includes(`"tauri.android.versionName", "${expectedVersion}"`),
        `build.gradle.kts default versionName must match ${expectedVersion}`,
    );
    assert.ok(
        !/\b(storePassword|keyPassword)\s*=\s*"[^"]+"/.test(src),
        "build.gradle.kts must not hardcode signing passwords",
    );
    if (tauriPropertiesText !== null) {
        const m = /^\s*tauri\.android\.versionName\s*=\s*([^\r\n]+)$/m.exec(tauriPropertiesText);
        assert.ok(m, "tauri.properties must declare tauri.android.versionName");
        assert.equal(m[1].trim(), expectedVersion, "tauri.properties versionName must match tauri.conf.json5");
    }
}

export function writeFixtureRepo(destDir, { fault = null, iosSourceRepo = defaultRepoRoot } = {}) {
    if (fault !== null && !FAULT_NAMES.includes(fault)) {
        throw new Error(`unknown fixture fault: ${fault}`);
    }
    const iosConfPath = join(iosSourceRepo, "mobile/ios/tauri.conf.json5");
    const iosCapPath = join(iosSourceRepo, "mobile/ios/capabilities/ios.json");
    const iosTomlPath = join(iosSourceRepo, "mobile/ios/permissions/app.toml");
    const iosConf = parseJson5(readFileSync(iosConfPath, "utf8"));
    const iosCap = JSON.parse(readFileSync(iosCapPath, "utf8"));
    const iosToml = readFileSync(iosTomlPath, "utf8");

    mkdirSync(join(destDir, "mobile/ios/capabilities"), { recursive: true });
    mkdirSync(join(destDir, "mobile/ios/permissions"), { recursive: true });
    copyFileSync(iosConfPath, join(destDir, "mobile/ios/tauri.conf.json5"));
    copyFileSync(iosCapPath, join(destDir, "mobile/ios/capabilities/ios.json"));
    copyFileSync(iosTomlPath, join(destDir, "mobile/ios/permissions/app.toml"));

    const androidRoot = join(destDir, "mobile/android");
    const mainDir = join(androidRoot, "gen/android/app/src/main");
    const xmlDir = join(mainDir, "res/xml");
    mkdirSync(join(androidRoot, "capabilities"), { recursive: true });
    mkdirSync(join(androidRoot, "permissions"), { recursive: true });
    mkdirSync(xmlDir, { recursive: true });

    let tauriConf = {
        $schema: "https://schema.tauri.app/config/2",
        productName: "Chan",
        version: iosConf.version,
        identifier: "app.chan.android",
        build: { frontendDist: "dist", devUrl: null, beforeDevCommand: null, beforeBuildCommand: null },
        app: {
            withGlobalTauri: true,
            windows: [],
            security: { csp: iosConf.app.security.csp },
        },
        bundle: {
            active: true,
            targets: "all",
            android: { minSdkVersion: 28 },
        },
    };

    let androidCap = {
        $schema: "../gen/schemas/android-schema.json",
        identifier: "android",
        description: "Fixture Android single-webview capability.",
        remote: { urls: [...iosCap.remote.urls] },
        windows: [...iosCap.windows],
        permissions: [...iosCap.permissions],
    };

    let androidToml = iosToml;

    let networkSecurityXml = `<?xml version="1.0" encoding="utf-8"?>
<network-security-config>
    <base-config cleartextTrafficPermitted="false">
        <trust-anchors>
            <certificates src="system" />
        </trust-anchors>
    </base-config>
    <domain-config cleartextTrafficPermitted="true">
        <domain includeSubdomains="false">127.0.0.1</domain>
        <domain includeSubdomains="false">localhost</domain>
    </domain-config>
</network-security-config>
`;

    let dataExtractionXml = `<?xml version="1.0" encoding="utf-8"?>
<data-extraction-rules>
    <cloud-backup>
${REQUIRED_BACKUP_DOMAINS.map((d) => `        <exclude domain="${d}" path="." />`).join("\n")}
    </cloud-backup>
    <device-transfer>
${REQUIRED_BACKUP_DOMAINS.map((d) => `        <exclude domain="${d}" path="." />`).join("\n")}
    </device-transfer>
</data-extraction-rules>
`;

    let manifestXml = `<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <uses-permission android:name="android.permission.INTERNET" />
    <application
        android:allowBackup="false"
        android:fullBackupContent="false"
        android:dataExtractionRules="@xml/data_extraction_rules"
        android:networkSecurityConfig="@xml/network_security_config"
        android:usesCleartextTraffic="false">
        <activity
            android:name=".MainActivity"
            android:launchMode="singleTask"
            android:windowSoftInputMode="adjustResize"
            android:exported="true">
            <intent-filter>
                <action android:name="android.intent.action.MAIN" />
                <category android:name="android.intent.category.LAUNCHER" />
            </intent-filter>
        </activity>
        <activity
            android:name=".AuthCallbackActivity"
            android:exported="true"
            android:noHistory="true"
            android:theme="@android:style/Theme.NoDisplay">
            <intent-filter>
                <action android:name="android.intent.action.VIEW" />
                <category android:name="android.intent.category.DEFAULT" />
                <category android:name="android.intent.category.BROWSABLE" />
                <data android:scheme="chan" android:host="auth" android:path="/callback" />
            </intent-filter>
        </activity>
    </application>
</manifest>
`;

    let buildGradle = `android {
    namespace = "app.chan.android"
    compileSdk = 35
    ndkVersion = "27.2.12479018"
    defaultConfig {
        applicationId = "app.chan.android"
        minSdk = 28
        targetSdk = 35
        versionCode = tauriProperties.getProperty("tauri.android.versionCode", "136000").toInt()
        versionName = tauriProperties.getProperty("tauri.android.versionName", "${iosConf.version}")
    }
}
dependencies {
    implementation("androidx.webkit:webkit:1.12.1")
    implementation("androidx.browser:browser:1.8.0")
}
`;

    let tauriProperties = `tauri.android.versionName=${iosConf.version}\ntauri.android.versionCode=136000\n`;

    // Inject the requested single real file fault.
    switch (fault) {
        case null:
            break;
        case "cleartext-base":
            networkSecurityXml = networkSecurityXml.replace(
                'cleartextTrafficPermitted="false"',
                'cleartextTrafficPermitted="true"',
            );
            break;
        case "cleartext-extra-domain":
            networkSecurityXml = networkSecurityXml.replace(
                "</domain-config>",
                '        <domain includeSubdomains="false">example.com</domain>\n    </domain-config>',
            );
            break;
        case "cleartext-subdomains":
            networkSecurityXml = networkSecurityXml.replace(
                '<domain includeSubdomains="false">localhost</domain>',
                '<domain includeSubdomains="true">localhost</domain>',
            );
            break;
        case "cleartext-user-ca":
            networkSecurityXml = networkSecurityXml.replace(
                '<certificates src="system" />',
                '<certificates src="system" />\n            <certificates src="user" />',
            );
            break;
        case "cleartext-debug-overrides":
            networkSecurityXml = networkSecurityXml.replace(
                "</network-security-config>",
                '    <debug-overrides><trust-anchors><certificates src="user" /></trust-anchors></debug-overrides>\n</network-security-config>',
            );
            break;
        case "manifest-allow-backup":
            manifestXml = manifestXml.replace('android:allowBackup="false"', 'android:allowBackup="true"');
            break;
        case "manifest-uses-cleartext":
            manifestXml = manifestXml.replace(
                'android:usesCleartextTraffic="false"',
                'android:usesCleartextTraffic="true"',
            );
            break;
        case "manifest-vpn-permission":
            manifestXml = manifestXml.replace(
                '<uses-permission android:name="android.permission.INTERNET" />',
                '<uses-permission android:name="android.permission.INTERNET" />\n    <uses-permission android:name="android.permission.BIND_VPN_SERVICE" />',
            );
            break;
        case "manifest-storage-permission":
            manifestXml = manifestXml.replace(
                '<uses-permission android:name="android.permission.INTERNET" />',
                '<uses-permission android:name="android.permission.INTERNET" />\n    <uses-permission android:name="android.permission.READ_EXTERNAL_STORAGE" />',
            );
            break;
        case "manifest-auth-no-history":
            manifestXml = manifestXml.replace('android:noHistory="true"', "");
            break;
        case "manifest-auth-bad-path":
            manifestXml = manifestXml.replace('android:path="/callback"', 'android:path="/other"');
            break;
        case "manifest-auth-not-exported":
            manifestXml = manifestXml.replace(
                'android:name=".AuthCallbackActivity"\n            android:exported="true"',
                'android:name=".AuthCallbackActivity"\n            android:exported="false"',
            );
            break;
        case "manifest-main-no-adjust-resize":
            manifestXml = manifestXml.replace('android:windowSoftInputMode="adjustResize"', 'android:windowSoftInputMode="adjustPan"');
            break;
        case "data-extraction-include":
            dataExtractionXml = dataExtractionXml.replace(
                "<cloud-backup>",
                '<cloud-backup>\n        <include domain="file" path="." />',
            );
            break;
        case "data-extraction-missing-transfer":
            dataExtractionXml = dataExtractionXml.replace(
                /<device-transfer>[\s\S]*?<\/device-transfer>/,
                "<device-transfer>\n        <exclude domain=\"root\" path=\".\" />\n    </device-transfer>",
            );
            break;
        case "cap-wildcard-remote":
            androidCap.remote.urls.push("https://*");
            break;
        case "cap-leaks-csrf":
            androidCap.permissions.push("allow-gateway-csrf-token");
            break;
        case "cap-permission-drift":
            androidCap.permissions = androidCap.permissions.filter((p) => p !== "allow-toggle-launcher-panel");
            break;
        case "cap-non-main-window":
            androidCap.windows.push("extra");
            break;
        case "app-toml-drift":
            androidToml = androidToml.replace(
                /\[\[permission\]\]\s*\nidentifier = "allow-reconnect-devserver-for-window"[\s\S]*?commands\.allow = \[[^\]]*\]/,
                "",
            );
            break;
        case "tauri-csp-mismatch":
            tauriConf.app.security.csp = "default-src *";
            break;
        case "tauri-version-mismatch":
            tauriConf.version = "0.133.0";
            break;
        case "tauri-min-sdk-low":
            tauriConf.bundle.android.minSdkVersion = 24;
            break;
        case "tauri-non-empty-windows":
            tauriConf.app.windows = [{ label: "main" }];
            break;
        case "gradle-missing-webkit":
            buildGradle = buildGradle.replace('implementation("androidx.webkit:webkit:1.12.1")', "");
            break;
        case "gradle-min-sdk-low":
            buildGradle = buildGradle.replace("minSdk = 28", "minSdk = 24");
            break;
    }

    writeFileSync(join(androidRoot, "tauri.conf.json5"), JSON.stringify(tauriConf, null, 2) + "\n");
    writeFileSync(join(androidRoot, "capabilities/android.json"), JSON.stringify(androidCap, null, 2) + "\n");
    writeFileSync(join(androidRoot, "permissions/app.toml"), androidToml);
    writeFileSync(join(xmlDir, "network_security_config.xml"), networkSecurityXml);
    writeFileSync(join(xmlDir, "data_extraction_rules.xml"), dataExtractionXml);
    writeFileSync(join(mainDir, "AndroidManifest.xml"), manifestXml);
    writeFileSync(join(androidRoot, "gen/android/app/build.gradle.kts"), buildGradle);
    writeFileSync(join(androidRoot, "gen/android/app/tauri.properties"), tauriProperties);
}

function runCheck(tier, name, fn) {
    try {
        const detail = fn() || "ok";
        console.log(`verdict ${tier} ${name} 0 PASS ${detail}`);
        return true;
    } catch (err) {
        const msg = String(err?.message ?? err).split("\n")[0];
        console.log(`verdict ${tier} ${name} 1 FAIL ${msg}`);
        return false;
    }
}

export function runMatrix({ repoRoot = defaultRepoRoot, selectedTier = "all", probeRed = false } = {}) {
    const targetRepo = resolve(repoRoot);
    const androidDir = join(targetRepo, "mobile/android");
    const iosDir = join(targetRepo, "mobile/ios");

    if (!existsSync(androidDir)) {
        console.log(
            `verdict prereq android-project 2 PREREQ mobile/android missing under ${targetRepo}; pass --repo <path> or merge mobile/android`,
        );
        return 2;
    }
    if (!existsSync(iosDir)) {
        console.log(`verdict prereq ios-baseline 2 PREREQ mobile/ios missing under ${targetRepo}`);
        return 2;
    }

    const readTarget = (relPath) => readFileSync(join(targetRepo, relPath), "utf8");
    const tryReadTarget = (relPath) => {
        const full = join(targetRepo, relPath);
        return existsSync(full) ? readFileSync(full, "utf8") : null;
    };

    const { server } = createMockGatewayServer({ autoConfirm: true });
    server.address = () => ({ port: 45555 });

    let failed = 0;
    const check = (tier, name, fn) => {
        if (!runCheck(tier, name, fn)) failed += 1;
    };

    if (selectedTier === "1" || selectedTier === "all") {
        // Static Android project contracts (12)
        check("tier1", "a1-tauri-version-matches-ios", () => {
            const androidConf = parseJson5(readTarget("mobile/android/tauri.conf.json5"));
            const iosConf = parseJson5(readTarget("mobile/ios/tauri.conf.json5"));
            const expectedVersion = probeRed ? "0.133.0" : iosConf.version;
            assert.equal(androidConf.version, expectedVersion, "Android tauri.conf version pin must match iOS");
            const propsText = tryReadTarget("mobile/android/gen/android/app/tauri.properties");
            if (propsText !== null) {
                const m = /^\s*tauri\.android\.versionName\s*=\s*([^\r\n]+)$/m.exec(propsText);
                assert.ok(m, "tauri.properties missing tauri.android.versionName");
                assert.equal(m[1].trim(), expectedVersion);
            }
            return `tauri.conf.json5 version=${androidConf.version} matches iOS`;
        });
        check("tier1", "a1-tauri-id-and-min-sdk", () => {
            const androidConf = parseJson5(readTarget("mobile/android/tauri.conf.json5"));
            const iosConf = parseJson5(readTarget("mobile/ios/tauri.conf.json5"));
            validateTauriConfParity(androidConf, iosConf);
            return "identifier=app.chan.android minSdkVersion=28 windows=[]";
        });
        check("tier1", "a1-tauri-csp-matches-ios", () => {
            const androidConf = parseJson5(readTarget("mobile/android/tauri.conf.json5"));
            const iosConf = parseJson5(readTarget("mobile/ios/tauri.conf.json5"));
            assert.ok(typeof androidConf.app?.security?.csp === "string" && androidConf.app.security.csp.length > 0);
            assert.equal(androidConf.app.security.csp, iosConf.app?.security?.csp, "Android CSP must match iOS CSP");
            return "tauri.conf.json5 CSP matches iOS";
        });
        check("tier1", "a1-gradle-sdk-and-deps", () => {
            const androidConf = parseJson5(readTarget("mobile/android/tauri.conf.json5"));
            const gradleText = readTarget("mobile/android/gen/android/app/build.gradle.kts");
            const propsText = tryReadTarget("mobile/android/gen/android/app/tauri.properties");
            validateBuildGradle(gradleText, androidConf.version, propsText);
            return "build.gradle.kts minSdk=28 targetSdk>=35 compileSdk>=targetSdk and webkit/browser pinned";
        });
        check("tier1", "a1-network-security-config", () => {
            validateNetworkSecurityConfig(
                readTarget("mobile/android/gen/android/app/src/main/res/xml/network_security_config.xml"),
            );
            return "network_security_config.xml forbids general cleartext and allows only 127.0.0.1/localhost";
        });
        check("tier1", "a1-manifest-backup-and-cleartext", () => {
            const manifest = parseXml(readTarget("mobile/android/gen/android/app/src/main/AndroidManifest.xml"));
            const app = findChildren(manifest, "application")[0];
            assert.ok(app, "missing <application>");
            assert.equal(app.attrs["android:allowBackup"], "false");
            assert.equal(app.attrs["android:fullBackupContent"], "false");
            assert.equal(app.attrs["android:dataExtractionRules"], "@xml/data_extraction_rules");
            assert.equal(app.attrs["android:networkSecurityConfig"], "@xml/network_security_config");
            assert.equal(app.attrs["android:usesCleartextTraffic"], "false");
            return "AndroidManifest.xml disables backup and cleartext traffic";
        });
        check("tier1", "a1-data-extraction-rules", () => {
            validateDataExtractionRules(
                readTarget("mobile/android/gen/android/app/src/main/res/xml/data_extraction_rules.xml"),
            );
            return "data_extraction_rules.xml disables cloud-backup and device-transfer across all app domains";
        });
        check("tier1", "a1-manifest-permissions-internet-only", () => {
            const manifest = parseXml(readTarget("mobile/android/gen/android/app/src/main/AndroidManifest.xml"));
            const perms = findChildren(manifest, "uses-permission").map((n) => n.attrs["android:name"]);
            assert.deepEqual(perms, ["android.permission.INTERNET"]);
            return "AndroidManifest.xml requests INTERNET only (no VPN or storage permissions)";
        });
        check("tier1", "a1-manifest-main-activity", () => {
            validateAndroidManifest(readTarget("mobile/android/gen/android/app/src/main/AndroidManifest.xml"));
            return "MainActivity exported singleTask adjustResize with MAIN/LAUNCHER";
        });
        check("tier1", "a1-manifest-auth-callback-activity", () => {
            const manifest = parseXml(readTarget("mobile/android/gen/android/app/src/main/AndroidManifest.xml"));
            const app = findChildren(manifest, "application")[0];
            const auth = findChildren(app, "activity").find((a) =>
                [".AuthCallbackActivity", "app.chan.android.AuthCallbackActivity"].includes(a.attrs["android:name"]),
            );
            assert.ok(auth, "missing AuthCallbackActivity");
            assert.equal(auth.attrs["android:exported"], "true");
            assert.equal(auth.attrs["android:noHistory"], "true");
            assert.equal(auth.attrs["android:theme"], "@android:style/Theme.NoDisplay");
            const data = findAll(auth, "data");
            assert.equal(data.length, 1);
            assert.equal(data[0].attrs["android:scheme"], "chan");
            assert.equal(data[0].attrs["android:host"], "auth");
            assert.equal(data[0].attrs["android:path"], "/callback");
            return "AuthCallbackActivity exported noHistory pinning chan://auth/callback";
        });
        check("tier1", "a6-capabilities-matches-ios", () => {
            const androidCap = JSON.parse(readTarget("mobile/android/capabilities/android.json"));
            const iosCap = JSON.parse(readTarget("mobile/ios/capabilities/ios.json"));
            validateCapabilitiesParity(androidCap, iosCap);
            return "capabilities/android.json matches capabilities/ios.json authority";
        });
        check("tier1", "a6-permissions-app-toml-matches-ios", () => {
            const androidPerms = parseAppTomlPermissions(readTarget("mobile/android/permissions/app.toml"));
            const iosPerms = parseAppTomlPermissions(readTarget("mobile/ios/permissions/app.toml"));
            validateAppTomlParity(androidPerms, iosPerms);
            return `permissions/app.toml parity verified (${androidPerms.size} permissions)`;
        });

        // Protocol & oracle happy-path checks using shared iOS mock-gateway + oracle (6)
        check("tier1", "a2-discovery-mobile-enroll", () => {
            const disc = JSON.parse(invoke(server, "GET", "/.well-known/chan-gateway").body);
            assert.equal(disc.wireguard.mobile_enrollment, true);
            assert.equal(disc.devserver_proxy_host_depth, 2);
            return "discovery advertises mobile_enrollment=true";
        });
        check("tier1", "a2-authorize-consent-confirm", () => {
            const { server: consentSrv } = createMockGatewayServer({ autoConfirm: false });
            consentSrv.address = () => ({ port: 45555 });
            const verifier = "t1-a2-verifier-0123456789abcdefghijklmnopqr";
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "st-android-1",
                label: "chan-android @ pixel",
                code_challenge_method: "S256",
                code_challenge: s256(verifier),
                scopes: "mobile.account",
                expires_in: "3600",
            });
            const a = invoke(consentSrv, "GET", `/mobile/authorize?${q}`);
            assert.equal(a.status, 302);
            const c = invoke(consentSrv, "GET", a.headers.location);
            assert.equal(c.status, 200);
            const id = /name="id" value="([^"]+)"/.exec(c.body)[1];
            const csrf = /name="csrf" value="([^"]+)"/.exec(c.body)[1];
            const ok = invoke(
                consentSrv,
                "POST",
                "/mobile/authorize/confirm",
                new URLSearchParams({ id, csrf, action: "allow" }).toString(),
            );
            assert.equal(ok.status, 200);
            assert.ok(ok.body.includes("chan://auth/callback?code="));
            return "consent + confirm handoff HTML emitted chan://auth/callback";
        });
        check("tier1", "a2-redeem-pkce-s256", () => {
            const verifier = "t1-a2-redeem-0123456789abcdefghijklmnopq";
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "st-android-2",
                label: "chan-android @ pixel",
                code_challenge_method: "S256",
                code_challenge: s256(verifier),
                scopes: "mobile.account",
                expires_in: "3600",
                wireguard_public_key: Buffer.alloc(32, 9).toString("base64"),
            });
            const a = invoke(server, "GET", `/mobile/authorize?${q}`);
            const code = new URL(a.headers.location).searchParams.get("code");
            const r = invoke(server, "POST", "/mobile/authorize/redeem", { code, code_verifier: verifier });
            assert.equal(r.status, 200);
            const redeemed = JSON.parse(r.body);
            assert.equal(redeemed.label, "chan-android @ pixel");
            const disc = JSON.parse(invoke(server, "GET", "/.well-known/chan-gateway").body);
            verifyEnrollmentRedeemMatch(disc, redeemed);
            return "PKCE S256 redeem + discovery match with Android label";
        });
        check("tier1", "a4-entry-cookie-exchange-no-domain", () => {
            const verifier = "t1-a4-entry-0123456789abcdefghijklmnopqr";
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "st-android-entry",
                label: "android",
                code_challenge_method: "S256",
                code_challenge: s256(verifier),
                scopes: "mobile.account",
                expires_in: "3600",
            });
            const a = invoke(server, "GET", `/mobile/authorize?${q}`);
            const code = new URL(a.headers.location).searchParams.get("code");
            const pat = JSON.parse(
                invoke(server, "POST", "/mobile/authorize/redeem", { code, code_verifier: verifier }).body,
            ).secret;
            const roster = JSON.parse(
                invoke(server, "GET", "/mobile/v1/devservers", null, { authorization: `Bearer ${pat}` }).body,
            );
            const dsId = roster.devservers[0].devserver_id;
            const entry = JSON.parse(
                invoke(
                    server,
                    "POST",
                    "/mobile/v1/devserver/entry",
                    { path: "/", devserver_id: dsId },
                    { authorization: `Bearer ${pat}` },
                ).body,
            );
            const exch = invoke(
                server,
                "POST",
                "/_chan/entry",
                new URLSearchParams({ credential: entry.entry_credential }).toString(),
            );
            assert.equal(exch.status, 303);
            const cookies = readSetCookies(exch.headers);
            assertHostPrefixCookieNoDomain(cookies, "__Host-devserver_gate", { expectHttpOnly: true });
            assertHostPrefixCookieNoDomain(cookies, "__Host-devserver_csrf");
            return "/_chan/entry emitted RFC 6265bis __Host- cookies without Domain=";
        });
        check("tier1", "a4-local-color-endpoint", () => {
            const { server: s2 } = createMockGatewayServer({ requireSession: false });
            s2.address = () => ({ port: 45555 });
            const resp = invoke(s2, "GET", "/api/library/local-color");
            assert.equal(resp.status, 200);
            const payload = JSON.parse(resp.body);
            assert.match(payload.color ?? "", /^#[0-9a-fA-F]{6}$/);
            return "local-color endpoint returned hex pane color";
        });
        check("tier1", "a7-window-ops-happy", () => {
            const { server: s2 } = createMockGatewayServer({ requireSession: false });
            s2.address = () => ({ port: 45555 });
            const created = JSON.parse(
                invoke(s2, "POST", "/api/library/windows", { kind: "terminal", origin: "native" }).body,
            );
            assert.ok(created.window_id);
            assert.equal(invoke(s2, "PUT", `/api/library/windows/${created.window_id}/label`, { label: "pixel" }).status, 204);
            assert.equal(invoke(s2, "POST", `/api/library/windows/${created.window_id}/visibility`, { hidden: true }).status, 204);
            assert.equal(invoke(s2, "POST", "/api/library/tmux/term%2Fone/request", { request: "new-window" }).status, 204);
            assert.equal(invoke(s2, "DELETE", `/api/library/windows/${created.window_id}`).status, 204);
            return "create, label, visibility, percent-encoded tmux, and delete succeeded";
        });
    }

    if (selectedTier === "2" || selectedTier === "all") {
        // Static negative/boundary checks (5)
        check("tier2", "a1-neg-no-cleartext-base-or-extra-domains", () => {
            const xml = readTarget("mobile/android/gen/android/app/src/main/res/xml/network_security_config.xml");
            validateNetworkSecurityConfig(xml);
            const root = parseXml(xml);
            assert.equal(findAll(root, "debug-overrides").length, 0);
            for (const dom of findAll(root, "domain")) {
                assert.equal(dom.attrs.includeSubdomains, "false");
            }
            return "network_security_config.xml rejects global cleartext, subdomains, user CAs, and debug overrides";
        });
        check("tier2", "a1-neg-no-vpn-or-storage-permissions", () => {
            const manifest = parseXml(readTarget("mobile/android/gen/android/app/src/main/AndroidManifest.xml"));
            const perms = findChildren(manifest, "uses-permission").map((n) => n.attrs["android:name"]);
            for (const forbidden of [
                "android.permission.BIND_VPN_SERVICE",
                "android.permission.READ_EXTERNAL_STORAGE",
                "android.permission.WRITE_EXTERNAL_STORAGE",
                "android.permission.MANAGE_EXTERNAL_STORAGE",
                "android.permission.ACCESS_FINE_LOCATION",
                "android.permission.POST_NOTIFICATIONS",
            ]) {
                assert.ok(!perms.includes(forbidden), `manifest must not request ${forbidden}`);
            }
            assert.deepEqual(perms, ["android.permission.INTERNET"]);
            return "no VpnService or storage permissions in AndroidManifest.xml";
        });
        check("tier2", "a1-neg-no-backup-or-data-extraction-include", () => {
            const manifest = parseXml(readTarget("mobile/android/gen/android/app/src/main/AndroidManifest.xml"));
            const app = findChildren(manifest, "application")[0];
            assert.notEqual(app?.attrs["android:allowBackup"], "true");
            assert.notEqual(app?.attrs["android:fullBackupContent"], "true");
            validateDataExtractionRules(
                readTarget("mobile/android/gen/android/app/src/main/res/xml/data_extraction_rules.xml"),
            );
            return "backup disabled and data_extraction_rules has zero <include> elements";
        });
        check("tier2", "a1-neg-auth-callback-no-wildcard-or-history", () => {
            validateAndroidManifest(readTarget("mobile/android/gen/android/app/src/main/AndroidManifest.xml"));
            return "AuthCallbackActivity enforces noHistory and exact chan://auth/callback pin";
        });
        check("tier2", "a6-neg-loopback-excludes-remote-only-and-wildcard", () => {
            const androidCap = JSON.parse(readTarget("mobile/android/capabilities/android.json"));
            const iosCap = JSON.parse(readTarget("mobile/ios/capabilities/ios.json"));
            validateCapabilitiesParity(androidCap, iosCap);
            return "capabilities/android.json excludes remote-only commands and wildcard remote URLs";
        });

        // Protocol & oracle negative checks (18)
        check("tier2", "a2-neg-bad-redirect-uri", () => {
            for (const badRedirect of [
                "http://127.0.0.1/auth/callback",
                "chan://auth/callback?",
                "chan://other/callback",
                "https://chan.app/auth/callback",
            ]) {
                const q = new URLSearchParams({
                    redirect_uri: badRedirect,
                    state: "s",
                    label: "android",
                    code_challenge: s256("v"),
                    code_challenge_method: "S256",
                    scopes: "mobile.account",
                    expires_in: "60",
                });
                assert.equal(invoke(server, "GET", `/mobile/authorize?${q}`).status, 400);
            }
            return "invalid redirect_uri refused 400";
        });
        check("tier2", "a2-neg-bad-wg-pubkey", () => {
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "s",
                label: "android",
                code_challenge: s256("v"),
                code_challenge_method: "S256",
                scopes: "mobile.account",
                expires_in: "60",
                wireguard_public_key: "invalid",
            });
            assert.equal(invoke(server, "GET", `/mobile/authorize?${q}`).status, 400);
            return "invalid WG public key refused 400";
        });
        check("tier2", "a2-neg-pkce-mismatch-410", () => {
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "s",
                label: "android",
                code_challenge: s256("real-verifier"),
                code_challenge_method: "S256",
                scopes: "mobile.account",
                expires_in: "60",
            });
            const a = invoke(server, "GET", `/mobile/authorize?${q}`);
            const code = new URL(a.headers.location).searchParams.get("code");
            const expectedStatus = probeRed ? 200 : 410;
            assert.equal(
                invoke(server, "POST", "/mobile/authorize/redeem", { code, code_verifier: "wrong" }).status,
                expectedStatus,
            );
            return "PKCE mismatch returned 410";
        });
        check("tier2", "a2-neg-code-replay-410", () => {
            const verifier = "android-replay-verifier-0123456789abcdefgh";
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "s",
                label: "android",
                code_challenge: s256(verifier),
                code_challenge_method: "S256",
                scopes: "mobile.account",
                expires_in: "60",
            });
            const a = invoke(server, "GET", `/mobile/authorize?${q}`);
            const code = new URL(a.headers.location).searchParams.get("code");
            assert.equal(invoke(server, "POST", "/mobile/authorize/redeem", { code, code_verifier: verifier }).status, 200);
            assert.equal(invoke(server, "POST", "/mobile/authorize/redeem", { code, code_verifier: verifier }).status, 410);
            return "code replay returned 410";
        });
        check("tier2", "a2-neg-unoffered-wg-rejected", () => {
            const { server: noWg } = createMockGatewayServer({ noWireguard: true });
            noWg.address = () => ({ port: 45555 });
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "s",
                label: "android",
                code_challenge: s256("v"),
                code_challenge_method: "S256",
                scopes: "mobile.account",
                expires_in: "60",
                wireguard_public_key: Buffer.alloc(32, 2).toString("base64"),
            });
            assert.equal(invoke(noWg, "GET", `/mobile/authorize?${q}`).status, 400);
            return "unoffered wireguard enrollment rejected 400";
        });
        check("tier2", "a3-neg-duplicate-ingress-rejected", () => {
            const p1 = { endpoint: "127.0.0.1:51001", public_key: Buffer.alloc(32, 1).toString("base64") };
            assert.throws(() => buildPeerFixture([p1, p1]), /distinct/);
            return "duplicate endpoint/key rejected";
        });
        check("tier2", "a3-neg-stopped-tunnel-oracle", () => {
            verifyStoppedTunnelView(
                {
                    wireguard_status: "stopped; connect the gateway again",
                    wireguard_ingresses: [
                        { id: "p1", status: "stopped; connect the gateway again" },
                        { id: "p2", status: "connected" },
                    ],
                },
                "p1",
            );
            assert.throws(
                () =>
                    verifyStoppedTunnelView(
                        {
                            wireguard_status: "connecting",
                            wireguard_ingresses: [{ id: "p1", status: "connected" }],
                        },
                        "p1",
                    ),
                /stopped gateway view/,
            );
            return "stopped-tunnel oracle accepts exact status and rejects connecting";
        });
        check("tier2", "a4-neg-unauth-roster-401", () => {
            assert.equal(invoke(server, "GET", "/mobile/v1/devservers").status, 401);
            return "unauthenticated roster returns 401";
        });
        check("tier2", "a4-neg-entry-unknown-devserver-404", () => {
            const verifier = "t2-a4-entry-404-0123456789abcdefghijklmno";
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "st-404",
                label: "android",
                code_challenge_method: "S256",
                code_challenge: s256(verifier),
                scopes: "mobile.account",
                expires_in: "3600",
            });
            const a = invoke(server, "GET", `/mobile/authorize?${q}`);
            const code = new URL(a.headers.location).searchParams.get("code");
            const pat = JSON.parse(
                invoke(server, "POST", "/mobile/authorize/redeem", { code, code_verifier: verifier }).body,
            ).secret;
            const entry = invoke(
                server,
                "POST",
                "/mobile/v1/devserver/entry",
                { path: "/", devserver_id: "unknown-devserver-id" },
                { authorization: `Bearer ${pat}` },
            );
            assert.equal(entry.status, 404);
            return "unknown devserver_id entry returned 404";
        });
        check("tier2", "a4-neg-entry-bad-cred-401", () => {
            assert.equal(invoke(server, "POST", "/_chan/entry", "credential=bogus").status, 401);
            return "bad /_chan/entry credential returns 401";
        });
        check("tier2", "a7-neg-label-over-64-chars-400", () => {
            const { server: s2 } = createMockGatewayServer({ requireSession: false });
            s2.address = () => ({ port: 45555 });
            assert.equal(invoke(s2, "PUT", "/api/library/windows/w-hidden-ws/label", { label: "z".repeat(65) }).status, 400);
            return ">64 char label returns 400";
        });
        check("tier2", "a7-neg-label-control-chars-400", () => {
            const { server: s2 } = createMockGatewayServer({ requireSession: false });
            s2.address = () => ({ port: 45555 });
            assert.equal(invoke(s2, "PUT", "/api/library/windows/w-hidden-ws/label", { label: "a\nb" }).status, 400);
            return "control-char label returns 400";
        });
        check("tier2", "a7-neg-control-window-label-400", () => {
            const { server: s2 } = createMockGatewayServer({ requireSession: false });
            s2.address = () => ({ port: 45555 });
            assert.equal(invoke(s2, "PUT", "/api/library/windows/w-ctrl/label", { label: "renamed" }).status, 400);
            return "control window rename returns 400";
        });
        check("tier2", "a7-neg-tmux-missing-body-400", () => {
            const { server: s2 } = createMockGatewayServer({ requireSession: false });
            s2.address = () => ({ port: 45555 });
            assert.equal(invoke(s2, "POST", "/api/library/tmux/term%2Fone/request", "").status, 400);
            return "tmux request without JSON body returns 400";
        });
        check("tier2", "a8-neg-no-csrf-mutation-401", () => {
            assert.equal(invoke(server, "POST", "/api/library/windows/w-hidden-ws/visibility", { hidden: false }).status, 401);
            return "unauthenticated/CSRF-less mutation returns 401";
        });
        check("tier2", "a8-neg-oracle-rejects-wrong-peer-route", () => {
            const req = "request: from=10.7.0.1:1000 line=GET /p HTTP/1.1";
            assert.throws(() => verifyPeerRouting({ p1: [], p2: [] }, { p1: [req], p2: [req] }, "p2", "/p"), /wrong peer/);
            return "route oracle rejects wrong-peer leak";
        });
        check("tier2", "a8-neg-oracle-rejects-skewed-redeem", () => {
            const disc = JSON.parse(invoke(server, "GET", "/.well-known/chan-gateway").body);
            const verifier = "t2-a8-skewed-redeem-0123456789abcdefghijk";
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "st-skew",
                label: "android",
                code_challenge_method: "S256",
                code_challenge: s256(verifier),
                scopes: "mobile.account",
                expires_in: "60",
                wireguard_public_key: Buffer.alloc(32, 11).toString("base64"),
            });
            const a = invoke(server, "GET", `/mobile/authorize?${q}`);
            const code = new URL(a.headers.location).searchParams.get("code");
            const r = invoke(server, "POST", "/mobile/authorize/redeem", { code, code_verifier: verifier });
            assert.equal(r.status, 200);
            const redeemPayload = JSON.parse(r.body);
            verifyEnrollmentRedeemMatch(disc, redeemPayload);
            const skewed = structuredClone(redeemPayload);
            skewed.wireguard.ingresses[0].endpoint = "127.0.0.1:59999";
            assert.throws(() => verifyEnrollmentRedeemMatch(disc, skewed), /must match discovery/);
            return "enrollment oracle rejects skewed redeem payload";
        });
        check("tier2", "a8-neg-oracle-rejects-leaked-client-name", () => {
            const h = "0123456789abcdef0123456789abcdef";
            assert.throws(
                () =>
                    verifyWindowNavigationParams(
                        `http://alice--0123456789ab.p1.localtest.me:8080/api/notes/index.html?w=w-1&h=${h}&client_name=attacker`,
                        { windowId: "w-1", kind: "workspace" },
                    ),
                /client_name must be omitted/,
            );
            return "window navigation oracle rejects untrusted client_name";
        });
    }

    if (selectedTier === "3" || selectedTier === "all") {
        // Tier 3: 5 pairwise cross-feature checks (paired with 2 Vitest checks = 7 total).
        check("tier3", "t3-a1-a2-min-sdk28-network-security-and-wg-enroll", () => {
            const androidConf = parseJson5(readTarget("mobile/android/tauri.conf.json5"));
            const gradleText = readTarget("mobile/android/gen/android/app/build.gradle.kts");
            const propsText = tryReadTarget("mobile/android/gen/android/app/tauri.properties");
            assert.equal(androidConf.bundle?.android?.minSdkVersion, probeRed ? 24 : 28);
            validateBuildGradle(gradleText, androidConf.version, propsText);
            validateNetworkSecurityConfig(
                readTarget("mobile/android/gen/android/app/src/main/res/xml/network_security_config.xml"),
            );
            const disc = JSON.parse(invoke(server, "GET", "/.well-known/chan-gateway").body);
            assert.equal(disc.wireguard.mobile_enrollment, true);
            const verifier = "t3-a1-a2-verifier-0123456789abcdefghijklm";
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "st-t3-1",
                label: "chan-android @ local",
                code_challenge_method: "S256",
                code_challenge: s256(verifier),
                scopes: "mobile.account",
                expires_in: "3600",
                wireguard_public_key: Buffer.alloc(32, 5).toString("base64"),
            });
            const a = invoke(server, "GET", `/mobile/authorize?${q}`);
            const code = new URL(a.headers.location).searchParams.get("code");
            const r = invoke(server, "POST", "/mobile/authorize/redeem", { code, code_verifier: verifier });
            assert.equal(r.status, 200);
            verifyEnrollmentRedeemMatch(disc, JSON.parse(r.body));
            return "API 28 floor, loopback-only network security config, and WG enrollment aligned";
        });
        check("tier3", "t3-a1-a6-manifest-acl-and-csp-parity", () => {
            const androidConf = parseJson5(readTarget("mobile/android/tauri.conf.json5"));
            const iosConf = parseJson5(readTarget("mobile/ios/tauri.conf.json5"));
            const androidCap = JSON.parse(readTarget("mobile/android/capabilities/android.json"));
            const iosCap = JSON.parse(readTarget("mobile/ios/capabilities/ios.json"));
            const androidPerms = parseAppTomlPermissions(readTarget("mobile/android/permissions/app.toml"));
            const iosPerms = parseAppTomlPermissions(readTarget("mobile/ios/permissions/app.toml"));
            validateTauriConfParity(androidConf, iosConf);
            validateCapabilitiesParity(androidCap, iosCap);
            validateAppTomlParity(androidPerms, iosPerms);
            validateAndroidManifest(readTarget("mobile/android/gen/android/app/src/main/AndroidManifest.xml"));
            validateDataExtractionRules(
                readTarget("mobile/android/gen/android/app/src/main/res/xml/data_extraction_rules.xml"),
            );
            return "manifest, data extraction, capabilities, app.toml, and CSP pairwise parity verified";
        });
        check("tier3", "t3-a2-a4-a7-auth-cookie-csrf-window-lifecycle", () => {
            const { server: s2 } = createMockGatewayServer({ autoConfirm: false, requireSession: true });
            s2.address = () => ({ port: 45555 });

            const disc = JSON.parse(invoke(s2, "GET", "/.well-known/chan-gateway").body);
            const verifier = "t3-a2-a4-a7-pkce-verifier-0123456789abcdef";
            const authQuery = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "st-t3-android",
                label: "chan-android @ pixel",
                code_challenge_method: "S256",
                code_challenge: s256(verifier),
                scopes: "mobile.account",
                expires_in: "3600",
                wireguard_public_key: Buffer.alloc(32, 7).toString("base64"),
            });
            const authResp = invoke(s2, "GET", `/mobile/authorize?${authQuery}`);
            assert.equal(authResp.status, 302);
            const consentResp = invoke(s2, "GET", authResp.headers.location);
            assert.equal(consentResp.status, 200);
            const consentId = /name="id" value="([^"]+)"/.exec(consentResp.body)?.[1];
            const consentCsrf = /name="csrf" value="([^"]+)"/.exec(consentResp.body)?.[1];
            assert.ok(consentId && consentCsrf);

            const confirmResp = invoke(
                s2,
                "POST",
                "/mobile/authorize/confirm",
                new URLSearchParams({ id: consentId, csrf: consentCsrf, action: "allow" }).toString(),
            );
            assert.equal(confirmResp.status, 200);
            const callbackHref = /chan:\/\/auth\/callback\?[^"'<\s]+/.exec(confirmResp.body)?.[0];
            assert.ok(callbackHref);
            const code = new URL(callbackHref).searchParams.get("code");
            const redeemResp = invoke(s2, "POST", "/mobile/authorize/redeem", { code, code_verifier: verifier });
            assert.equal(redeemResp.status, 200);
            const redeemPayload = JSON.parse(redeemResp.body);
            verifyEnrollmentRedeemMatch(disc, redeemPayload);
            const pat = redeemPayload.secret;

            const roster = JSON.parse(
                invoke(s2, "GET", "/mobile/v1/devservers", null, { authorization: `Bearer ${pat}` }).body,
            );
            const devserverId = roster.devservers[0].devserver_id;
            const entry = JSON.parse(
                invoke(
                    s2,
                    "POST",
                    "/mobile/v1/devserver/entry",
                    { path: "/", devserver_id: devserverId },
                    { authorization: `Bearer ${pat}` },
                ).body,
            );

            const exchResp = invoke(
                s2,
                "POST",
                "/_chan/entry",
                new URLSearchParams({ credential: entry.entry_credential }).toString(),
            );
            assert.equal(exchResp.status, 303);
            const setCookies = readSetCookies(exchResp.headers);
            const gate = assertHostPrefixCookieNoDomain(setCookies, "__Host-devserver_gate", { expectHttpOnly: true });
            const csrf = assertHostPrefixCookieNoDomain(setCookies, "__Host-devserver_csrf");
            assert.equal(
                invoke(
                    s2,
                    "POST",
                    "/_chan/entry",
                    new URLSearchParams({ credential: entry.entry_credential }).toString(),
                ).status,
                401,
            );

            const sessionCookie = `__Host-devserver_gate=${gate}; __Host-devserver_csrf=${csrf}`;
            assert.equal(
                invoke(
                    s2,
                    "POST",
                    "/api/library/windows/w-hidden-ws/visibility",
                    { hidden: false },
                    { cookie: sessionCookie },
                ).status,
                401,
            );
            assert.equal(
                invoke(
                    s2,
                    "POST",
                    "/api/library/windows/w-hidden-ws/visibility",
                    { hidden: false },
                    { cookie: sessionCookie, "x-chan-csrf": `${csrf}-skewed` },
                ).status,
                401,
            );

            assert.equal(
                invoke(
                    s2,
                    "POST",
                    "/api/library/windows/w-hidden-ws/visibility",
                    { hidden: probeRed },
                    { cookie: sessionCookie, "x-chan-csrf": csrf },
                ).status,
                204,
            );
            const afterUnhide = JSON.parse(
                invoke(s2, "GET", "/api/library/windows", null, { cookie: sessionCookie }).body,
            ).find((w) => w.window_id === "w-hidden-ws");
            assert.equal(afterUnhide?.hidden, false, "unhiding must persist hidden=false on readback");

            const navQuery = new URLSearchParams({
                w: afterUnhide.window_id,
                start: "terminal",
                lib: afterUnhide.library_id,
                h: "0123456789abcdef0123456789abcdef",
                client_name: "Pixel 9",
                pane: "#3b82f6",
            });
            const navPath = `${afterUnhide.prefix}/index.html?${navQuery}`;
            assert.equal(invoke(s2, "GET", navPath, null, { cookie: sessionCookie }).status, 200);
            verifyWindowNavigationParams(`http://alice--0123456789ab.p1.localtest.me:45555${navPath}`, {
                windowId: "w-hidden-ws",
                kind: "workspace",
                startTerminal: true,
                libraryId: "lib-e2e001",
                clientName: "Pixel 9",
                pane: "#3b82f6",
            });

            assert.equal(
                invoke(
                    s2,
                    "PUT",
                    "/api/library/windows/w-hidden-ws/label",
                    { label: "android-pair" },
                    { cookie: sessionCookie, "x-chan-csrf": csrf },
                ).status,
                204,
            );
            assert.equal(
                invoke(
                    s2,
                    "POST",
                    "/api/library/tmux/term%2Fone/request",
                    { request: "new-window" },
                    { cookie: sessionCookie, "x-chan-csrf": csrf },
                ).status,
                204,
            );
            assert.equal(
                invoke(s2, "DELETE", "/api/library/windows/w-hidden-ws", null, {
                    cookie: sessionCookie,
                    "x-chan-csrf": csrf,
                }).status,
                204,
            );
            assert.equal(
                invoke(s2, "DELETE", "/api/library/windows/w-hidden-ws", null, {
                    cookie: sessionCookie,
                    "x-chan-csrf": csrf,
                }).status,
                404,
            );

            const ledger = JSON.parse(invoke(s2, "GET", "/_test/ledger").body);
            assert.ok(ledger.navigations.some((n) => n.params?.w === "w-hidden-ws" && n.params?.client_name === "Pixel 9"));
            assert.ok(ledger.windowOps.some((op) => op.op === "label" && op.label === "android-pair"));
            assert.ok(
                ledger.tmuxRequests.some(
                    (t) =>
                        t.rawSegment === "term%2Fone" &&
                        t.connection === "term/one" &&
                        t.request?.request === "new-window",
                ),
            );
            return "Android auth, RFC 6265bis __Host- cookies, CSRF, window lifecycle, tmux, and ledger passed";
        });
        check("tier3", "t3-a3-a8-peer-routing-and-stopped-recovery-oracle", () => {
            const p1 = { endpoint: "127.0.0.1:52001", public_key: Buffer.alloc(32, 11).toString("base64") };
            const p2 = { endpoint: "127.0.0.1:52002", public_key: Buffer.alloc(32, 12).toString("base64") };
            const fixture = buildPeerFixture([p1, p2], "wg-e2e.invalid");
            const { server: wgSrv } = createMockGatewayServer({ autoConfirm: true, wireguard: fixture });
            wgSrv.address = () => ({ port: 45555 });
            const disc = JSON.parse(invoke(wgSrv, "GET", "/.well-known/chan-gateway").body);
            const verifier = "t3-a3-a8-verifier-0123456789abcdefghijklm";
            const q = new URLSearchParams({
                redirect_uri: "chan://auth/callback",
                state: "st-wg-pair",
                label: "chan-android",
                code_challenge_method: "S256",
                code_challenge: s256(verifier),
                scopes: "mobile.account",
                expires_in: "3600",
                wireguard_public_key: Buffer.alloc(32, 13).toString("base64"),
            });
            const a = invoke(wgSrv, "GET", `/mobile/authorize?${q}`);
            const code = new URL(a.headers.location).searchParams.get("code");
            const redeemed = JSON.parse(
                invoke(wgSrv, "POST", "/mobile/authorize/redeem", { code, code_verifier: verifier }).body,
            );
            verifyEnrollmentRedeemMatch(disc, redeemed);

            const before = { p1: [], p2: [] };
            const p1Line = "request: from=10.7.0.1:41001 line=GET /api/library/windows?via=p1 HTTP/1.1";
            const p2Line = "request: from=10.7.0.1:41002 line=GET /api/library/windows?via=p2 HTTP/1.1";
            const after = { p1: [p1Line], p2: [p2Line] };
            verifyPeerRouting(before, after, "p1", "via=p1");
            verifyPeerRouting(before, after, "p2", "via=p2");
            verifyPeerRouting(after, after, "none", "via=p1-retired");
            verifyStoppedTunnelView(
                {
                    wireguard_status: "stopped; connect the gateway again",
                    wireguard_ingresses: [
                        { id: "p1", status: "stopped; connect the gateway again" },
                        { id: "p2", status: "connected" },
                    ],
                },
                "p1",
            );
            return "two-ingress enrollment, peer routing separation, and stopped-tunnel view aligned";
        });
        check("tier3", "t3-a4-a6-callback-intent-to-window-params-and-acl", () => {
            const manifest = parseXml(readTarget("mobile/android/gen/android/app/src/main/AndroidManifest.xml"));
            const app = findChildren(manifest, "application")[0];
            const auth = findChildren(app, "activity").find((a) =>
                [".AuthCallbackActivity", "app.chan.android.AuthCallbackActivity"].includes(a.attrs["android:name"]),
            );
            const data = findAll(auth, "data")[0];
            const callbackUri = `${data.attrs["android:scheme"]}://${data.attrs["android:host"]}${data.attrs["android:path"]}`;
            assert.equal(callbackUri, "chan://auth/callback");

            const androidCap = JSON.parse(readTarget("mobile/android/capabilities/android.json"));
            const androidPerms = parseAppTomlPermissions(readTarget("mobile/android/permissions/app.toml"));
            assert.ok(!androidCap.permissions.includes("allow-gateway-csrf-token"));
            assert.ok(androidPerms.get("allow-gateway-csrf-token")?.includes("gateway_csrf_token"));

            const h = "0123456789abcdef0123456789abcdef";
            verifyWindowNavigationParams(
                `https://alice--0123456789ab.p1.localtest.me/api/notes/index.html?w=w-1&start=terminal&lib=lib-1&h=${h}&pane=%233b82f6`,
                { windowId: "w-1", kind: "workspace", startTerminal: true, libraryId: "lib-1", pane: "#3b82f6" },
            );
            verifyWindowNavigationParams(
                `https://alice--0123456789ab.p1.localtest.me/terminal/index.html?w=w-2&kind=terminal&seed=0&lib=lib-1&h=${h}`,
                { windowId: "w-2", kind: "terminal", tmux: true, libraryId: "lib-1" },
            );
            verifyWindowNavigationParams(
                `https://alice--0123456789ab.p1.localtest.me/terminal/index.html?w=w-3&kind=control&lib=lib-1&h=${h}`,
                { windowId: "w-3", kind: "control", libraryId: "lib-1" },
            );
            return "AuthCallbackActivity URI, runtime CSRF ACL split, and all window URL shapes aligned";
        });
    }

    return failed > 0 ? 1 : 0;
}

function main(argv) {
    let selectedTier = "all";
    let probeRed = false;
    let repoRoot = process.env.CHAN_ANDROID_E2E_REPO || defaultRepoRoot;
    let writeFixtureDir = null;
    let fixtureFault = null;
    let listFaults = false;

    for (let i = 0; i < argv.length; i += 1) {
        const arg = argv[i];
        if (arg === "--tier") selectedTier = argv[++i];
        else if (arg === "--probe-red") probeRed = true;
        else if (arg === "--repo") repoRoot = argv[++i];
        else if (arg === "--write-fixture") writeFixtureDir = argv[++i];
        else if (arg === "--fault") fixtureFault = argv[++i];
        else if (arg === "--list-faults") listFaults = true;
        else {
            console.error(`unknown arg: ${arg}`);
            process.exit(2);
        }
    }

    if (listFaults) {
        for (const f of FAULT_NAMES) console.log(f);
        process.exit(0);
    }

    if (writeFixtureDir) {
        writeFixtureRepo(writeFixtureDir, { fault: fixtureFault, iosSourceRepo: defaultRepoRoot });
        process.exit(0);
    }

    if (!["1", "2", "3", "all"].includes(selectedTier)) {
        console.error(`invalid tier: ${selectedTier}`);
        process.exit(2);
    }

    const rc = runMatrix({ repoRoot, selectedTier, probeRed });
    process.exit(rc);
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
    main(process.argv.slice(2));
}
