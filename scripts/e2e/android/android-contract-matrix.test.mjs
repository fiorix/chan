import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
    FAULT_NAMES,
    androidVersionCodeFromSemver,
    parseJson5,
    parseXml,
    readWorkspaceVersion,
    validateAndroidManifest,
    validateBuildGradle,
    validateNetworkSecurityConfig,
    writeFixtureRepo,
} from "./android-contract-matrix.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const matrixScript = join(here, "android-contract-matrix.mjs");
const runnerScript = join(here, "run-e2e.sh");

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
    assert.equal(FAULT_NAMES.length, 54, "expected all 54 named static-file faults");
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

test("validateNetworkSecurityConfig rejects inherited cleartext in nested domain-config", () => {
    assert.throws(
        () =>
            validateNetworkSecurityConfig(`<?xml version="1.0" encoding="utf-8"?>
<network-security-config>
    <base-config cleartextTrafficPermitted="false">
        <trust-anchors><certificates src="system" /></trust-anchors>
    </base-config>
    <domain-config cleartextTrafficPermitted="true">
        <domain includeSubdomains="false">127.0.0.1</domain>
        <domain includeSubdomains="false">localhost</domain>
        <domain-config>
            <domain includeSubdomains="false">example.com</domain>
        </domain-config>
    </domain-config>
</network-security-config>`),
        /non-loopback/,
    );
});

test("run-e2e.sh --probe-red fails when --list-faults fails or returns too few faults", () => {
    for (const [label, body] of [
        ["list-faults exits 1", 'if (process.argv.includes("--list-faults")) process.exit(1);'],
        ["list-faults empty", 'if (process.argv.includes("--list-faults")) process.exit(0);'],
        [
            "list-faults truncated",
            'if (process.argv.includes("--list-faults")) { console.log("cleartext-base"); process.exit(0); }',
        ],
    ]) {
        withTempDir((dir) => {
            const fakeMatrix = join(dir, "fake-matrix.mjs");
            const fakeTarget = join(dir, "target");
            writeFileSync(
                fakeMatrix,
                `import { mkdirSync } from "node:fs";
${body}
if (process.argv.includes("--write-fixture")) {
    const out = process.argv[process.argv.indexOf("--write-fixture") + 1];
    mkdirSync(out, { recursive: true });
    process.exit(0);
}
console.log("verdict tier1 ok 0 PASS ok");
`,
            );
            const res = spawnSync("bash", [runnerScript, "--probe-red"], {
                encoding: "utf8",
                env: {
                    ...process.env,
                    CARGO_TARGET_DIR: fakeTarget,
                    CHAN_ANDROID_E2E_MATRIX_SCRIPT: fakeMatrix,
                },
            });
            assert.equal(
                res.status,
                1,
                `${label}: expected run-e2e.sh --probe-red exit 1 (got ${res.status}):\n${res.stdout}\n${res.stderr}`,
            );
            assert.match(res.stderr + res.stdout, /verdict probe-red probe-fault-list 1 FAIL /);
        });
    }
});

