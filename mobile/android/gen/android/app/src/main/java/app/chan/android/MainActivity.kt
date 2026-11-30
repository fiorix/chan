package app.chan.android

import android.content.Intent
import android.os.Bundle
import android.webkit.WebView
import androidx.activity.enableEdgeToEdge

class MainActivity : TauriActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        ChanAndroidBridge.attach(this)
        receiveCallback(intent)
    }

    override fun onWebViewCreate(webView: WebView) {
        super.onWebViewCreate(webView)
        ChanAndroidBridge.attachWebView(webView)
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

    override fun onDestroy() {
        ChanAndroidBridge.detach(this)
        super.onDestroy()
    }
}
