import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
    FAULT_NAMES,
    parseJson5,
    parseXml,
    validateAndroidManifest,
    validateNetworkSecurityConfig,
    writeFixtureRepo,
} from "./android-contract-matrix.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const matrixScript = join(here, "android-contract-matrix.mjs");

function withTempDir(fn) {
    const dir = mkdtempSync(join(tmpdir(), "chan-android-matrix-test-"));
    try {
        return fn(dir);
    } finally {
        rmSync(dir, { recursive: true, force: true });
    }
}

test("parseXml ignores comments, handles multiline attributes, and rejects malformed XML", () => {
    const doc = parseXml(`<?xml version="1.0" encoding="utf-8"?>
<!-- <base-config cleartextTrafficPermitted="true" /> -->
<network-security-config>
    <base-config
        cleartextTrafficPermitted="false">
        <trust-anchors>
            <certificates src="system" />
        </trust-anchors>
    </base-config>
    <domain-config cleartextTrafficPermitted="true">
        <domain includeSubdomains="false">127.0.0.1</domain>
        <domain includeSubdomains="false">localhost</domain>
    </domain-config>
</network-security-config>`);
    assert.equal(doc.tag, "network-security-config");
    validateNetworkSecurityConfig(`<?xml version="1.0" encoding="utf-8"?>
<!-- <domain includeSubdomains="true">evil.example</domain> -->
<network-security-config>
    <base-config cleartextTrafficPermitted="false">
        <trust-anchors><certificates src="system" /></trust-anchors>
    </base-config>
    <domain-config cleartextTrafficPermitted="true">
        <domain includeSubdomains="false">127.0.0.1</domain>
        <domain includeSubdomains="false">localhost</domain>
    </domain-config>
</network-security-config>`);

    assert.throws(() => parseXml("<root><child></other></root>"), /mismatched/);
    assert.throws(() => parseXml("<!-- unclosed <root/>"), /unterminated XML comment/);
    assert.throws(() => parseXml('<root a="1" a="2" />'), /duplicate attribute/);
});

test("parseJson5 preserves URLs inside strings while stripping line and block comments", () => {
    const parsed = parseJson5(`{
        // line comment
        "$schema": "https://schema.tauri.app/config/2",
        /* block comment */
        "csp": "frame-src 'self' https://www.google.com",
    }`);
    assert.equal(parsed.$schema, "https://schema.tauri.app/config/2");
    assert.equal(parsed.csp, "frame-src 'self' https://www.google.com");
});

test("baseline fixture repo passes tiers 1, 2, and 3 cleanly with exit 0", () => {
    withTempDir((dir) => {
        writeFixtureRepo(dir);
        for (const tier of ["1", "2", "3", "all"]) {
            const res = spawnSync("node", [matrixScript, "--repo", dir, "--tier", tier], {
                encoding: "utf8",
            });
            assert.equal(res.status, 0, `tier ${tier} should pass:\n${res.stdout}\n${res.stderr}`);
            assert.match(res.stdout, /^verdict tier\d /m);
            assert.doesNotMatch(res.stdout, /^verdict .+ 1 FAIL /m);
        }
    });
});

test("every injected static file fault in FAULT_NAMES makes the contract matrix exit 1", () => {
    assert.ok(FAULT_NAMES.length >= 20, "expected broad fault coverage");
    for (const fault of FAULT_NAMES) {
        withTempDir((dir) => {
            writeFixtureRepo(dir, { fault });
            const res = spawnSync("node", [matrixScript, "--repo", dir, "--tier", "1"], {
                encoding: "utf8",
            });
            assert.equal(
                res.status,
                1,
                `fault "${fault}" must cause tier 1 exit 1 (got ${res.status}):\n${res.stdout}\n${res.stderr}`,
            );
            assert.match(res.stdout, /^verdict tier1 .+ 1 FAIL /m, `fault "${fault}" must emit a FAIL verdict`);
        });
    }
});

test("missing mobile/android directory exits 2 with PREREQ verdict", () => {
    withTempDir((dir) => {
        const res = spawnSync("node", [matrixScript, "--repo", dir, "--tier", "1"], {
            encoding: "utf8",
        });
        assert.equal(res.status, 2, `missing mobile/android must exit 2 (got ${res.status})`);
        assert.match(res.stdout, /^verdict prereq android-project 2 PREREQ /m);
    });
});

test("validateAndroidManifest rejects commented-out allowBackup or extra chan scheme activity", () => {
    assert.throws(
        () =>
            validateAndroidManifest(`<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <uses-permission android:name="android.permission.INTERNET" />
    <!-- android:allowBackup="false" -->
    <application
        android:fullBackupContent="false"
        android:dataExtractionRules="@xml/data_extraction_rules"
        android:networkSecurityConfig="@xml/network_security_config"
        android:usesCleartextTraffic="false">
        <activity android:name=".MainActivity" android:exported="true" android:launchMode="singleTask" android:windowSoftInputMode="adjustResize">
            <intent-filter>
                <action android:name="android.intent.action.MAIN" />
                <category android:name="android.intent.category.LAUNCHER" />
            </intent-filter>
        </activity>
        <activity android:name=".AuthCallbackActivity" android:exported="true" android:noHistory="true" android:theme="@android:style/Theme.NoDisplay">
            <intent-filter>
                <action android:name="android.intent.action.VIEW" />
                <category android:name="android.intent.category.DEFAULT" />
                <category android:name="android.intent.category.BROWSABLE" />
                <data android:scheme="chan" android:host="auth" android:path="/callback" />
            </intent-filter>
        </activity>
    </application>
</manifest>`),
        /allowBackup/,
    );
});
