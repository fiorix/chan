# The Portal's older Android WebView cannot run workspace pages

Status: accepted as not in v0.137.0 by the owner on 2026-12-02 (question 11, "taking yur recommendations for the open items": "Not in v0.137"); not started.

## What exists

On the owner's Meta Portal, Android's system WebView is Chromium 102. Workspace pages use browser features newer than that, so the phone app on that device cannot run them. Newer Android WebViews run them.

## To decide

Whether Chan supports a WebView this old (the features to polyfill or avoid, and the cost), or states a minimum WebView version and shows a clear message on older ones.

Next: read (which features fail on Chromium 102).
