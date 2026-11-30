// A command script running in a real terminal observes every creator frame.
// The script waits for the browser to record each step before issuing the next.

import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function poll(read, accept, label, timeout = 30_000) {
  const end = Date.now() + timeout;
  let value;
  while (Date.now() < end) {
    value = await read();
    if (accept(value)) return value;
    await sleep(100);
  }
  throw new Error(`${label}: ${JSON.stringify(value)}`);
}

async function cs(ctx, windowId, args) {
  return ctx.exec(ctx.chanBin, ["shell", ...args], {
    cwd: ctx.workspaceDir,
    env: { ...process.env, CHAN_CONTROL_SOCKET: ctx.controlSocket, CHAN_WINDOW_ID: windowId, CHAN_WORKSPACE_PATH: ctx.workspaceDir },
    timeout: 120_000,
  });
}

async function layout(ctx, windowId) {
  const { stdout } = await cs(ctx, windowId, ["pane", "list", "--json"]);
  return JSON.parse(String(stdout));
}

function selections(state) {
  return Object.fromEntries(state.panes.map((pane) => [pane.id, {
    side: pane.activeSide,
    a: pane.sides.a.activeTabId,
    b: pane.sides.b.activeTabId,
  }]));
}

async function keyboard(page) {
  return page.evaluate(() => {
    const element = document.activeElement;
    return {
      tag: element?.tagName ?? null,
      pane: element?.closest?.(".pane")?.getAttribute("data-pane-id") ?? null,
      terminal: !!element?.closest?.(".terminal-tab"),
    };
  });
}

function scriptFor(focus, file, config) {
  const flag = focus ? " --focus" : "";
  return `#!/bin/sh
set -eu
step() {
  printf '%s\\n' "$2" > "$CS_STEP_DIR/step-$1"
  while [ ! -f "$CS_STEP_DIR/ack-$1" ]; do sleep .05; done
}
while [ ! -f "$CS_STEP_DIR/start" ]; do sleep .05; done
caller=$CS_CALLER
right=$("$CS_BIN" shell pane new right${flag})
step 0 "$right"
"$CS_BIN" shell terminal new --pane "$caller" --tab-name "focus-sibling-$CS_RUN"${flag}
step 1 sibling
"$CS_BIN" shell terminal new --pane "$right" --side b --tab-name "focus-other-$CS_RUN"${flag}
step 2 other
empty=$("$CS_BIN" shell pane new bottom --pane "$right"${flag})
step 3 "$empty"
"$CS_BIN" shell terminal new --pane "$empty" --tab-name "focus-empty-$CS_RUN"${flag}
step 4 empty-tab
"$CS_BIN" shell open "${file}" --pane "$right" --side a${flag}
step 5 open
"$CS_BIN" shell graph --pane "$right" --side a${flag}
step 6 graph
"$CS_BIN" shell dashboard --pane "$right" --side a${flag}
step 7 dashboard
"$CS_BIN" shell terminal team new "focus-team-$CS_RUN" --config "${config}" --tabs --pane "$right" --side a${flag}
step 8 team
"$CS_BIN" shell pane swap "$right" --pane "$caller"
step 9 swap
printf done > "$CS_STEP_DIR/done"
`;
}

