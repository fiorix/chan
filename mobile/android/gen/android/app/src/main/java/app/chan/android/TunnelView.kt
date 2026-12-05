package app.chan.android

import android.app.Dialog
import android.net.Uri
import android.view.ViewGroup
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.Button
import android.widget.LinearLayout

/**
 * The view a `cs tunnel` listener opens in: a plain WebView in a full-screen
 * dialog with Done. It adds no JavaScript bridge, so a tunnelled page reaches
 * none of the app's commands, and a dialog keeps the app's activity in the
 * foreground, so the tunnel stays open while it shows. It opens the phone's
 * loopback only.
 */
internal object TunnelView {
    /** Returns a credential-free error, or null once the dialog shows. */
    fun show(activity: MainActivity, url: String): String? {
        val uri = Uri.parse(url)
        if (uri.scheme != "http" || (uri.host != "127.0.0.1" && uri.host != "[::1]" && uri.host != "::1")) {
            return "A tunnel view opens the phone's loopback only"
        }
        val dialog = Dialog(activity, android.R.style.Theme_DeviceDefault_NoActionBar_Fullscreen)
        val web = WebView(activity)
        web.settings.javaScriptEnabled = true
        web.settings.domStorageEnabled = true
        web.webViewClient = WebViewClient()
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
        dialog.setOnDismissListener { web.destroy() }
        dialog.show()
        web.loadUrl(url)
        return null
    }
}
