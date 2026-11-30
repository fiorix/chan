package app.chan.android

import java.net.URI

internal object AuthCallback {
    fun accepts(raw: String): Boolean = try {
        val uri = URI(raw)
        uri.scheme == "chan" && uri.host == "auth" && uri.rawPath == "/callback" &&
            uri.rawUserInfo == null && uri.port == -1 && !uri.isOpaque
    } catch (_: java.net.URISyntaxException) {
        false
    }

}
