#!/usr/bin/env node

import { createServer } from "node:http";
import { promises as fs } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import assert from "node:assert/strict";
import { JSDOM } from "jsdom";

import { packageChannels } from "./channels.mjs";

const scriptPath = fileURLToPath(import.meta.url);
const siteRoot = path.resolve(path.dirname(scriptPath), "..");
const distRoot = path.join(siteRoot, "dist");
const docsPath = path.join(siteRoot, "src", "docs.json");
// The same environment as the build, so the expected channels are the
// ones the build rendered.
const channels = packageChannels();

const checks = [
  { path: "/product/", status: 404 },
  { path: "/", status: 200, includes: 'data-site-animation="morph"' },
  ...["/", "/install/", "/devserver/", "/gateway/", "/animations/"].flatMap((path) => [
    { path, status: 200, includes: 'data-mode="dark"' },
    { path, status: 200, excludes: 'href="/product/"' },
    { path, status: 200, excludes: 'id="theme-toggle"' },
    { path, status: 200, includes: 'src="/assets/site-motion.js"' },
    ...(path === "/" ? [] : [{ path, status: 200, includes: 'data-site-animation="waves"' }]),
  ]),
  { path: "/", status: 200, includes: 'href="#library">Explore Chan' },
  { path: "/", status: 200, before: ['id="tour"', 'id="tmux"'] },
  { path: "/", status: 200, includes: 'src="/assets/tour.js"' },
  { path: "/", status: 200, before: ['data-beat="terminal"', 'data-beat="library"'] },
  { path: "/", status: 200, before: ['data-beat="library"', 'data-beat="computers"'] },
  { path: "/", status: 200, before: ['data-beat="computers"', 'data-beat="workspace"'] },
  { path: "/assets/tour.js", status: 200 },
  { path: "/assets/tour.css", status: 200 },
  { path: "/", status: 200, includes: '<img src="/assets/home/tour/terminal-wide.webp" alt="" width="1760" height="1100" fetchpriority="high" />' },
  ...["terminal", "open", "workspace-new", "files", "shell-editor", "editor", "shell-graph", "graph"].flatMap((shot) => [
    { path: `/assets/home/tour/${shot}-wide.webp`, status: 200 },
    { path: `/assets/home/tour/${shot}-narrow.webp`, status: 200 },
  ]),
  ...["terminal-run", "files-run"].flatMap((clip) => [
    { path: `/assets/home/tour/${clip}-wide.mp4`, status: 200 },
    { path: `/assets/home/tour/${clip}-narrow.mp4`, status: 200 },
  ]),
  { path: "/assets/home/tour/workspace-new-run-wide.mp4", status: 200 },
  { path: "/assets/home/tour/editor-run-wide.mp4", status: 200 },
  { path: "/", status: 200, before: ['id="tmux"', 'id="devserver"'] },
  { path: "/", status: 200, before: ['id="devserver"', 'id="gateway"'] },
  { path: "/devserver/", status: 200, includes: 'id="remote-tools"' },
  { path: "/devserver/", status: 200, includes: 'id="collaboration"' },
  { path: "/devserver/", status: 200, includes: 'data-mode="dark"' },
  { path: "/gateway/", status: 200, includes: 'id="operations"' },
  { path: "/gateway/", status: 200, includes: 'id="setup"' },
  { path: "/gateway/", status: 200, includes: 'data-mode="dark"' },
  { path: "/assets/guides.css", status: 200 },
  { path: "/", status: 200, before: ['id="gateway"', 'id="manual"'] },
  { path: "/", status: 200, excludes: "data-carousel" },
  { path: "/", status: 200, excludes: 'src="/assets/home/team-spawn.png"' },
  { path: "/", status: 200, includes: "A supercharged" },
  { path: "/", status: 200, excludes: "IDE" },
  { path: "/", status: 200, excludes: "launcher-demo.js" },
  { path: "/", status: 200, includes: 'href="/install/">Install' },
  { path: "/", status: 200, includes: 'href="/animations/"' },
  { path: "/", status: 200, excludes: "animation-gallery.js" },
  { path: "/animations/", status: 200, includes: "Room for motion." },
  { path: "/animations/", status: 200, includes: 'src="/assets/animation-gallery.js"' },
  { path: "/animations/", status: 200, includes: 'href="https://x.com/hisadan/status/1937852456584814776"' },
  { path: "/animations/", status: 200, includes: 'href="https://21st.dev/@efferd/components/dotted-surface"' },
  { path: "/animations/", status: 200, includes: 'href="https://discourse.threejs.org/t/twisted-torus-parametric/56492"' },
  { path: "/assets/animation-gallery.js", status: 200 },
  { path: "/assets/animation-gallery.css", status: 200 },
  { path: "/manual/install/", status: 200, includes: 'id="launcher-demo"' },
  { path: "/manual/install/", status: 200, includes: 'src="/assets/launcher-demo.js"' },
  { path: "/manual/connect/", status: 200, includes: 'src="/manual/demo/devserver/"' },
  { path: "/manual/demo/devserver/", status: 200, includes: 'data-variant="devserver"' },
  { path: "/install/", status: 200, includes: "Install Chan" },
  { path: "/install/", status: 200, before: ['id="desktop"', 'id="server"'] },
  { path: "/install/", status: 200, includes: "curl -fsSL https://chan.app/install.sh | sh" },
  { path: "/install/", status: 200, includes: 'data-release-download="desktop-linux-appimage"' },
  { path: "/install/", status: 200, includes: 'data-release-download="gateway-profile-deb-amd64"' },
  { path: "/install/", status: 200, includes: 'data-release-download="gateway-wireguard-agent-deb-amd64"' },
  { path: "/install/", status: 200, includes: `sudo add-apt-repository ${channels.launchpadPpa}` },
  { path: "/install/", status: 200, includes: `dnf copr enable ${channels.coprProject}` },
  { path: "/install/", status: 200, includes: `brew install --cask ${channels.homebrewTap}/chan-desktop` },
  { path: "/install/", status: 200, includes: `brew install ${channels.homebrewTap}/chan</b>` },
  { path: "/install/", status: 200, includes: `${channels.dockerNamespace}/chan devserver run` },
  { path: "/install/", status: 200, includes: `href="https://hub.docker.com/u/${channels.dockerNamespace}"` },
  { path: "/install/", status: 200, includes: "paru -S chan-desktop-bin</b>" },
  { path: "/install/", status: 200, includes: 'href="/manual/standalone/#default-terminal"' },
  { path: "/manual/standalone/", status: 200, includes: 'id="default-terminal"' },
  { path: "/manual/standalone/", status: 200, includes: "chan-term.desktop &gt; ~/.config/xdg-terminals.list</b>" },
  { path: "/install/", status: 200, includes: "sudo apt install chan</b>" },
  { path: "/install/", status: 200, includes: "sudo dnf install chan</b>" },
  { path: "/install/", status: 200, includes: "paru -S chan</b>" },
  { path: "/install/", status: 200, includes: 'href="/manual/standalone/#open-from-finder"' },
  { path: "/manual/standalone/", status: 200, includes: 'id="open-from-finder"' },
  { path: "/install/", status: 200, excludes: 'data-release-download="cli-macos-arm64"' },
  { path: "/install/", status: 200, excludes: 'data-release-download="cli-windows-x64"' },
  { path: "/install/", status: 200, excludes: 'data-release-download="cli-linux-x64"' },
  { path: "/install/", status: 200, excludes: 'data-release-download="desktop-linux-rpm-amd64"' },
  { path: "/install/", status: 200, excludes: 'data-release-download="cli-linux-deb-amd64"' },
  {
    path: "/install.sh",
    status: 200,
    includes: 'DEFAULT_METADATA_BASE="https://chan.app/dl/cli"',
  },
  {
    path: "/install.ps1",
    status: 200,
    includes: '$DefaultMetadataBase = "https://chan.app/dl/cli"',
  },
  { path: "/assets/home/videos/terminal-commands.mp4", status: 200 },
  { path: "/manual/tmux/", status: 200, includes: 'src="/assets/manual/videos/tmux-connect.mp4"' },
  { path: "/manual/tmux/", status: 200, includes: 'src="/assets/manual/tmux-card.webp"' },
  { path: "/manual/computers/", status: 200, includes: 'src="/assets/manual/videos/computers-carousel.mp4"' },
  { path: "/manual/computers/", status: 200, includes: 'src="/assets/manual/computers-this-machine.webp"' },
  { path: "/assets/manual/videos/tmux-connect.mp4", status: 200 },
  { path: "/assets/manual/video-posters/tmux-connect.jpg", status: 200 },
  { path: "/assets/manual/tmux-card.webp", status: 200 },
  { path: "/assets/manual/videos/computers-carousel.mp4", status: 200 },
  { path: "/assets/manual/video-posters/computers-carousel.jpg", status: 200 },
  { path: "/assets/manual/computers-this-machine.webp", status: 200 },
];

