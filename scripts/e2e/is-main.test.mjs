import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative } from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { isMain } from "./is-main.mjs";

const E2E_DIR = dirname(fileURLToPath(import.meta.url));
const SELF_PATH = fileURLToPath(import.meta.url);

const GUARDED_CASES = [
    { rel: "stub-identity.mjs", args: [], expectedRc: 2, expectText: "usage: stub-identity.mjs" },
    { rel: "wireguard-enrollment-oracle.mjs", args: [], expectedRc: 1, expectText: "wireguard-enrollment-oracle: usage:" },
    { rel: "android/android-contract-matrix.mjs", args: ["--bogus"], expectedRc: 2, expectText: "unknown arg: --bogus" },
    { rel: "android/android-mock-gateway.mjs", args: [], expectedRc: 2, expectText: "--tls-cert and --tls-key are required" },
    { rel: "android/mock-terminal-server.mjs", args: [], expectedRc: 2, expectText: "--dist directory missing" },
    { rel: "android/emulator-smoke-oracle.mjs", args: [], expectedRc: 1, expectText: "emulator-smoke-oracle: usage:" },
    { rel: "android/emulator-cdp-driver.mjs", args: [], expectedRc: 2, expectText: "usage: emulator-cdp-driver.mjs" },
    { rel: "browser-smoke/lib/terminal-fixture.mjs", args: [], expectedRc: 1, expectText: "terminal fixture: PTY_REQUIRED" },
    { rel: "ios/mock-gateway.mjs", args: ["--bogus"], expectedRc: 2, expectText: "unknown option: --bogus" },
    { rel: "ios/sim-smoke-oracle.mjs", args: [], expectedRc: 1, expectText: "sim-smoke-oracle: usage:" },
    { rel: "ios/ios-wireguard-oracle.mjs", args: [], expectedRc: 1, expectText: "ios-wireguard-oracle: usage:" },
    { rel: "terminal-pixels/build-ghostty.mjs", args: [], expectedRc: 2, expectText: "usage: build-ghostty.mjs" },
    { rel: "desktop-observations/terminal-size-reader.mjs", args: ["--preflight"], expectedRc: 0, expectText: '"control":"passed"' },
    { rel: "desktop-observations/reload-after-network-kill.mjs", args: ["--bogus"], expectedRc: 1, expectText: "Unknown option '--bogus'" },
    { rel: "desktop-observations/survey-links-native.mjs", args: ["--bogus"], expectedRc: 1, expectText: "Unknown option '--bogus'" },
];

function findIsMainImporters(dir, rootDir = dir) {
    const found = [];
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
        if (entry.name === "node_modules") continue;
        const full = join(dir, entry.name);
        if (entry.isDirectory()) {
            found.push(...findIsMainImporters(full, rootDir));
        } else if (entry.isFile() && entry.name.endsWith(".mjs")) {
            const rel = relative(rootDir, full).split("\\").join("/");
            if (rel === "is-main.mjs" || rel === "is-main.test.mjs") continue;
            const text = readFileSync(full, "utf8");
            if (/\bfrom\s+["'][^"']*\/is-main\.mjs["']/.test(text)) {
                found.push(rel);
            }
        }
    }
    return found.sort();
}

test("isMain matches canonical, symlinked directory, and symlinked file paths", () => {
    const tempDir = mkdtempSync(join(tmpdir(), "chan-is-main-"));
    try {
        const linkedDir = join(tempDir, "e2e-link");
        const linkedFile = join(tempDir, "self-link.mjs");
        symlinkSync(E2E_DIR, linkedDir);
        symlinkSync(SELF_PATH, linkedFile);

        assert.equal(isMain(import.meta.url, SELF_PATH), true);
        assert.equal(isMain(import.meta.url, join(linkedDir, "is-main.test.mjs")), true);
        assert.equal(isMain(import.meta.url, linkedFile), true);
        assert.equal(isMain(import.meta.url, join(E2E_DIR, "is-main.mjs")), false);
        assert.equal(isMain(import.meta.url, ""), false);
        assert.equal(isMain(import.meta.url, undefined), false);
        assert.equal(isMain(import.meta.url, join(tempDir, "missing-script.mjs")), false);
    } finally {
        rmSync(tempDir, { recursive: true, force: true });
    }
});

