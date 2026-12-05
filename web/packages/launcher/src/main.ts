// Entry point. Mounts the Svelte 5 launcher root, or, on an engine older
// than Chan's floor, only the screen that says so (start.ts).

import { startLauncher } from "./start";
import { installUnhandledRejectionNotice } from "./state/unhandledRejection.svelte";
import "./styles.css";

installUnhandledRejectionNotice();

const target = document.getElementById("app");
if (!target) throw new Error("missing #app element");

startLauncher(target);
