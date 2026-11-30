package app.chan.android

import java.net.URI
import java.net.URLDecoder

internal object AuthCallback {
    fun accepts(raw: String): Boolean = try {
        val uri = URI(raw)
        uri.scheme == "chan" && uri.host == "auth" && uri.rawPath == "/callback" &&
            uri.rawUserInfo == null && uri.port == -1 && !uri.isOpaque
    } catch (_: java.net.URISyntaxException) {
        false
    }

    fun parameter(raw: String, name: String): String? = try {
        val values = URI(raw).rawQuery.orEmpty().split('&').map { it.split('=', limit = 2) }
            .filter { URLDecoder.decode(it.first(), "UTF-8") == name }
        values.singleOrNull()?.getOrNull(1)?.let { URLDecoder.decode(it, "UTF-8") }
    } catch (_: IllegalArgumentException) {
        null
    } catch (_: java.net.URISyntaxException) {
        null
    }
}
