package app.chan.android

import java.io.File
import java.nio.file.Files
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class WebViewCacheCleanupTest {
    @Test
    fun clearDeletesTheWebViewCachesAndServiceWorkersAndKeepsTheRest() {
        val cache = Files.createTempDirectory("cache").toFile()
        val data = Files.createTempDirectory("data").toFile()
        val http = File(cache, "WebView/Default/HTTP Cache").apply { mkdirs() }
        File(http, "entry").writeText("planted")
        val legacy = File(cache, "org.chromium.android_webview").apply { mkdirs() }
        val worker = File(data, "app_webview/Default/Service Worker").apply { mkdirs() }
        File(worker, "registration").writeText("planted")
        val oldWorker = File(data, "app_webview/Service Worker").apply { mkdirs() }
        val storage = File(data, "app_webview/Default/Local Storage").apply { mkdirs() }
        val other = File(cache, "other").apply { mkdirs() }
        assertTrue(WebViewCacheCleanup.clear(cache, data))
        assertFalse(File(cache, "WebView").exists())
        assertFalse(legacy.exists())
        assertFalse(worker.exists())
        assertFalse(oldWorker.exists())
        assertTrue(storage.exists())
        assertTrue(other.exists())
        assertTrue("a clear with nothing left is a success", WebViewCacheCleanup.clear(cache, data))
    }
}
