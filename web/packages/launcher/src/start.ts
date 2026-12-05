// Mount the launcher, or, on an engine older than Chan's floor, the one
// screen that says so (state/engineFloor.ts), so nothing of the launcher
// runs where its pages cannot.

import { mount } from "svelte";
import App from "./App.svelte";
import UnsupportedEngine from "./components/UnsupportedEngine.svelte";
import { currentEngine, type EngineReading } from "./state/engineFloor";
import { applyTheme } from "./state/theme.svelte";

export function startLauncher(target: HTMLElement, engine: EngineReading = currentEngine()): Record<string, unknown> {
  if (engine.supported) return mount(App, { target });
  // App applies the theme as it mounts; the screen mounts in its place.
  applyTheme();
  return mount(UnsupportedEngine, { target, props: { engine } });
}
