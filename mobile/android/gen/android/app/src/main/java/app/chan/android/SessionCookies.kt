package app.chan.android

import java.net.URI

internal class SessionCookies(val origin: String, private val gate: String, private val csrf: String) {
    init {
        val uri = URI(origin)
        require(uri.scheme == "https" && !uri.host.isNullOrBlank() && uri.rawUserInfo == null &&
            uri.rawQuery == null && uri.rawFragment == null && (uri.port == -1 || uri.port in 1..65535) &&
            (uri.rawPath.isNullOrEmpty() || uri.rawPath == "/")) { "Session cookies require an HTTPS origin" }
        for (value in listOf(gate, csrf)) {
            require(value.isNotEmpty() && value.all {
                it.code in 0x21..0x7e && it !in "\";,\\"
            }) { "Invalid session cookie value" }
        }
    }

    val headers: List<String>
        get() = listOf(
            "__Host-devserver_gate=$gate; Path=/; Secure; HttpOnly; SameSite=Lax",
            "__Host-devserver_csrf=$csrf; Path=/; Secure; SameSite=Lax",
        )

    fun retained(actual: String?): Boolean {
        val pairs = actual.orEmpty().split(';').map { it.trim().split('=', limit = 2) }
        return listOf("__Host-devserver_gate" to gate, "__Host-devserver_csrf" to csrf).all { (name, value) ->
            val matching = pairs.filter { it.first() == name }
            matching.size == 1 && matching.single().getOrNull(1) == value
        }
    }
}

internal interface SessionCookieStore {
    fun set(origin: String, header: String, callback: (Boolean) -> Unit)
    fun flush(callback: (Boolean) -> Unit)
    fun read(origin: String): String?
}

/** The native request retains its origin writer until this chain completes. */
internal class CookieWrite(
    private val cookies: SessionCookies,
    private val store: SessionCookieStore,
    private val current: () -> Boolean,
    private val complete: (String?) -> Unit,
) {
    private var finished = false

    fun start() = next(0)

    private fun finish(error: String?) {
        if (!finished) {
            finished = true
            complete(error)
        }
    }

    private fun next(index: Int) {
        if (finished) return
        try {
            if (!current()) {
                finish("Session cookie request expired")
                return
            }
            if (index == cookies.headers.size) {
                store.flush(::confirm)
                return
            }
            store.set(cookies.origin, cookies.headers[index]) { accepted ->
                if (accepted) next(index + 1) else finish("WebView rejected a session cookie")
            }
        } catch (_: Exception) {
            // Cookie values and platform exception text can contain credentials.
            finish("Session cookie store failed")
        }
    }

    private fun confirm(flushed: Boolean) {
        if (finished) return
        try {
            val retained = flushed && cookies.retained(store.read(cookies.origin))
            finish(if (retained && current()) null else "Session cookies were not retained or the route changed")
        } catch (_: Exception) {
            finish("Session cookie store failed")
        }
    }
}
