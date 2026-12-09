# Android runs Tauri's init scripts twice on the loopback launcher

Status: not started; found by the Android bench in v0.137.0 (discovery-12, 2026-12-02). Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0.

## What exists

Each cold start of the Android app logs "Cannot redefine property" for `postMessage`, `metadata`, `__TAURI_PATTERN__`, `path` and `__TAURI_EVENT_PLUGIN_INTERNALS__` (445 in one run). Read from the generated Wry code: document-start scripts are registered and also run again in `onPageStarted` for pages loaded over plain HTTP that are not intercepted (the loopback launcher), without checking the feature flag. The bench injects nothing. No functional effect has been seen: the second run throws after the first has set the properties.

## To do

Stop the second run (upstream in Wry, or a guard in Chan's own init), confirm the errors are gone on the bench, and check nothing relied on the second run.

Next: read.
