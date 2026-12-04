<script lang="ts">
  // The launcher's only screen on an engine older than Chan's floor (see
  // state/engineFloor.ts): what the engine is, what Chan needs and what to
  // update. Plain CSS throughout, since it has to draw on that old engine.
  import {
    CHROMIUM_FLOOR,
    IOS_FLOOR,
    MACOS_FLOOR,
    type EngineReading,
    type EngineUpdate,
  } from "../state/engineFloor";

  let { engine }: { engine: EngineReading } = $props();

  const WORDS: Record<EngineUpdate, { newer: string; needs: string; has: string; update: string }> = {
    "android-webview": {
      newer: "WebView",
      needs: `Android System WebView ${CHROMIUM_FLOOR} or later`,
      has: "This device's WebView is",
      update:
        "Update Android System WebView from Google Play (on Android 9, update Chrome), then open Chan again. Some devices cannot update their WebView, and Chan does not run on them.",
    },
    ios: {
      newer: "iOS",
      needs: `iOS ${IOS_FLOOR} or later`,
      has: "This device runs",
      update: "Update iOS in Settings, General, Software Update, then open Chan again.",
    },
    macos: {
      newer: "macOS",
      needs: `macOS ${MACOS_FLOOR} or later`,
      has: "This Mac runs",
      update: "Update macOS in System Settings, General, Software Update, then open Chan again.",
    },
    webkitgtk: {
      newer: "WebKitGTK",
      needs: "a newer WebKitGTK, the system WebView it runs in",
      has: "This system's WebView is",
      update: "Update this system's WebKitGTK packages, then open Chan again.",
    },
    webview2: {
      newer: "WebView",
      needs: `the Microsoft Edge WebView2 Runtime ${CHROMIUM_FLOOR} or later`,
      has: "This app's WebView is",
      update: "Update the WebView2 Runtime through Windows Update, then open Chan again.",
    },
    browser: {
      newer: "browser",
      needs: `Chrome or Edge ${CHROMIUM_FLOOR}, Safari ${IOS_FLOOR}, Firefox 124 or later`,
      has: "This browser is",
      update: "Update this browser, then open Chan again.",
    },
  };

  const words = $derived(WORDS[engine.update]);
  // One string, so the space between the sentences survives Svelte's
  // whitespace handling.
  const needsLine = $derived(
    engine.version === null
      ? `Chan needs ${words.needs}.`
      : `Chan needs ${words.needs}. ${words.has} ${engine.version}.`,
  );
</script>

<main class="unsupported-engine" data-unsupported-engine>
  <h1>Chan needs a newer {words.newer}</h1>
  <p>{needsLine}</p>
  <p>{words.update}</p>
</main>

<style>
  .unsupported-engine {
    box-sizing: border-box;
    max-width: 32rem;
    margin: 0 auto;
    padding: 3rem 1.5rem;
    color: var(--text);
    line-height: 1.45;
  }
  h1 {
    margin: 0 0 1rem;
    font-size: 1.25rem;
    font-weight: 600;
  }
  p {
    margin: 0 0 0.75rem;
    font-size: 0.95rem;
    color: var(--text-secondary);
  }
</style>
