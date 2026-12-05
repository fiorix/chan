package app.chan.android

import android.content.ContentValues
import android.content.Context
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import android.webkit.CookieManager
import android.webkit.WebView
import android.widget.Toast
import androidx.annotation.RequiresApi
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.URL
import java.util.concurrent.Executors

/**
 * The main WebView's own downloads: an `<a download>` the page clicks for a
 * file of the server. Android's WebView hands it to a download listener and
 * fetches nothing itself, so the app fetches it as the WebView would: through
 * the WebView's own loopback proxy, which carries a gateway's origins over
 * WireGuard (directly when the WebView has no proxy), with the WebView's user
 * agent and cookies. Android 10 and later save it in the shared Downloads
 * collection; Android 9 in the app's own Downloads directory. The name is the
 * server's (see [DownloadRequest.fileName]). A redirect is not followed: the
 * cookies the app sets by hand would go to the host it names. A toast names
 * the file and the outcome, never the address: a loopback page's carries its
 * bearer token. One download runs at a time, off the UI thread.
 */
internal object WebDownloads {
    @Volatile private var proxy: InetSocketAddress? = null
    private val ui = Handler(Looper.getMainLooper())
    private val worker = Executors.newSingleThreadExecutor { command ->
        Thread(command, "chan-download").apply { isDaemon = true }
    }

    /** The WebView's proxy, once its override is confirmed. */
    fun useProxy(host: String, port: Int) {
        proxy = InetSocketAddress(host, port)
    }

    /** Take `webView`'s downloads. Runs on the UI thread. */
    fun attach(context: Context, webView: WebView) {
        val app = context.applicationContext
        webView.setDownloadListener { url, userAgent, contentDisposition, _, _ ->
            start(app, url, userAgent, contentDisposition)
        }
    }

    private fun start(app: Context, url: String, userAgent: String?, contentDisposition: String?) {
        val request = DownloadRequest.of(url, userAgent, CookieManager.getInstance().getCookie(url))
        if (request == null) {
            toast(app, "This download cannot be saved by the app")
            return
        }
        val name = DownloadRequest.fileName(url, contentDisposition)
        val via = proxy
        toast(app, "Downloading $name")
        worker.execute {
            val message = try {
                val saved = fetch(app, request, via, name)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    "Saved $saved to Downloads"
                } else {
                    "Saved $saved in Chan's own files (Android 9 keeps app downloads there)"
                }
            } catch (error: HttpStatus) {
                "Could not download $name: the server answered ${error.status}"
            } catch (_: IOException) {
                "Could not download $name: the connection or the file failed"
            } catch (_: Exception) {
                // Anything escaping this thread would end the app.
                "Could not download $name"
            }
            ui.post { toast(app, message) }
        }
    }

    private class HttpStatus(val status: Int) : IOException()

    /** Fetch `request` and save its body under `name`; returns the saved name. */
    private fun fetch(app: Context, request: DownloadRequest, via: InetSocketAddress?, name: String): String {
        val route = via?.let { Proxy(Proxy.Type.HTTP, it) } ?: Proxy.NO_PROXY
        val connection = URL(request.url).openConnection(route) as HttpURLConnection
        try {
            connection.connectTimeout = 30_000
            connection.readTimeout = 60_000
            connection.instanceFollowRedirects = false
            for ((key, value) in request.headers) connection.setRequestProperty(key, value)
            val status = connection.responseCode
            if (status !in 200..299) throw HttpStatus(status)
            return connection.inputStream.use { body ->
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) saveShared(app, name, body) else saveOwn(app, name, body)
            }
        } finally {
            connection.disconnect()
        }
    }

    /**
     * Save into the shared Downloads collection. No MIME type is given, so the
     * system takes the type from the name and keeps its extension.
     */
    @RequiresApi(Build.VERSION_CODES.Q)
    private fun saveShared(app: Context, name: String, body: InputStream): String {
        val resolver = app.contentResolver
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, name)
            put(MediaStore.MediaColumns.IS_PENDING, 1)
        }
        val item: Uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: throw IOException("Downloads gave no new file")
        try {
            val out = resolver.openOutputStream(item) ?: throw IOException("Downloads gave no file to write")
            out.use { body.copyTo(it) }
            resolver.update(item, ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }, null, null)
        } catch (error: Throwable) {
            resolver.delete(item, null, null)
            throw error
        }
        // The system numbers a name Downloads already holds.
        return resolver.query(item, arrayOf(MediaStore.MediaColumns.DISPLAY_NAME), null, null, null)
            ?.use { row -> if (row.moveToFirst()) row.getString(0) else null }
            ?: name
    }

    /** Android 9: the app's own Downloads directory, which needs no permission. */
    private fun saveOwn(app: Context, name: String, body: InputStream): String {
        val dir = app.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
            ?: throw IOException("no Downloads directory")
        val file = DownloadRequest.freeFile(dir, name)
        try {
            file.outputStream().use { body.copyTo(it) }
        } catch (error: Throwable) {
            file.delete()
            throw error
        }
        return file.name
    }

    private fun toast(app: Context, message: String) {
        Toast.makeText(app, message, Toast.LENGTH_LONG).show()
    }
}
