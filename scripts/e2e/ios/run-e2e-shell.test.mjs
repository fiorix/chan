import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const source = readFileSync(fileURLToPath(new URL("./run-e2e.sh", import.meta.url)), "utf8");
const bash = process.env.CHAN_E2E_BASH_BIN || (process.platform === "darwin" ? "/bin/bash" : "bash");

function replaceTier4(body) {
    const start = source.indexOf("run_tier4() {");
    const end = source.indexOf('\n}\n\ncase "$MODE" in', start) + 2;
    assert.ok(start >= 0 && end > start, "tier 4 function is present");
    return source.slice(0, start) + `run_tier4() {\n    ${body}\n}` + source.slice(end);
}

test("tier 4 preserves empty and populated arguments and rejects empty or aborted runs", { skip: process.platform === "win32" }, () => {
    const root = mkdtempSync(path.join(os.tmpdir(), "chan-ios-runner-"));
    const scripts = path.join(root, "scripts", "e2e", "ios");
    const bin = path.join(root, "bin");
    mkdirSync(scripts, { recursive: true });
    mkdirSync(bin);
    const simulator = path.join(scripts, "run-simulator-smoke.sh");
    const wireguard = path.join(scripts, "run-wireguard-mock-e2e.sh");
    const cargo = path.join(bin, "cargo");
    writeFileSync(simulator, `#!/bin/sh
if [ "$#" -eq 0 ]; then
    echo 'verdict tier4 sim-args 0 PASS no simulator arguments'
elif [ "$#" -eq 1 ] && [ "$1" = --skip-build ]; then
    echo 'verdict tier4 sim-args 0 PASS skip-build argument preserved'
else
    echo 'verdict tier4 sim-args 1 FAIL unexpected simulator arguments'
    exit 1
fi
`);
    writeFileSync(wireguard, "#!/bin/sh\necho 'verdict tier4 wg-stub 0 PASS fixture'\n");
    writeFileSync(cargo, "#!/bin/sh\nexit 0\n");
    for (const file of [simulator, wireguard, cargo]) chmodSync(file, 0o755);

    function run(script, args = ["--tier", "4"]) {
        const file = path.join(scripts, "run-e2e.sh");
        writeFileSync(file, script);
        const result = spawnSync(bash, [file, ...args], {
            cwd: root,
            env: { ...process.env, PATH: `${bin}${path.delimiter}${process.env.PATH || ""}` },
            encoding: "utf8",
        });
        if (result.error) throw result.error;
        return { status: result.status, output: result.stdout + result.stderr };
    }

    try {
        const emptyArgs = run(source);
        assert.equal(emptyArgs.status, 0, emptyArgs.output);
        assert.match(emptyArgs.output, /verdict tier4 sim-args 0 PASS no simulator arguments/);
        assert.match(emptyArgs.output, /summary mode=tier .* pass=4 fail=0 prereq=0/);

        const skipBuild = run(source, ["--tier", "4", "--skip-sim-build"]);
        assert.equal(skipBuild.status, 0, skipBuild.output);
        assert.match(skipBuild.output, /verdict tier4 sim-args 0 PASS skip-build argument preserved/);

        const noVerdicts = run(replaceTier4(":"));
        assert.equal(noVerdicts.status, 1, noVerdicts.output);
        assert.match(noVerdicts.output, /verdict tier runner-empty 1 FAIL selected run produced no verdicts/);
        assert.match(noVerdicts.output, /summary mode=tier .* pass=0 fail=1 prereq=0/);

        const earlyExit = run(replaceTier4("exit 0"));
        assert.equal(earlyExit.status, 1, earlyExit.output);
        assert.match(earlyExit.output, /verdict runner runner-abort 1 FAIL stopped before summary \(rc=0\)/);

        const version = spawnSync(bash, ["-c", 'printf "%s" "$BASH_VERSION"'], { encoding: "utf8" });
        assert.equal(version.status, 0);
        if (version.stdout.startsWith("3.2.")) {
            const safeArgs = '"${sim_args[@]+"${sim_args[@]}"}"';
            assert.equal(source.split(safeArgs).length, 2, "one guarded simulator array expansion");
            const unguarded = run(source.replace(safeArgs, '"${sim_args[@]}"'));
            assert.equal(unguarded.status, 1, unguarded.output);
            assert.match(unguarded.output, /sim_args\[@\]: unbound variable/);
            assert.match(unguarded.output, /verdict runner runner-abort 1 FAIL/);
        }
    } finally {
        rmSync(root, { recursive: true, force: true });
    }
});
