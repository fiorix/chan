// vite.config.ts
//
// Build the editor web app.
//
// Output goes to the repo-root /web/dist/, which chan-server embeds via
// rust-embed at compile time. This package lives at web/packages/workspace-app
// under the ./web npm-workspaces root, so the embed-output path is two levels
// up (../../dist); the rust-embed input path is frozen, so the source layout
// moves and the output path does not. The Rust backend serves /api/* and the
// WS at /ws; everything else is the SPA, so we set base to "./" to keep asset
// URLs relative.

import { svelte } from "@sveltejs/vite-plugin-svelte";
import { createReadStream } from "node:fs";
import { cp } from "node:fs/promises";
import { createRequire } from "node:module";
import { dirname, join, normalize, posix, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { normalizePath, type Plugin } from "vite";
import { defineConfig } from "vitest/config";

// Resolve svelte's client entry through node resolution so it works whether
// svelte is hoisted to the workspace-root node_modules or kept package-local;
// svelte's exports map does not expose ./src, so reach it via the package dir.
const require = createRequire(import.meta.url);
const svelteClient = join(dirname(require.resolve("svelte/package.json")), "src/index-client.js");
// The same for its reactive collections, whose entry without the browser
// condition is the server's plain Set and Map: tests reading one from an
// effect would see none of its changes.
const svelteReactivityClient = join(dirname(require.resolve("svelte/package.json")), "src/reactivity/index-client.js");
// xterm.js ships its TypeScript source, whose modules import each other as
// `common/...` and `vs/...`. The keyboard parity tests load its key evaluator
// and its parser from there to compare chan's ports with the originals
// (src/terminal/keyEncoding.ts, src/terminal/keyboardProtocolStream.ts).
const xtermSrc = join(dirname(require.resolve("@xterm/xterm/package.json")), "src");

// The terminal widget's entry module, whose lazily loaded chunk keeps the
// name ghostty-web (see chunkFileNames below).
const ghosttyWidgetEntry = normalize(require.resolve("@chan/ghostty-web-ng"));

// Self-host excalidraw's canvas fonts. Excalidraw fetches label fonts at
// runtime from `EXCALIDRAW_ASSET_PATH + fonts/<Family>/<file>.woff2`;
// without a local copy it falls through to the esm.sh CDN, so offline
// sessions and chan-desktop degrade silently. Copy the package's prod
// fonts verbatim into dist/static/excalidraw/fonts (chan-server serves
// web/dist/static/* through its SPA fallback, prefix-aware) and serve the
// same files from the vite dev server. Filenames must survive the copy since
// excalidraw composes them itself, so no hashing. Xiaolai (the 12.7M CJK
// family) is excluded, keeping dist growth near 0.5M; CJK boards fall back
// to the CDN.
function excalidrawFonts(): Plugin {
  const SKIP_FAMILY = "Xiaolai";
  let fontsSrc: string | null = null;
  const resolveFontsSrc = (): string => {
    if (fontsSrc === null) {
      fontsSrc = join(dirname(require.resolve("@excalidraw/excalidraw")), "fonts");
    }
    return fontsSrc;
  };
  return {
    name: "excalidraw-fonts",
    async writeBundle(options) {
      if (!options.dir) return;
      await cp(resolveFontsSrc(), join(options.dir, "static/excalidraw/fonts"), {
        recursive: true,
        filter: (src) => !src.split(sep).includes(SKIP_FAMILY),
      });
    },
    configureServer(server) {
      const marker = "/static/excalidraw/fonts/";
      server.middlewares.use((req, res, next) => {
        const url = req.url ?? "";
        const at = url.indexOf(marker);
        if (at === -1) return next();
        const rel = decodeURIComponent(url.slice(at + marker.length).split("?")[0]);
        const base = resolveFontsSrc();
        const filePath = normalize(join(base, rel));
        // Path-traversal guard: stay inside the fonts dir.
        if (filePath !== base && !filePath.startsWith(base + sep)) {
          res.statusCode = 403;
          res.end();
          return;
        }
        res.setHeader("Content-Type", "font/woff2");
        createReadStream(filePath)
          .on("error", () => next())
          .pipe(res);
      });
    },
  };
}

// Ship the SIL OFL notice beside the Source Code Pro face the terminal
// embeds. The .woff2 itself rides vite's asset pipeline (see fonts.css),
// which hashes and rewrites it; the licence has no importer to hang off,
// so copy it verbatim into dist/static/fonts the same way the excalidraw
// families land. OFL 1.1 permits bundling the face inside chan only while
// this notice travels with it, so the copy is a licence obligation, not a
// convenience.
function sourceCodeProLicense(): Plugin {
  const src = join(dirname(fileURLToPath(import.meta.url)), "src/fonts/OFL.txt");
  return {
    name: "source-code-pro-license",
    async writeBundle(options) {
      if (!options.dir) return;
      await cp(src, join(options.dir, "static/fonts/OFL.txt"));
    },
  };
}

// Serve the URL of the terminal widget's lazily loaded chunk as the default
// export of `virtual:ghostty-widget-url`. An engine may keep a failed module
// import for the page's life (WebKit does), so the terminal loader asks for
// the chunk under this URL with a query after an import of it failed
// (src/terminal/backend.ts). The build writes the chunk's file name, relative
// to the chunk that asks, once chunks are named: emitting the widget as a
// chunk of its own would make it an entry and move the modules it shares with
// the app out of the app's entry into a chunk every window loads. The dev
// server and vitest serve the module itself at its /@fs/ path.
const GHOSTTY_WIDGET_URL = "virtual:ghostty-widget-url";
// Stands in for the file name in the chunk that asks until chunks are named;
// the minifier may change the quotes around it, never its text.
const GHOSTTY_WIDGET_CHUNK = "__chan_ghostty_widget_chunk__";
function ghosttyWidgetUrl(): Plugin {
  const resolved = `\0${GHOSTTY_WIDGET_URL}`;
  let build = false;
  return {
    name: "ghostty-widget-url",
    configResolved(config) {
      build = config.command === "build";
    },
    resolveId: (id) => (id === GHOSTTY_WIDGET_URL ? resolved : undefined),
    load(id) {
      if (id !== resolved) return undefined;
      if (build) {
        return `const chunk = ${JSON.stringify(GHOSTTY_WIDGET_CHUNK)};\nexport default new URL(chunk, import.meta.url).href;`;
      }
      const path = normalizePath(ghosttyWidgetEntry);
      return `export default ${JSON.stringify(`/@fs${path.startsWith("/") ? "" : "/"}${path}`)};`;
    },
    renderChunk(code, chunk, _options, { chunks }) {
      if (!code.includes(GHOSTTY_WIDGET_CHUNK)) return null;
      const widget = Object.values(chunks).find(
        (rendered) => rendered.facadeModuleId !== null && normalize(rendered.facadeModuleId) === ghosttyWidgetEntry,
      );
      if (!widget) this.error(`the ${chunk.name} chunk asks for the terminal widget's chunk, which this build does not make`);
      return code.replaceAll(GHOSTTY_WIDGET_CHUNK, posix.relative(posix.dirname(chunk.fileName), widget.fileName));
    },
    // A stand-in left in a chunk would send the loader's retry to a file that
    // does not exist. The query renames the widget's chunk only: the chunks it
    // imports keep their URLs, so one that failed would stay failed on an
    // engine that keeps failed imports. The widget may therefore import only
    // chunks loaded with each chunk that asks for it, which are loaded by the
    // time that chunk runs its import.
    generateBundle(_options, bundle) {
      const chunks = Object.values(bundle).flatMap((item) => (item.type === "chunk" ? [item] : []));
      for (const chunk of chunks) {
        if (chunk.code.includes(GHOSTTY_WIDGET_CHUNK)) {
          this.error(`the ${chunk.name} chunk ${chunk.fileName} still holds the stand-in for the terminal widget's chunk's file name`);
        }
      }
      const widget = chunks.find((chunk) => chunk.facadeModuleId !== null && normalize(chunk.facadeModuleId) === ghosttyWidgetEntry);
      if (!widget) return;
      const byFile = new Map(chunks.map((chunk) => [chunk.fileName, chunk]));
      const loadedWith = (file: string, loaded = new Set<string>()): Set<string> => {
        if (loaded.has(file)) return loaded;
        loaded.add(file);
        for (const next of byFile.get(file)?.imports ?? []) loadedWith(next, loaded);
        return loaded;
      };
      const importers = chunks.filter((chunk) => chunk.dynamicImports.includes(widget.fileName));
      if (importers.length === 0) return;
      // A retry imports the chunk outside the preload helper, which is what
      // loads the stylesheets a chunk carries, so a retried widget would paint
      // without them.
      const css = [...(widget.viteMetadata?.importedCss ?? [])];
      if (css.length > 0) {
        this.error(
          `the terminal widget's chunk ${widget.fileName} carries ${css.join(", ")}, which the loader's retry at a new URL ` +
            "would not load (src/terminal/backend.ts)",
        );
      }
      for (const importer of importers) {
        const loaded = loadedWith(importer.fileName);
        const late = widget.imports.filter((file) => !loaded.has(file));
        if (late.length > 0) {
          this.error(
            `the terminal widget's chunk ${widget.fileName} imports ${late.join(", ")}, which the ${importer.name} chunk ` +
              `${importer.fileName} that asks for it does not load, so a failed import of it would outlast the loader's ` +
              "retry at a new URL (src/terminal/backend.ts)",
          );
        }
      }
    },
  };
}

export default defineConfig({
  base: "./",
  plugins: [svelte(), excalidrawFonts(), sourceCodeProLicense(), ghosttyWidgetUrl()],
  resolve: {
    alias: {
      "@chan/web-shared/command-deck": join(dirname(fileURLToPath(import.meta.url)), "../web-shared/src/command-deck/model.ts"),
      "@chan/web-shared/CommandDeck.svelte": join(dirname(fileURLToPath(import.meta.url)), "../web-shared/src/components/CommandDeck.svelte"),
    },
  },
  server: {
    port: 5173,
    // Allow vite to serve files from the chan repo root + the
    // docs/templates/ tree: the team orchestrator imports
    // `docs/templates/team-process/*.tpl?raw` to bundle the process
    // docs into the SPA build at compile time (vite `?raw`, no
    // chan-server endpoint). Without this `fs.allow`, vite's
    // default `fs.strict` blocks the parent-dir traversal.
    fs: {
      allow: [".", ".."],
    },
    // While iterating, proxy API + WS to a running `chan serve` /
    // `chan devserver run` backend so we get the real backend without
    // rebuilding the binary on every change.
    proxy: {
      "/api/terminal/ws": { target: "ws://127.0.0.1:8787", ws: true },
      "/api": "http://127.0.0.1:8787",
      "/ws": { target: "ws://127.0.0.1:8787", ws: true },
    },
  },
  build: {
    // Frozen rust-embed input path: repo-root web/dist, two levels up
    // from this package.
    outDir: "../../dist",
    emptyOutDir: true,
    target: "es2022",
    sourcemap: false,
    // The SPA ships as one embedded bundle served from localhost by
    // chan-server; aggressive code-splitting is a non-goal. The entry
    // chunk (the app with CodeMirror and Svelte) measures about 1.61 MB
    // and the largest chunk, Excalidraw's font subsetting code with its
    // inlined wasm, loaded with a canvas, about 1.82 MB, so the default
    // 500 kB advisory would always fire. The advisory warns only for a
    // chunk past this ceiling: the largest chunk once it grows by about
    // 30 kB, the entry chunk only after about 240 kB. It gates nothing.
    chunkSizeWarningLimit: 1850,
    rollupOptions: {
      onwarn(warning, warn) {
        // Known-cosmetic: store.svelte.ts is imported dynamically as a
        // deliberate module-eval cycle-breaker (tabs.svelte.ts), and
        // @codemirror/lang-html statically pulls lang-css/js that
        // code_languages.ts loads lazily. Neither dynamic import is
        // meant to create a chunk, so the "ineffective" advisory is
        // expected. Everything else still warns.
        if (warning.code === "INEFFECTIVE_DYNAMIC_IMPORT") return;
        warn(warning);
      },
      output: {
        // The terminal widget's lazily loaded chunk is named ghostty-web:
        // checks 211 and 223 reach the page's widget Terminal by finding
        // that name in the entry module and importing the chunk. Bundled
        // from the package's lib/index.ts, it would otherwise be named lib.
        chunkFileNames: (chunk) =>
          chunk.facadeModuleId !== null && normalize(chunk.facadeModuleId) === ghosttyWidgetEntry
            ? "assets/ghostty-web-[hash].js"
            : "assets/[name]-[hash].js",
      },
    },
  },
  test: {
    environment: "jsdom",
    // Guarantees a working localStorage / sessionStorage under every Node the
    // gate runs on, and ends each file's timers with its page; see
    // vitest.setup.ts for what jsdom does not deliver.
    setupFiles: ["./vitest.setup.ts"],
    alias: [
      { find: /^svelte$/, replacement: svelteClient },
      { find: /^svelte\/reactivity$/, replacement: svelteReactivityClient },
      { find: /^(common|vs)\/(.*)$/, replacement: `${xtermSrc}/$1/$2` },
    ],
    testTimeout: 30_000,
    hookTimeout: 30_000,
  },
});