async function main() {
  await assertDistReady();
  const server = createServer(handleRequest);
  await listen(server);
  const { port } = server.address();
  try {
    for (const check of checks) {
      await runCheck(port, check);
    }
    const { sets } = JSON.parse(await fs.readFile(docsPath, "utf8"));
    for (const set of sets) await checkDocSet(port, set);
  } finally {
    await close(server);
  }
  console.log(`smoked marketing dist routes on 127.0.0.1:${port}`);
}

// Every page of a documentation set, in the reading order docs.json gives:
// the sidebar lists them all in that order under their groups, one is marked
// current, previous and next follow the order, and the content is there
// without JavaScript.
async function checkDocSet(port, set) {
  const pages = set.groups.flatMap((group) => group.pages);
  const routes = pages.map((page) => `${set.base}${page.slug ? `${page.slug}/` : ""}`);
  const withLauncher = new Set(pages.filter((page) => page.head === "launcher-demo").map((page) => routes[pages.indexOf(page)]));
  const documents = new Map();
  try {
    for (const route of routes) {
      const response = await fetch(`http://127.0.0.1:${port}${route}`);
      assert.equal(response.status, 200, route);
      const dom = new JSDOM(await response.text(), { url: `http://127.0.0.1:${port}${route}` });
      documents.set(route, dom);
      const doc = dom.window.document;
      assert.equal(doc.body.dataset.mode, "dark", `${route}: dark theme`);
      assert.equal(doc.querySelector("#theme-toggle"), null, `${route}: no theme selector`);
      assert.equal(doc.querySelector("[data-site-animation]")?.getAttribute("data-site-animation"), "waves", `${route}: settled wave background`);
      assert.equal(doc.querySelector('a[href="/product/"]'), null, `${route}: no Product navigation`);
      assert.equal(doc.querySelectorAll("h1").length, 1, `${route}: one page title`);
      const ids = [...doc.querySelectorAll("[id]")].map((el) => el.id);
      assert.equal(new Set(ids).size, ids.length, `${route}: unique anchors`);
      const nav = doc.querySelector(`nav[aria-label="${set.label} sections"]`);
      assert.ok(nav, `${route}: section navigation`);
      assert.deepEqual([...nav.querySelectorAll("li a")].map((a) => a.getAttribute("href")), routes, `${route}: section order`);
      assert.deepEqual([...nav.querySelectorAll(".manual-nav-heading")].map((el) => el.textContent), set.groups.map((group) => group.title), `${route}: section groups`);
      const active = nav.querySelectorAll('[aria-current="page"]');
      assert.equal(active.length, 1, `${route}: one active section`);
      assert.equal(active[0].getAttribute("href"), route, `${route}: correct active section`);
      const index = routes.indexOf(route);
      assert.equal(doc.querySelector('[rel="prev"]')?.getAttribute("href"), routes[index - 1], `${route}: previous section`);
      assert.equal(doc.querySelector('[rel="next"]')?.getAttribute("href"), routes[index + 1], `${route}: next section`);
      assert.ok(doc.querySelector("#manual-content .manual-block p"), `${route}: static content without JavaScript`);
      if (process.env.CHAN_SITE_PLACEHOLDERS !== "1") {
        assert.equal(doc.querySelector("[data-shot]"), null, `${route}: no capture placeholder in a published page`);
        for (const figure of doc.querySelectorAll("#manual-content figure")) {
          assert.ok(figure.querySelector("img, video, iframe, .dg-row, .launcher-demo-wrap, .tour-scene"), `${route}: a figure with nothing in it`);
        }
      }
      assert.equal(!!doc.querySelector('script[src="/assets/launcher-demo.js"]'), withLauncher.has(route), `${route}: the launcher bundle loads only where the page mounts it`);
      for (const media of doc.querySelectorAll("#manual-content img[src^='/assets/'], #manual-content video[poster^='/assets/']")) {
        assert.ok(media.getAttribute("width") && media.getAttribute("height"), `${route}: ${media.getAttribute("src") ?? media.getAttribute("poster")} has no intrinsic size`);
      }
    }
    for (const [route, dom] of documents) {
      for (const link of dom.window.document.querySelectorAll("a[href]")) {
        const target = new URL(link.href);
        if (target.origin !== dom.window.location.origin || !target.hash) continue;
        const targetDoc = documents.get(target.pathname)?.window.document;
        if (!targetDoc) continue;
        assert.ok(targetDoc.getElementById(decodeURIComponent(target.hash.slice(1))), `${route}: missing anchor ${link.getAttribute("href")}`);
      }
    }
  } finally {
    for (const dom of documents.values()) dom.window.close();
  }
}

