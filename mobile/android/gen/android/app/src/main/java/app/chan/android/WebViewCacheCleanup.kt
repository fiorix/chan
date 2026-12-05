package app.chan.android

import android.content.Context
import java.io.File

/**
 * The one-time clean-up of the WebView's cached state, run before any
 * WebView exists in the process. Builds before v0.137.0 let the WebView
 * cache the launcher's assets for a year on a loopback port the app reuses,
 * and a process that once held that port could have planted cache entries
 * or a service worker. Those are deleted once; the marker is written only
 * after the deletion succeeds, so a failure retries at the next start.
 * Local storage and cookies stay.
 */
internal object WebViewCacheCleanup {
    private const val PREFS = "chan-webview-cache"
    private const val CLEARED = "cleared"

    fun runOnce(context: Context) {
        val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        if (prefs.getBoolean(CLEARED, false)) return
        if (clear(context.cacheDir, context.dataDir)) prefs.edit().putBoolean(CLEARED, true).apply()
    }

    /**
     * The WebView's HTTP caches under [cacheDir] and its service workers under
     * [dataDir], in the current layout and the one before profiles.
     */
    fun targets(cacheDir: File, dataDir: File): List<File> = listOf(
        File(cacheDir, "WebView"),
        File(cacheDir, "org.chromium.android_webview"),
        File(dataDir, "app_webview/Default/Service Worker"),
        File(dataDir, "app_webview/Service Worker"),
    )

    /** Deletes every one of [targets], even after one fails; true when none of them remains. */
    fun clear(cacheDir: File, dataDir: File): Boolean =
        targets(cacheDir, dataDir).map { !it.exists() || it.deleteRecursively() }.all { it }
}
