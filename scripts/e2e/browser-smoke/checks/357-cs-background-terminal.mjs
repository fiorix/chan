// A command-created terminal runs and accepts input before its first display.
// Its first visible canvas must paint; switching away reports focus out.

import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function poll(read, accept, label, timeout = 30_000) {
  const end = Date.now() + timeout;
  let value;
  while (Date.now() < end) {
    let readOk = false;
    try {
      value = await read();
      readOk = true;
    } catch (error) {
      value = { error: error?.message ?? String(error) };
    }
    if (readOk && accept(value)) return value;
    await sleep(100);
  }
  throw new Error(`${label}: ${JSON.stringify(value)}`);
}

export default {
  name: "cs-background-terminal",
  async run(ctx) {
    const run = Date.now().toString(36);
    const windowId = `cs-background-terminal-${run}`;
    const name = `background-${run}`;
    const receipt = join(ctx.outDir, `${name}.receipt`);
    const script = join(ctx.outDir, `${name}.py`);
    writeFileSync(script, `import os, select, sys, termios, time\nfd = sys.stdin.fileno()\nold = termios.tcgetattr(fd)\nraw = termios.tcgetattr(fd)\nraw[3] &= ~(termios.ECHO | termios.ICANON)\nraw[6][termios.VMIN] = 0\nraw[6][termios.VTIME] = 0\ntermios.tcsetattr(fd, termios.TCSANOW, raw)\nsys.stdout.write('\\x1b[?1004hBACKGROUND_PAINT_${run}\\n')\nsys.stdout.flush()\nend = time.monotonic() + 120\nseen = b''\nwhile time.monotonic() < end:\n    if select.select([fd], [], [], .1)[0]:\n        seen += os.read(fd, 4096)\n        temp = '${receipt}.tmp'\n        with open(temp, 'w') as out: out.write(seen.hex())\n        os.replace(temp, '${receipt}')\n    time.sleep(.01)\ntermios.tcsetattr(fd, termios.TCSANOW, old)\n`);
    const page = await ctx.browser.newPage();
    const env = { ...process.env, CHAN_CONTROL_SOCKET: ctx.controlSocket, CHAN_WINDOW_ID: windowId, CHAN_WORKSPACE_PATH: ctx.workspaceDir };
    const cs = (args) => ctx.exec(ctx.chanBin, ["shell", ...args], { cwd: ctx.workspaceDir, env, timeout: 90_000 });
    const layout = async () => JSON.parse(String((await cs(["pane", "list", "--json"])).stdout));
    const scrollback = async () => String((await cs(["terminal", "scrollback", "--tab-name", name])).stdout);
    const readings = {};
    try {
      const url = new URL(ctx.serverUrl);
      url.searchParams.set("w", windowId);
      await page.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
      await page.waitForSelector(".pane", { timeout: 30_000 });
      await page.bringToFront();
      await ctx.waitWindowLive(windowId);
      const caller = (await layout()).activePaneId;
      await cs(["terminal", "new", "--tab-name", `caller-${run}`, "--focus"]);
      await page.waitForSelector(`.pane[data-pane-id="${caller}"] .terminal-tab.active .terminal-host canvas`, { visible: true, timeout: 30_000 });
      const before = await layout();
      await cs(["terminal", "new", "--tab-name", name, "--command", `python3 ${script}`]);
      await poll(scrollback, (value) => value.includes(`BACKGROUND_PAINT_${run}`), "background command output");
      readings.afterCreate = await layout();
      if (readings.afterCreate.activePaneId !== caller || readings.afterCreate.panes[0].sides.a.activeTabId !== before.panes[0].sides.a.activeTabId) throw new Error("background terminal changed selection");
      await cs(["terminal", "write", "--tab-name", name, "focus-poke\n"]);
      readings.input = await poll(() => existsSync(receipt) ? readFileSync(receipt, "utf8") : "", (hex) => hex.includes(Buffer.from("focus-poke\n").toString("hex")), "background terminal input");
      const state = await layout();
      const tab = state.panes[0].sides.a.tabs.find((entry) => entry.title === name);
      if (!tab) throw new Error("background terminal tab missing");
      readings.beforeActivation = existsSync(receipt) ? readFileSync(receipt, "utf8") : "";
      if (readings.beforeActivation.includes("1b5b49")) throw new Error("background terminal received focus-in before activation");
      const clicked = await page.evaluate((paneId, title) => {
        const root = document.querySelector(`.pane[data-pane-id="${paneId}"]`);
        const entry = [...(root?.querySelectorAll('[role="tab"]') ?? [])].find((candidate) => candidate.textContent?.includes(title));
        if (!(entry instanceof HTMLElement)) return false;
        entry.click();
        return true;
      }, caller, name);
      if (!clicked) throw new Error("could not select background terminal tab");
      await poll(layout, (value) => value.panes[0].sides.a.activeTabId === tab.id, "first activation");
      readings.paint = await poll(() => page.evaluate((tabId) => {
        const canvas = document.querySelector(`.terminal-tab.active[data-terminal-tab-id="${tabId}"] .terminal-host > canvas`);
        if (!canvas) return null;
        const data = canvas.getContext("2d").getImageData(0, 0, canvas.width, canvas.height).data;
        const counts = new Map();
        for (let i = 0; i < data.length; i += 4 * 97) {
          const key = (data[i] << 16) | (data[i + 1] << 8) | data[i + 2];
          counts.set(key, (counts.get(key) ?? 0) + 1);
        }
        const bg = [...counts.entries()].sort((a, b) => b[1] - a[1])[0]?.[0] ?? 0;
        let painted = 0;
        for (let i = 0; i < data.length; i += 4) {
          const key = (data[i] << 16) | (data[i + 1] << 8) | data[i + 2];
          if (key !== bg) painted++;
        }
        return { painted, width: canvas.width, height: canvas.height };
      }, tab.id), (value) => value?.painted > 200 && value.width > 0 && value.height > 0, "first canvas paint", 10_000);
      await ctx.shot("357-first-paint", page);
      await cs(["terminal", "new", "--tab-name", `return-${run}`, "--focus"]);
      readings.focus = await poll(() => existsSync(receipt) ? readFileSync(receipt, "utf8") : "", (hex) => hex.includes("1b5b4f"), "focus-out report");
      return readings;
    } catch (error) {
      error.smokeDetails = readings;
      throw error;
    } finally {
      await cs(["terminal", "close", "--tab-name", name]).catch(() => {});
      await cs(["terminal", "close", "--tab-name", `caller-${run}`]).catch(() => {});
      await cs(["terminal", "close", "--tab-name", `return-${run}`]).catch(() => {});
      await page.close();
      rmSync(script, { force: true });
    }
  },
};