async function assertDistReady() {
  const stat = await fs.stat(distRoot).catch(() => null);
  if (!stat?.isDirectory()) {
    throw new Error("marketing dist is missing; run npm run build first");
  }
}

async function handleRequest(req, res) {
  try {
    const file = resolveRequestPath(req.url ?? "/");
    if (!file) {
      res.writeHead(404).end("not found");
      return;
    }
    const body = await fs.readFile(file);
    res.writeHead(200, { "content-type": contentType(file) });
    res.end(body);
  } catch (err) {
    if (err?.code === "ENOENT" || err?.code === "EISDIR") {
      res.writeHead(404).end("not found");
    } else {
      res.writeHead(500).end("error");
    }
  }
}

function resolveRequestPath(rawUrl) {
  const url = new URL(rawUrl, "http://127.0.0.1");
  const decoded = decodeURIComponent(url.pathname);
  const relative = decoded.endsWith("/")
    ? path.posix.join(decoded.slice(1), "index.html")
    : decoded.slice(1);
  const candidate = path.resolve(distRoot, relative);
  if (candidate !== distRoot && !candidate.startsWith(`${distRoot}${path.sep}`)) {
    return null;
  }
  return candidate;
}

function contentType(file) {
  if (file.endsWith(".html")) return "text/html; charset=utf-8";
  if (file.endsWith(".css")) return "text/css; charset=utf-8";
  if (file.endsWith(".js")) return "text/javascript; charset=utf-8";
  if (file.endsWith(".mp4")) return "video/mp4";
  if (file.endsWith(".sh")) return "text/x-shellscript; charset=utf-8";
  if (file.endsWith(".ps1")) return "text/plain; charset=utf-8";
  if (file.endsWith(".png")) return "image/png";
  if (file.endsWith(".jpg") || file.endsWith(".jpeg")) return "image/jpeg";
  if (file.endsWith(".webp")) return "image/webp";
  if (file.endsWith(".ico")) return "image/x-icon";
  return "application/octet-stream";
}

