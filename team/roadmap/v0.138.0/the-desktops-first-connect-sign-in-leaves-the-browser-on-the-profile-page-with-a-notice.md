# The desktop's first-connect sign-in leaves the browser on the profile page with a notice

Status: accepted for v0.138.0 by the owner on 2026-12-08, as its built and reviewed branch came into the v0.138.0 candidate ("i want these in v0.138 as we absorb them here right now; unless there's a major blocker which i dont think is the case"); it lands with the candidate, and the gateway ships in the same v0.138.0 tag as the rest of chan. The owner kept the manual's sentence that the desktop sign-in ends on a page to close. What is not verified is at the end of this item.

## What was there

chan-desktop's first connect to a gateway opens the browser to sign in. After the person authorizes, the gateway sends the browser to the desktop's loopback listener, which takes the code and answers with a redirect to the gateway's `/profile?desktop_authorized=1` (`desktop/src-tauri/src/auth.rs:PROFILE_LANDING_PATH`), the one landing every released desktop sends and none can change. The account page loaded there showed the dashboard under a "Signed in. You can return to chan-desktop." notice. That landing was the shipped contract of [desktop authorization strands the signed-in browser on a dead-end loopback page](../done/desktop-authorize-strands-the-browser-off-origin.md), which ended the flow on the profile page, signed in, with no "close this tab" page. The phones' sign-in has no such stop: its window goes once the app takes the redirect.

## What is asked

The owner, on 2026-12-08: "once a user goes through the oauth flow and gets authenticated, today, we land on the main page of the gateway's profile page; i dont want that anymore - once users authenticate we should send them to a dead-end page: you have successfully authenticated, you can now close this window." The same day he narrowed it to the desktop's flow ("when I open my chan-desktop and connect to a gateway for the first time, it opens my browser for me to sign in via oauth; ... from there I land on the profile page with a notification ... - that page should be a dead end"), so a plain sign-in keeps landing on the dashboard.

## What is built

- Identity answers a GET or HEAD of `/profile` whose first `desktop_authorized` value is exactly `1` with a 303 to `/signed-in`, so released desktops reach the new page with no desktop change and the marker leaves the address bar. Every other `/profile` request, a marked POST included, is the account page as the router's fallback serves it (`gateway/crates/identity/src/signed_in.rs:profile`).
- `/signed-in` says "You have successfully authenticated" and "You can now close this window." and offers no script, link or form, since a script cannot close a window it did not open. It renders in the shared page shell under the pinned CSP with `no-store`, and only for a signed-in session, checked against the session index; anyone else gets a 303 to `/` to sign in, since the page claims a sign-in (`gateway/crates/identity/src/signed_in.rs:page`). `signed-in` is a reserved username.
- The account page's desktop notice is gone, with the code that read the marker (`web/packages/profile/src/App.svelte`). chan-desktop keeps sending the same URL.
- A plain web sign-in still lands on the account page at `/`, and every other landing is unchanged: a validated `return_to`, a share link opened while signed out, the desktop and mobile consent pages, the `oauth_login` denial and a blocked account's 403.
- The manual's gateway page says the browser tab then reads "You have successfully authenticated" and can be closed (`web/packages/marketing/src/pages/manual/gateway.html`).
- Identity's tests pin the page, its session check, the marker, the other methods and the reserved name (`gateway/crates/identity/tests/auth.rs:signed_in_page_is_a_plain_dead_end`, `signed_in_page_without_a_signed_in_session_goes_to_sign_in`, `signed_in_page_answers_the_desktop_profile_marker`, `signed_in_profile_route_answers_other_methods_like_the_fallback`, `signed_in_is_a_reserved_username`), and a desktop sign-in in process that follows the loopback listener's redirect to the page (`gateway/crates/identity/tests/desktop_authorize.rs:desktop_flow_ends_on_the_signed_in_page`).

## Not verified

- A real chan-desktop landing on `/signed-in` against a running gateway, with or without OpenID Connect. The in-process test stands in for the loopback listener's redirect, and the end-to-end harness drives desktop authorize to a loopback listener of its own that never sends the browser to `/profile`, so no run has reached the page from a real desktop.
