package app.chan.android

import java.io.File
import java.net.URLDecoder

/**
 * The request the app makes for a download the main WebView hands it: the
 * address, with the WebView's user agent and its cookies for that address,
 * so the server sees what the WebView would have sent. Only http(s)
 * addresses are taken: bytes the page made (a `blob:` address) live inside
 * the WebView, where the app cannot read them. Pure, for the JVM tests. It
 * prints neither its address nor its headers: a loopback page's address
 * carries its bearer token, and the headers carry the session cookie.
 */
internal class DownloadRequest(val url: String, val headers: Map<String, String>) {
    override fun toString(): String = "DownloadRequest(address and headers withheld)"

    companion object {
        private const val FALLBACK_NAME = "download"

        /** The request for `url`, or null for an address the app cannot fetch. */
        fun of(url: String, userAgent: String?, cookies: String?): DownloadRequest? {
            val scheme = url.substringBefore("://", "").lowercase()
            if (scheme != "http" && scheme != "https") return null
            val headers = linkedMapOf<String, String>()
            if (!userAgent.isNullOrBlank()) headers["User-Agent"] = userAgent
            if (!cookies.isNullOrBlank()) headers["Cookie"] = cookies
            return DownloadRequest(url, headers)
        }

        /**
         * The name a download keeps: the server's `Content-Disposition` name
         * (`filename*` in UTF-8 first), else the address's last path segment,
         * then [safeName]. Never from the MIME type: Android's own guess swaps
         * an extension for the one its type table gives the server's type, so
         * `a.md` served as `text/plain` would become `a.txt`.
         */
        fun fileName(url: String, contentDisposition: String?): String {
            val fromHeader = contentDisposition?.let(::dispositionName)?.takeIf { it.isNotBlank() }
            return safeName(fromHeader ?: lastSegment(url))
        }

        /** The address's last path segment, decoded, with no query or fragment. */
        private fun lastSegment(url: String): String {
            val path = url.substringBefore('#').substringBefore('?').substringAfter("://", "")
            if (!path.contains('/')) return ""
            return decode(path.substringAfterLast('/')) ?: ""
        }

        private fun decode(text: String): String? =
            try {
                URLDecoder.decode(text.replace("+", "%2B"), "UTF-8")
            } catch (_: IllegalArgumentException) {
                null
            }

        /** The `filename*` (UTF-8 only) or `filename` parameter of a disposition. */
        fun dispositionName(header: String): String? {
            var plain: String? = null
            var extended: String? = null
            var at = header.indexOf(';')
            while (at >= 0 && at < header.length) {
                var start = at + 1
                while (start < header.length && header[start] == ' ') start++
                val equals = header.indexOf('=', start)
                if (equals < 0) break
                val key = header.substring(start, equals).trim().lowercase()
                var cursor = equals + 1
                while (cursor < header.length && header[cursor] == ' ') cursor++
                val value: String
                if (cursor < header.length && header[cursor] == '"') {
                    val out = StringBuilder()
                    cursor++
                    while (cursor < header.length && header[cursor] != '"') {
                        if (header[cursor] == '\\' && cursor + 1 < header.length) cursor++
                        out.append(header[cursor])
                        cursor++
                    }
                    value = out.toString()
                    at = header.indexOf(';', cursor)
                } else {
                    val end = header.indexOf(';', cursor).let { if (it < 0) header.length else it }
                    value = header.substring(cursor, end).trim()
                    at = end
                }
                when (key) {
                    "filename" -> plain = value
                    "filename*" -> extended = extendedValue(value)
                }
            }
            return extended ?: plain
        }

        /** RFC 5987's `UTF-8''<percent-encoded>`; any other charset is ignored. */
        private fun extendedValue(value: String): String? {
            val charset = value.substringBefore('\'', "")
            if (!charset.equals("UTF-8", ignoreCase = true)) return null
            return decode(value.substringAfter('\'').substringAfter('\''))
        }

        /**
         * `name` as one file's name: a separator or control character becomes
         * `_`, and a name that would be empty or point at a directory becomes
         * the fallback.
         */
        fun safeName(name: String): String {
            val cleaned = name.map { if (it == '/' || it == '\\' || it.isISOControl()) '_' else it }
                .joinToString("")
                .trim()
            return if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") FALLBACK_NAME else cleaned
        }

        /**
         * A file in `dir` that does not exist yet: `name` itself, else
         * `stem (n).ext` counting from 1.
         */
        fun freeFile(dir: File, name: String): File {
            val plain = File(dir, name)
            if (!plain.exists()) return plain
            val dot = name.lastIndexOf('.').takeIf { it > 0 } ?: name.length
            val stem = name.substring(0, dot)
            val extension = name.substring(dot)
            var n = 1
            while (true) {
                val candidate = File(dir, "$stem ($n)$extension")
                if (!candidate.exists()) return candidate
                n += 1
            }
        }
    }
}
