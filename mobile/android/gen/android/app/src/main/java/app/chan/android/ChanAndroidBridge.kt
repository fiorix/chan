package app.chan.android

import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.webkit.CookieManager
import android.webkit.WebView
import androidx.browser.customtabs.CustomTabsClient
import androidx.browser.customtabs.CustomTabsIntent
import androidx.webkit.ProxyConfig
import androidx.webkit.ProxyController
import androidx.webkit.WebViewFeature
import java.lang.ref.WeakReference
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

object ChanAndroidBridge {
    private var activity = WeakReference<MainActivity>(null)
    private var webView = WeakReference<WebView>(null)
    private val ui = Handler(Looper.getMainLooper())
    private val auth = AuthLifecycle()
    private var nativeEnabled = false
    private val proxyExecutor = Executor { command ->
        Thread(command, "chan-proxy-confirm").apply { isDaemon = true }.start()
    }
    private val cookieExecutor = Executors.newSingleThreadExecutor { command ->
        Thread(command, "chan-cookie-flush").apply { isDaemon = true }
    }

    private fun requireMainThread() {
        check(Looper.myLooper() == Looper.getMainLooper()) { "Android UI operation off main thread" }
    }

    /** Tauri's event loop is not Android's UI looper. Never wait here for Rust. */
    @JvmStatic
    fun dispatch(id: Long) {
        check(ui.post { nativeRunUi(id) }) { "Android UI dispatcher is unavailable" }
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

    /** Enabled by the adapter only after common setup and native app-handle registration. */
    @JvmStatic
    fun enableNative() {
        requireMainThread()
        nativeEnabled = true
        auth.enableNative(::nativeResume, ::nativeSuspend)
    }

    internal fun onStart() {
        requireMainThread()
        val serial = auth.start()
        if (nativeEnabled) nativeResume(serial)
    }

    internal fun onResume() {
        requireMainThread()
        auth.resume()?.let { if (nativeEnabled) nativeResume(it) }
        deliverAuth()
    }

    internal fun onPause() {
        requireMainThread()
        auth.pause()
    }

    internal fun onStop() {
        requireMainThread()
        auth.stop()
        if (nativeEnabled) nativeSuspend()
    }

    internal fun queueCallback(value: String) {
        requireMainThread()
        if (auth.receive(value) && auth.started && nativeEnabled) {
            // onNewIntent can arrive without a new onStart while the activity is foreground.
            nativeResume(auth.requestResume())
        }
    }

    @JvmStatic
    fun completeForegroundResume(serial: Long, completedCurrent: Boolean) {
        requireMainThread()
        if (auth.completeResume(serial, completedCurrent)) deliverAuth()
    }

    private fun deliverAuth() {
        if (!nativeEnabled) return
        while (true) {
            val (id, raw) = auth.takeCallback() ?: break
            nativeAuthCallback(id, raw)
        }
        auth.dismissalCandidate()?.let { id ->
            ui.postDelayed({
                if (auth.dismiss(id)) nativeAuthDismissed(id)
            }, 250)
        }
    }

    @JvmStatic
    fun finishSignIn(id: Long) {
        requireMainThread()
        auth.finish(id)
    }

    /** Returns a credential-free error; Rust owns final settlement and attempt identity. */
    @JvmStatic
    fun launchSignIn(id: Long, authorizeUrl: String): String? {
        requireMainThread()
        auth.begin(id)
        if (!nativeEnabled) return "Android authentication is unavailable"
        val current = activity.get() ?: return "Android activity is unavailable"
        val uri = Uri.parse(authorizeUrl)
        if (uri.scheme != "https" || uri.host.isNullOrBlank() || uri.userInfo != null) {
            return "Sign-in requires an HTTPS gateway"
        }
        try {
            val provider = CustomTabsClient.getPackageName(current, null)
            if (provider != null) {
                try {
                    CustomTabsIntent.Builder().build().apply { intent.setPackage(provider) }
                        .launchUrl(current, uri)
                    return null
                } catch (_: ActivityNotFoundException) {
                    // A provider can disappear between package lookup and launch.
                }
            }
            current.startActivity(Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE))
            return null
        } catch (_: ActivityNotFoundException) {
            auth.finish(id)
            return "No browser is available for gateway sign-in"
        } catch (_: Exception) {
            auth.finish(id)
            return "Cannot open gateway sign-in in a browser"
        }
    }

    /** No direct fallback, including for localhost; ConnectProxy also forwards plain HTTP. */
    @JvmStatic
    fun installProxy(host: String, port: Int) {
        require(host == "127.0.0.1" && port in 1..65535) { "Proxy must use the IPv4 loopback listener" }
        check(WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE)) {
            "This WebView does not support the required proxy override"
        }
        val config = ProxyConfig.Builder().addProxyRule("http://$host:$port").removeImplicitRules().build()
        val confirmed = CountDownLatch(1)
        ProxyController.getInstance().setProxyOverride(config, proxyExecutor) { confirmed.countDown() }
        try {
            check(confirmed.await(5, TimeUnit.SECONDS)) { "WebView proxy confirmation timed out" }
        } catch (error: InterruptedException) {
            Thread.currentThread().interrupt()
            throw IllegalStateException("WebView proxy installation interrupted", error)
        }
    }

    /** UI dispatch only; the Rust request retains its writer through nativeCookiesComplete. */
    @JvmStatic
    fun installCookies(requestId: Long, origin: String, gate: String, csrf: String) {
        requireMainThread()
        check(nativeEnabled) { "Android cookie bridge is unavailable" }
        val cookies = SessionCookies(origin, gate, csrf)
        val manager = CookieManager.getInstance()
        val store = object : SessionCookieStore {
            override fun set(origin: String, header: String, callback: (Boolean) -> Unit) {
                manager.setCookie(origin, header) { callback(it == true) }
            }
            override fun flush(callback: (Boolean) -> Unit) {
                cookieExecutor.execute {
                    val flushed = try {
                        manager.flush()
                        true
                    } catch (_: Exception) {
                        false
                    }
                    // CookieWrite's state and native completion remain on the UI looper.
                    ui.post { callback(flushed) }
                }
            }
            override fun read(origin: String): String? = manager.getCookie(origin)
        }
        CookieWrite(cookies, store,
            current = { nativeCookieRequestCurrent(requestId) },
            complete = { error -> nativeCookiesComplete(requestId, error) },
        ).start()
    }

    @JvmStatic
    fun stopLoading() {
        requireMainThread()
        checkNotNull(webView.get()) { "Android webview is unavailable" }.stopLoading()
    }

    internal fun onBack() {
        requireMainThread()
        if (nativeEnabled && nativeBack()) activity.get()?.moveTaskToBack(true)
    }

    @JvmStatic
    fun mainWebViewReady() {
        requireMainThread()
        activity.get()?.refreshInsets()
    }

    @JvmStatic private external fun nativeRunUi(id: Long)
    @JvmStatic private external fun nativeResume(serial: Long)
    @JvmStatic private external fun nativeSuspend()
    @JvmStatic private external fun nativeAuthCallback(id: Long, raw: String)
    @JvmStatic private external fun nativeAuthDismissed(id: Long)
    @JvmStatic private external fun nativeCookieRequestCurrent(id: Long): Boolean
    @JvmStatic private external fun nativeCookiesComplete(id: Long, error: String?)
    @JvmStatic private external fun nativeBack(): Boolean
}
