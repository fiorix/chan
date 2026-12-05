package app.chan.android

import java.io.File
import java.nio.file.Files
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Test

class DownloadRequestTest {
    private val file = "https://ws.example/api/fs/notes/a.md?download=1"

    @Test
    fun anHttpAddressCarriesTheWebViewsUserAgentAndCookies() {
        val request = DownloadRequest.of(file, "Mozilla/5.0 wv", "__Host-devserver_gate=g; __Host-devserver_csrf=c")!!
        assertEquals(file, request.url)
        assertEquals(
            mapOf("User-Agent" to "Mozilla/5.0 wv", "Cookie" to "__Host-devserver_gate=g; __Host-devserver_csrf=c"),
            request.headers,
        )
        val loopback = "http://127.0.0.1:8787/api/fs/a.md?download=1"
        assertEquals(loopback, DownloadRequest.of(loopback, "ua", null)!!.url)
        assertEquals("HTTPS is a scheme too", "HTTPS://ws.example/a", DownloadRequest.of("HTTPS://ws.example/a", null, null)!!.url)
    }

    @Test
    fun aHeaderTheWebViewHasNoValueForIsLeftOut() {
        assertEquals(mapOf("User-Agent" to "ua"), DownloadRequest.of(file, "ua", null)!!.headers)
        assertEquals(mapOf("Cookie" to "a=b"), DownloadRequest.of(file, " ", "a=b")!!.headers)
    }

    @Test
    fun everyOtherAddressIsRefused() {
        for (url in listOf(
            "blob:https://ws.example/5d2c6f0e-1b7a-4c1e-9f55-0a7c5c2b9e11",
            "data:text/plain,hi",
            "file:///sdcard/x",
            "javascript:alert(1)",
            "httpx://ws.example/a",
            "ws.example/a",
        )) {
            assertNull(url, DownloadRequest.of(url, "ua", "a=b"))
        }
    }

    @Test
    fun aNameStaysOneFileInItsDirectory() {
        assertEquals("a.md", DownloadRequest.safeName("a.md"))
        assertEquals(".._x", DownloadRequest.safeName("../x"))
        assertEquals("a_b_c", DownloadRequest.safeName("a\\b\u0000c"))
        for (name in listOf("", " ", ".", "..")) {
            assertEquals("download", DownloadRequest.safeName(name))
        }
    }

    @Test
    fun aTakenNameIsNumbered() {
        val dir = Files.createTempDirectory("downloads").toFile()
        assertEquals(File(dir, "a.md"), DownloadRequest.freeFile(dir, "a.md"))
        File(dir, "a.md").writeText("taken")
        assertEquals(File(dir, "a (1).md"), DownloadRequest.freeFile(dir, "a.md"))
        File(dir, "a (1).md").writeText("taken")
        assertEquals(File(dir, "a (2).md"), DownloadRequest.freeFile(dir, "a.md"))
        File(dir, "notes").writeText("taken")
        assertEquals(File(dir, "notes (1)"), DownloadRequest.freeFile(dir, "notes"))
        File(dir, ".env").writeText("taken")
        assertEquals(File(dir, ".env (1)"), DownloadRequest.freeFile(dir, ".env"))
    }

    @Test
    fun theNameIsTheServersWhateverItsTypeSays() {
        // chan-server types .md as text/plain and most else as
        // application/octet-stream; the name never follows the type.
        assertEquals("a.md", DownloadRequest.fileName(file, "attachment; filename=\"a.md\""))
        assertEquals("report.pdf", DownloadRequest.fileName(file, "attachment; filename=\"report.pdf\""))
        assertEquals("Makefile", DownloadRequest.fileName(file, "attachment; filename=\"Makefile\""))
        assertEquals("backup.tar.gz", DownloadRequest.fileName(file, "attachment; filename=\"backup.tar.gz\""))
        assertEquals("notes.tar", DownloadRequest.fileName("https://ws.example/api/fs/notes?download=1", "attachment; filename=\"notes.tar\""))
    }

    @Test
    fun aDispositionIsReadAsTheServerWritesIt() {
        assertEquals("a;b.md", DownloadRequest.dispositionName("attachment; filename=\"a;b.md\""))
        assertEquals("a\"b.md", DownloadRequest.dispositionName("attachment; filename=\"a\\\"b.md\""))
        assertEquals("plain.md", DownloadRequest.dispositionName("attachment;filename=plain.md"))
        assertEquals("\u2713.md", DownloadRequest.dispositionName("attachment; filename=\"x.md\"; filename*=UTF-8''%E2%9C%93.md"))
        assertEquals("x.md", DownloadRequest.dispositionName("attachment; filename=\"x.md\"; filename*=ISO-8859-1''y.md"))
        assertNull(DownloadRequest.dispositionName("attachment"))
    }

    @Test
    fun withoutADispositionTheAddressNamesTheFile() {
        assertEquals("a.md", DownloadRequest.fileName(file, null))
        assertEquals("caf\u00e9 notes.md", DownloadRequest.fileName("https://ws.example/api/fs/caf%C3%A9%20notes.md?download=1#x", null))
        assertEquals("download", DownloadRequest.fileName("https://ws.example", ""))
        assertEquals("download", DownloadRequest.fileName("https://ws.example/api/fs/%ZZ", null))
    }

    @Test
    fun aRequestPrintsNeitherItsAddressNorItsCookie() {
        val shown = DownloadRequest.of("http://127.0.0.1:8787/a.md?t=secret", "ua", "gate=cookie")!!.toString()
        assertFalse(shown, shown.contains("secret") || shown.contains("cookie") || shown.contains("127.0.0.1"))
    }
}