function listen(server) {
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      server.off("error", reject);
      resolve();
    });
  });
}

function close(server) {
  return new Promise((resolve, reject) => {
    server.close((err) => (err ? reject(err) : resolve()));
  });
}

async function runCheck(port, check) {
  const url = `http://127.0.0.1:${port}${check.path}`;
  const response = await fetch(url);
  if (response.status !== check.status) {
    throw new Error(`${check.path} returned HTTP ${response.status}, expected ${check.status}`);
  }
  if (check.includes || check.excludes || check.before) {
    const body = await response.text();
    if (check.includes && !body.includes(check.includes)) {
      throw new Error(`${check.path} did not contain ${JSON.stringify(check.includes)}`);
    }
    if (check.excludes && body.includes(check.excludes)) {
      throw new Error(`${check.path} must not contain ${JSON.stringify(check.excludes)}`);
    }
    if (check.before) {
      const [first, second] = check.before;
      const firstOffset = body.indexOf(first);
      const secondOffset = body.indexOf(second);
      if (firstOffset < 0 || secondOffset < 0 || firstOffset >= secondOffset) {
        throw new Error(
          `${check.path} must contain ${JSON.stringify(first)} before ${JSON.stringify(second)}`,
        );
      }
    }
  }
}

main().catch((err) => {
  console.error(`dist smoke failed: ${err.message}`);
  process.exitCode = 1;
});