export default {
  name: "cs-focus-script",
  async run(ctx) {
    const run = Date.now().toString(36);
    const file = `focus-script-${run}.md`;
    const config = join(ctx.outDir, `focus-script-${run}.toml`);
    writeFileSync(join(ctx.workspaceDir, file), "# Focus script\n");
    writeFileSync(config, `team_name = "focus-script-${run}"\nhost_name = "Smoke"\nhost_handle = "@@Smoke"\ntab_group = "focus-script-${run}"\n[[members]]\nhandle = "@@FocusLead${run}"\ncommand = ""\nis_lead = true\n[[members]]\nhandle = "@@FocusHand${run}"\ncommand = ""\n`);
    const readings = [];
    try {
      for (const focused of [false, true]) {
        const windowId = `cs-focus-${focused ? "yes" : "no"}-${run}`;
        const dir = join(ctx.outDir, windowId);
        mkdirSync(dir);
        const script = join(dir, "drive.sh");
        writeFileSync(script, scriptFor(focused, file, config));
        const page = await ctx.browser.newPage();
        try {
          const url = new URL(ctx.serverUrl);
          url.searchParams.set("w", windowId);
          await page.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
          await page.waitForSelector(".pane", { timeout: 30_000 });
          await page.bringToFront();
          await ctx.waitWindowLive(windowId);
          const initial = await layout(ctx, windowId);
          const caller = initial.activePaneId;
          await cs(ctx, windowId, ["terminal", "new", "--tab-name", `focus-caller-${run}-${focused}`, "--command", `sh ${script}`, "--env", `CS_BIN=${ctx.chanBin}`, "--env", `CS_STEP_DIR=${dir}`, "--env", `CS_RUN=${run}`, "--env", `CS_CALLER=${caller}`, "--focus"]);
          await page.waitForSelector(`.pane[data-pane-id="${caller}"] .terminal-tab.active .terminal-host canvas`, { visible: true, timeout: 30_000 });
          await poll(() => keyboard(page), (value) => value.terminal && value.pane === caller, "caller terminal focus");
          const baseline = await layout(ctx, windowId);
          let previous = selections(baseline);
          writeFileSync(join(dir, "start"), "");
          let right;
          let empty;
          for (let index = 0; index < 10; index++) {
            const marker = join(dir, `step-${index}`);
            await poll(() => existsSync(marker), Boolean, `script step ${index}`, 120_000);
            if (index === 0) right = readFileSync(marker, "utf8").trim();
            if (index === 3) empty = readFileSync(marker, "utf8").trim();
            const state = await poll(() => layout(ctx, windowId), (value) => {
              if (index === 0) return !!value.panes.find((pane) => pane.id === right);
              if (index === 3) return value.panes.length === 3;
              if (index === 9) return value.activePaneId === (focused ? caller : right);
              const target = index === 1 ? caller : index === 4 ? empty : right;
              const side = index === 2 ? "b" : "a";
              const kind = [null, "terminal", "terminal", null, "terminal", "file", "graph", "dashboard", "terminal"][index];
              const title = index === 1 ? `focus-sibling-${run}` : index === 2 ? `focus-other-${run}` : index === 4 ? `focus-empty-${run}` : index === 5 ? file : index === 8 ? `@@FocusLead${run}` : null;
              return !kind || value.panes.find((pane) => pane.id === target)?.sides[side].tabs.some((tab) => tab.kind === kind && (!title || tab.title === title));
            }, `layout after step ${index}`);
            const selected = selections(state);
            const active = await keyboard(page);
            readings.push({ focused, index, active, activePaneId: state.activePaneId, selected });
            if (!focused && index < 9) {
              if (state.activePaneId !== caller || !active.terminal || active.pane !== caller) throw new Error(`background step ${index} moved keyboard: ${JSON.stringify(readings.at(-1))}`);
              for (const [paneId, before] of Object.entries(previous)) {
                const after = selected[paneId];
                if (!after || after.side !== before.side || (before.a && after.a !== before.a) || (before.b && after.b !== before.b)) throw new Error(`background step ${index} changed selection in ${paneId}: ${JSON.stringify(readings.at(-1))}`);
              }
            }
            if (focused && index < 9) {
              const expected = index === 1 ? caller : index === 3 || index === 4 ? empty : right;
              if (state.activePaneId !== expected) throw new Error(`--focus step ${index} selected ${state.activePaneId}, expected ${expected}`);
              if ([1, 2, 4, 5, 6, 7, 8].includes(index)) {
                const side = index === 2 ? "b" : "a";
                const target = index === 1 ? caller : index === 4 ? empty : right;
                const selectedTab = state.panes.find((pane) => pane.id === target)?.sides[side];
                if (selected[target]?.side !== side || !selectedTab?.activeTabId) throw new Error(`--focus step ${index} did not select its tab and side: ${JSON.stringify(readings.at(-1))}`);
                const title = index === 1 ? `focus-sibling-${run}` : index === 2 ? `focus-other-${run}` : index === 4 ? `focus-empty-${run}` : index === 5 ? file : index === 8 ? `@@FocusLead${run}` : null;
                const kind = index === 6 ? "graph" : index === 7 ? "dashboard" : null;
                const activeTab = selectedTab.tabs.find((tab) => tab.id === selectedTab.activeTabId);
                if ((title && activeTab?.title !== title) || (kind && activeTab?.kind !== kind)) throw new Error(`--focus step ${index} selected ${JSON.stringify(activeTab)}`);
              }
            }
            if (index === 9 && (!active.terminal || active.pane !== state.activePaneId)) throw new Error(`swap lost terminal keyboard: ${JSON.stringify(readings.at(-1))}`);
            previous = selected;
            writeFileSync(join(dir, `ack-${index}`), "");
          }
          await poll(() => existsSync(join(dir, "done")), Boolean, "script completion");
          await ctx.shot(`356-${focused ? "focused" : "background"}`, page);
        } finally {
          for (const name of [`focus-caller-${run}-${focused}`, `focus-sibling-${run}`, `focus-other-${run}`, `focus-empty-${run}`, `@@FocusLead${run}`, `@@FocusHand${run}`]) {
            await cs(ctx, windowId, ["terminal", "close", "--tab-name", name]).catch(() => {});
          }
          await page.close();
        }
      }
      return readings;
    } catch (error) {
      error.smokeDetails = readings;
      throw error;
    } finally {
      rmSync(join(ctx.workspaceDir, file), { force: true });
      rmSync(join(ctx.workspaceDir, `focus-team-${run}`), { recursive: true, force: true });
    }
  },
};
