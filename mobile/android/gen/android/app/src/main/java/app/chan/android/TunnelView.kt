package app.chan.android

import android.app.Dialog
import android.net.Uri
import android.view.ViewGroup
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.Button
import android.widget.LinearLayout
import java.io.ByteArrayInputStream

/**
 * The view a `cs tunnel` listener opens in: a plain WebView in a full-screen
 * dialog with Done. It adds no JavaScript bridge, so a tunnelled page reaches
 * none of the app's commands, and a dialog keeps the app's activity in the
 * foreground, so the tunnel stays open while it shows. Its pages stay on the
 * tunnel's own http://127.0.0.1:<port>: a link or redirect elsewhere does
 * not load, and a page request elsewhere that Android does not offer as a
 * navigation, such as a form's POST, is answered empty. One dialog shows at
 * a time. Runs on the UI thread.
 */
internal object TunnelView {
    private var current: Dialog? = null
    private var owner: MainActivity? = null

    private fun onTunnel(uri: Uri, port: Int): Boolean =
        uri.scheme == "http" && uri.host == "127.0.0.1" && uri.port == port

    /** Close the dialog `activity` shows, if it shows one, so its page stops. */
    fun close(activity: MainActivity) {
        val dialog = current ?: return
        if (owner !== activity) return
        current = null
        owner = null
        runCatching { dialog.dismiss() }
    }

    /** Returns a credential-free error, or null once the dialog shows. */
    fun show(activity: MainActivity, url: String): String? {
        val target = Uri.parse(url)
        if (target.scheme != "http" || target.host != "127.0.0.1" || target.port <= 0) {
            return "A tunnel view opens http://127.0.0.1 only"
        }
        val port = target.port
        // A dialog whose activity is gone cannot be dismissed; it went with it.
        current?.let { previous ->
            current = null
            owner = null
            runCatching { previous.dismiss() }
        }
        val dialog = Dialog(activity, android.R.style.Theme_DeviceDefault_NoActionBar_Fullscreen)
        val web = WebView(activity)
        web.settings.javaScriptEnabled = true
        web.settings.domStorageEnabled = true
        web.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean =
                !onTunnel(request.url, port)

            // Called off the UI thread, for every request, POST included.
            override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? =
                if (request.isForMainFrame && !onTunnel(request.url, port)) {
                    WebResourceResponse(
                        "text/plain",
                        "utf-8",
                        403,
                        "Forbidden",
                        emptyMap(),
                        ByteArrayInputStream(ByteArray(0)),
                    )
                } else {
                    null
                }
        }
        val done = Button(activity).apply {
            text = "Done"
            setOnClickListener { dialog.dismiss() }
        }
        val layout = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            addView(
                done,
                LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT),
            )
            addView(web, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        }
        dialog.setContentView(layout)
        dialog.setOnDismissListener {
            web.destroy()
            if (current === dialog) {
                current = null
                owner = null
            }
        }
        try {
            dialog.show()
        } catch (e: RuntimeException) {
            web.destroy()
            return "The tunnel view could not open"
        }
        current = dialog
        owner = activity
        web.loadUrl(url)
        return null
    }
}