test("guarded case list matches every script under scripts/e2e importing is-main.mjs", () => {
    const listed = GUARDED_CASES.map((item) => item.rel).sort();
    const importers = findIsMainImporters(E2E_DIR);
    assert.deepEqual(listed, importers);
});

test("findIsMainImporters skips node_modules directories while still finding scripts outside them", () => {
    const tempDir = mkdtempSync(join(tmpdir(), "chan-is-main-nm-"));
    try {
        const nestedDep = join(tempDir, "browser-smoke", "node_modules", "dep");
        const topDep = join(tempDir, "node_modules", "dep");
        const ownScript = join(tempDir, "sub");
        mkdirSync(nestedDep, { recursive: true });
        mkdirSync(topDep, { recursive: true });
        mkdirSync(ownScript, { recursive: true });

        writeFileSync(
            join(nestedDep, "cli.mjs"),
            'import { isMain } from "../../../is-main.mjs";\nexport const arg = process.argv[1];\nexport { isMain };\n',
        );
        writeFileSync(
            join(topDep, "cli.mjs"),
            'import { isMain } from "../../is-main.mjs";\nexport const arg = process.argv[1];\nexport { isMain };\n',
        );
        writeFileSync(
            join(ownScript, "tool.mjs"),
            'import { isMain } from "../is-main.mjs";\nexport { isMain };\n',
        );

        assert.deepEqual(findIsMainImporters(tempDir), ["sub/tool.mjs"]);
    } finally {
        rmSync(tempDir, { recursive: true, force: true });
    }
});

test("e2e scripts run their main entrypoint through a symlinked directory", () => {
    const tempDir = mkdtempSync(join(tmpdir(), "chan-e2e-symlink-"));
    try {
        const linkedDir = join(tempDir, "e2e-link");
        symlinkSync(E2E_DIR, linkedDir);

        for (const item of GUARDED_CASES) {
            const realRes = spawnSync(process.execPath, [join(E2E_DIR, item.rel), ...item.args], { encoding: "utf8" });
            const symRes = spawnSync(process.execPath, [join(linkedDir, item.rel), ...item.args], { encoding: "utf8" });
            const realOut = `${realRes.stdout}${realRes.stderr}`;
            const symOut = `${symRes.stdout}${symRes.stderr}`;

            assert.equal(realRes.status, item.expectedRc, `${item.rel} direct rc`);
            assert.equal(symRes.status, item.expectedRc, `${item.rel} symlink rc`);
            assert.ok(realOut.includes(item.expectText), `${item.rel} direct output missing ${item.expectText}: ${realOut}`);
            assert.ok(symOut.includes(item.expectText), `${item.rel} symlink output missing ${item.expectText}: ${symOut}`);
        }
    } finally {
        rmSync(tempDir, { recursive: true, force: true });
    }
});

test("importing guarded modules with a non-existent argv[1] does not throw or run main", () => {
    const modules = [
        "stub-identity.mjs",
        "wireguard-enrollment-oracle.mjs",
        "ios/ios-wireguard-oracle.mjs",
        "android/emulator-smoke-oracle.mjs",
        "desktop-observations/terminal-size-reader.mjs",
        "desktop-observations/survey-links-native.mjs",
    ];
    for (const rel of modules) {
        const modUrl = pathToFileURL(join(E2E_DIR, rel)).href;
        const res = spawnSync(
            process.execPath,
            ["-e", `import(${JSON.stringify(modUrl)}).then(() => console.log("IMPORTED_OK"))`, "nonexistent-arg-value"],
            { encoding: "utf8" },
        );
        assert.equal(res.status, 0, `${rel} import failed: ${res.stderr}`);
        assert.equal(res.stdout.trim(), "IMPORTED_OK", `${rel} import ran main unexpectedly: ${res.stdout}`);
    }
});
