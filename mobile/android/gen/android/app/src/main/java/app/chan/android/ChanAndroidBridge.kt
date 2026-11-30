package app.chan.android

import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.os.Looper
import android.webkit.WebView
import androidx.browser.customtabs.CustomTabsClient
import androidx.browser.customtabs.CustomTabsIntent
import java.lang.ref.WeakReference

object ChanAndroidBridge {
    private var activity = WeakReference<MainActivity>(null)
    private var webView = WeakReference<WebView>(null)
    private var callback: String? = null

    private fun requireMainThread() {
        check(Looper.myLooper() == Looper.getMainLooper()) { "Android UI operation off main thread" }
    }

    internal fun attach(value: MainActivity) {
        requireMainThread()
        activity = WeakReference(value)
    }

    internal fun attachWebView(value: WebView) {
        requireMainThread()
        webView = WeakReference(value)
    }

    internal fun detach(value: MainActivity) {
        requireMainThread()
        if (activity.get() === value) {
            activity.clear()
            webView.clear()
        }
    }

    internal fun queueCallback(value: String) {
        requireMainThread()
        callback = value
    }

    /** Called on the UI thread only after the Rust foreground-resume barrier completes. */
    @JvmStatic
    fun takeAuthCallback(): String? {
        requireMainThread()
        return callback.also { callback = null }
    }

    @JvmStatic
    fun launchSignIn(authorizeUrl: String) {
        requireMainThread()
        val current = checkNotNull(activity.get()) { "Android activity is unavailable" }
        val uri = Uri.parse(authorizeUrl)
        require(uri.scheme == "https" && !uri.host.isNullOrBlank() && uri.userInfo == null) {
            "Sign-in requires an HTTPS gateway"
        }
        val provider = CustomTabsClient.getPackageName(current, null)
        if (provider != null) {
            try {
                CustomTabsIntent.Builder().build().apply { intent.setPackage(provider) }
                    .launchUrl(current, uri)
                return
            } catch (_: ActivityNotFoundException) {
                // A provider can disappear between package lookup and launch.
            }
        }
        current.startActivity(Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE))
    }

    @JvmStatic
    fun stopLoading() {
        requireMainThread()
        checkNotNull(webView.get()) { "Android webview is unavailable" }.stopLoading()
    }
}