test("run-e2e.sh --tier 1 fails when the matrix emits fewer verdicts than expected", (t) => {
    if (process.env.CHAN_ANDROID_E2E_SKIP_NESTED_RUNNER_TEST === "1") {
        t.skip("avoid recursive run-e2e.sh invocation inside tier1 node-harness-tests");
        return;
    }
    withTempDir((dir) => {
        const fakeMatrix = join(dir, "truncated-matrix.mjs");
        const fakeVitest = join(dir, "fake-vitest-pass.sh");
        const fakeTarget = join(dir, "target");
        writeFileSync(
            fakeMatrix,
            `console.log("verdict tier1 a1-only-one 0 PASS truncated");\n`,
        );
        writeFileSync(
            fakeVitest,
            `#!/usr/bin/env bash
out=""
for arg in "$@"; do
    case "$arg" in --outputFile=*) out="\${arg#--outputFile=}" ;; esac
done
printf '{"testResults":[{"status":"passed","assertionResults":[{"ancestorTitles":["tier1"],"title":"a5-1","status":"passed"},{"ancestorTitles":["tier1"],"title":"a5-2","status":"passed"},{"ancestorTitles":["tier1"],"title":"a5-3","status":"passed"},{"ancestorTitles":["tier1"],"title":"a5-4","status":"passed"},{"ancestorTitles":["tier1"],"title":"a5-5","status":"passed"}]}]}\\n' >"$out"
exit 0
`,
        );
        chmodSync(fakeVitest, 0o755);
        const res = spawnSync("bash", [runnerScript, "--tier", "1", "--repo", dir], {
            encoding: "utf8",
            env: {
                ...process.env,
                CARGO_TARGET_DIR: fakeTarget,
                CHAN_E2E_VITEST_BIN: fakeVitest,
                CHAN_ANDROID_E2E_MATRIX_SCRIPT: fakeMatrix,
                CHAN_ANDROID_E2E_SKIP_NESTED_RUNNER_TEST: "1",
            },
        });
        assert.equal(
            res.status,
            1,
            `truncated tier1 matrix must cause exit 1 (got ${res.status}):\n${res.stdout}\n${res.stderr}`,
        );
        assert.match(res.stdout, /verdict stream stream-count 1 FAIL expected 19 verdicts, got 1/);
    });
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

test("build.gradle.kts versionCode and versionName track workspace Cargo.toml version dynamically", () => {
    assert.equal(androidVersionCodeFromSemver("0.136.0"), "136000");
    assert.equal(androidVersionCodeFromSemver("0.137.0-rc0"), "137000");
    assert.equal(androidVersionCodeFromSemver("1.2.3"), "1002003");
    assert.equal(readWorkspaceVersion('[workspace.package]\nversion = "0.137.0"\n'), "0.137.0");

    withTempDir((dir) => {
        writeFixtureRepo(dir);
        const bumpVersion = "0.137.0";
        const bumpCode = "137000";
        writeFileSync(join(dir, "Cargo.toml"), `[workspace.package]\nversion = "${bumpVersion}"\n`);
        for (const rel of ["mobile/ios/tauri.conf.json5", "mobile/android/tauri.conf.json5"]) {
            const p = join(dir, rel);
            const old = readFileSync(p, "utf8");
            writeFileSync(p, old.replace(/"version"\s*:\s*"[^"]+"/, `"version": "${bumpVersion}"`));
        }
        writeFileSync(
            join(dir, "mobile/android/gen/android/app/tauri.properties"),
            `tauri.android.versionName=${bumpVersion}\ntauri.android.versionCode=${bumpCode}\n`,
        );

        // Leaving build.gradle.kts behind on the previous version must fail tier 1.
        const staleRes = spawnSync("node", [matrixScript, "--repo", dir, "--tier", "1"], { encoding: "utf8" });
        assert.equal(staleRes.status, 1, `stale build.gradle.kts must fail:\n${staleRes.stdout}`);
        assert.match(staleRes.stdout, /^verdict tier1 a1-gradle-sdk-and-deps 1 FAIL /m);

        // Updating only versionName while leaving versionCode stale must still fail.
        const gradlePath = join(dir, "mobile/android/gen/android/app/build.gradle.kts");
        const origGradle = readFileSync(gradlePath, "utf8");
        const onlyNameUpdated = origGradle.replace(
            /"tauri\.android\.versionName",\s*"[^"]+"/,
            `"tauri.android.versionName", "${bumpVersion}"`,
        );
        writeFileSync(gradlePath, onlyNameUpdated);
        const staleCodeRes = spawnSync("node", [matrixScript, "--repo", dir, "--tier", "1"], { encoding: "utf8" });
        assert.equal(staleCodeRes.status, 1, `stale versionCode must fail:\n${staleCodeRes.stdout}`);
        assert.match(staleCodeRes.stdout, /^verdict tier1 a1-gradle-sdk-and-deps 1 FAIL /m);

        // Updating both versionName and versionCode to match workspace Cargo.toml must pass.
        const bothUpdated = onlyNameUpdated.replace(
            /"tauri\.android\.versionCode",\s*"\d+"/,
            `"tauri.android.versionCode", "${bumpCode}"`,
        );
        writeFileSync(gradlePath, bothUpdated);
        const greenRes = spawnSync("node", [matrixScript, "--repo", dir, "--tier", "1"], { encoding: "utf8" });
        assert.equal(greenRes.status, 0, `aligned bump must pass:\n${greenRes.stdout}\n${greenRes.stderr}`);

        // Prerelease suffixes keep the same numeric versionCode formula.
        const rcGradle = bothUpdated.replace(
            `"tauri.android.versionName", "${bumpVersion}"`,
            '"tauri.android.versionName", "0.137.0-rc0"',
        );
        assert.doesNotThrow(() => validateBuildGradle(rcGradle, "0.137.0-rc0"));
    });
});
