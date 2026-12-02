# A page on the phone apps cannot be refreshed

Status: accepted for v0.138.0 by the owner on 2026-12-02 ("we can add new roadmap item for mobile: support the page refresh and support `cs tunnel` in case it does not yet"); not started.

## What is asked

A person on the phone apps (Android and iOS) can refresh the page they are on, the way a browser's reload does, when a page looks stuck or stale.

## What exists today

- The disconnect cover has a Reload button (v0.137.0, D19). It goes through the native recovery first (`mobile_recover_connection`) and falls back to the page's own reload only when that recovery does not refuse; on a refusal the person stays on the cover with the reason. See `web/packages/workspace-app/src/api/desktop.ts` (`reloadWindow`).
- Outside the cover the phone apps have no address bar and no reload action. Whether a pull-to-refresh gesture or a menu item exists anywhere is read first (none was found in the workspace app's menus by a first search).
- The Android bench's `reload-cover-gateway-down` row drives a CDP page reload, not a person's action; it is a kit correction for later and says nothing about this row.

## To decide

- Where the action lives: a menu item in the workspace window, a pull-to-refresh gesture, or both, and the same on the launcher (Computers).
- What it does: the same path as the cover's Reload (native recovery first, then the page), so a refresh never strands the person on an error page, and the session survives it (the v0.137.0 reload boundary rules).
- iOS and Android alike.

Next: read (what a stuck page offers today on both phones), then design.
