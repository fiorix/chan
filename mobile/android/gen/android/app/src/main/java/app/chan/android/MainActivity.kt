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

    override fun onCreate(savedInstanceState: Bundle?) {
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
                val types = WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout()
                val bars = insets.getInsets(types)
                val padding = InsetPadding(bars.left, bars.top, bars.right, bars.bottom)
                    .aboveKeyboard(insets.isVisible(WindowInsetsCompat.Type.ime()))
                view.setPadding(padding.left, padding.top, padding.right, padding.bottom)
                WindowInsetsCompat.Builder(insets).setInsets(types, Insets.NONE).setDisplayCutout(null).build()
            } else {
                view.setPadding(0, 0, 0, 0)
                insets
            }
        }
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() = ChanAndroidBridge.onBack()
        })
        if (savedInstanceState == null) receiveCallback(intent)
        refreshInsets()
    }

    override fun onWebViewCreate(webView: WebView) {
        super.onWebViewCreate(webView)
        ChanAndroidBridge.attachWebView(webView)
    }

    override fun onStart() {
        super.onStart()
        ChanAndroidBridge.onStart()
    }

    override fun onResume() {
        super.onResume()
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
        ChanAndroidBridge.detach(this)
        super.onDestroy()
    }

    companion object {
        // Select native padding only when the WebView env() probe reports zero insets.
        private const val USE_NATIVE_INSET_PADDING = false
    }
}
