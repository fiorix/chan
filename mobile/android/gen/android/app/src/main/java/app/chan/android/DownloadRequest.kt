package app.chan.android

import java.io.File

/**
 * The request the app makes for a download the main WebView hands it: the
 * address, with the WebView's user agent and its cookies for that address,
 * so the server sees what the WebView would have sent. Only http(s)
 * addresses are taken: bytes the page made (a `blob:` address) live inside
 * the WebView, where the app cannot read them. Pure, for the JVM tests.
 */
internal data class DownloadRequest(val url: String, val headers: Map<String, String>) {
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
