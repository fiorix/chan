package app.chan.android

import android.content.Intent
import android.os.Bundle
import android.util.TypedValue
import android.view.View
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.core.graphics.Insets
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
    private lateinit var content: View
    private var webView: WebView? = null
    private val chanBack = object : OnBackPressedCallback(true) {
        override fun handleOnBackPressed() = ChanAndroidBridge.onBack()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        // Before super.onCreate, so no WebView exists yet.
        WebViewCacheCleanup.runOnce(this)
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        ChanAndroidBridge.attach(this)
        content = findViewById(android.R.id.content)
        val background = TypedValue()
        if (theme.resolveAttribute(android.R.attr.colorBackground, background, true)) {
            content.setBackgroundColor(background.data)
        }
        ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
            if (USE_NATIVE_INSET_PADDING) {
                val barsAndCutout = WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout()
                val types = barsAndCutout or WindowInsetsCompat.Type.ime()
                val bars = insets.getInsets(barsAndCutout)
                val padding = InsetPadding(bars.left, bars.top, bars.right, bars.bottom)
                    .aboveKeyboard(insets.getInsets(WindowInsetsCompat.Type.ime()).bottom)
                view.setPadding(padding.left, padding.top, padding.right, padding.bottom)
                WindowInsetsCompat.Builder(insets).setInsets(types, Insets.NONE).setDisplayCutout(null).build()
            } else {
                view.setPadding(0, 0, 0, 0)
                insets
            }
        }
        if (savedInstanceState == null) receiveCallback(intent)
        refreshInsets()
        // Consume Back during boot before the WebView and native bridge are ready.
        prioritizeChanBack()
    }

    override fun onWebViewCreate(webView: WebView) {
        super.onWebViewCreate(webView)
        ChanAndroidBridge.attachWebView(webView)
        WebDownloads.attach(this, webView)
        this.webView = webView
        focusWebView(webView)
        prioritizeChanBack()
    }

    private fun focusWebView(webView: WebView) {
        // DOM focus on the terminal's hidden input also needs an Android input target.
        webView.isFocusableInTouchMode = true
        webView.requestFocus()
    }

    private fun prioritizeChanBack() {
        // AppPlugin registers Tauri's history Back callback after onCreate.
        // Register last, also after lifecycle restart, to keep Back in chan's navigation path.
        chanBack.remove()
        onBackPressedDispatcher.addCallback(this, chanBack)
    }

    override fun onStart() {
        super.onStart()
        ChanAndroidBridge.onStart()
    }

    override fun onResume() {
        super.onResume()
        webView?.let {
            focusWebView(it)
            prioritizeChanBack()
        }
        ChanAndroidBridge.onResume()
    }

    override fun onPause() {
        ChanAndroidBridge.onPause()
        super.onPause()
    }

    override fun onStop() {
        ChanAndroidBridge.onStop()
        super.onStop()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        receiveCallback(intent)
    }

    private fun receiveCallback(intent: Intent) {
        val callback = intent.dataString
        if (intent.action == Intent.ACTION_VIEW && callback != null && AuthCallback.accepts(callback)) {
            ChanAndroidBridge.queueCallback(callback)
            intent.data = null
        }
    }

    internal fun refreshInsets() {
        if (::content.isInitialized) ViewCompat.requestApplyInsets(content)
    }

    override fun onDestroy() {
        TunnelView.close(this)
        webView = null
        ChanAndroidBridge.detach(this)
        super.onDestroy()
    }

    companion object {
        // Reserve navigation-bar space that WebView safe-area values may omit.
        private const val USE_NATIVE_INSET_PADDING = true
    }
}
