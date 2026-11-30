package app.chan.android

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Bundle

class AuthCallbackActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val callback = intent.dataString
        if (intent.action == Intent.ACTION_VIEW && callback != null && AuthCallback.accepts(callback)) {
            // The main activity resumes the tunnel before Rust redeems the callback.
            startActivity(Intent(this, MainActivity::class.java).apply {
                action = Intent.ACTION_VIEW
                data = Uri.parse(callback)
                flags = Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP
            })
        }
        finish()
    }
}
