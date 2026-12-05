package app.chan.android

import android.app.Dialog
import android.net.Uri
import android.view.ViewGroup
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.Button
import android.widget.LinearLayout

/**
 * The view a `cs tunnel` listener opens in: a plain WebView in a full-screen
 * dialog with Done. It adds no JavaScript bridge, so a tunnelled page reaches
 * none of the app's commands, and a dialog keeps the app's activity in the
 * foreground, so the tunnel stays open while it shows. It loads
 * http://127.0.0.1 only, the first page and every navigation after it, and
 * one dialog shows at a time. Runs on the UI thread.
 */
internal object TunnelView {
    private var current: Dialog? = null

    private fun onPhoneLoopback(uri: Uri): Boolean = uri.scheme == "http" && uri.host == "127.0.0.1"

    /** Returns a credential-free error, or null once the dialog shows. */
    fun show(activity: MainActivity, url: String): String? {
        if (!onPhoneLoopback(Uri.parse(url))) {
            return "A tunnel view opens http://127.0.0.1 only"
        }
        current?.dismiss()
        val dialog = Dialog(activity, android.R.style.Theme_DeviceDefault_NoActionBar_Fullscreen)
        val web = WebView(activity)
        web.settings.javaScriptEnabled = true
        web.settings.domStorageEnabled = true
        web.webViewClient = object : WebViewClient() {
            // A link or redirect off the phone's loopback does not load here.
            override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean =
                !onPhoneLoopback(request.url)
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
            if (current === dialog) current = null
        }
        current = dialog
        dialog.show()
        web.loadUrl(url)
        return null
    }
}
