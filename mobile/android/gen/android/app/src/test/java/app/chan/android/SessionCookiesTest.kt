package app.chan.android

import org.junit.Assert.*
import org.junit.Test

class SessionCookiesTest {
    private val cookies = SessionCookies("https://gateway.test", "gate-token", "csrf-token")

    @Test
    fun hostCookiesHaveExactScopeAndRejectHeaderInjection() {
        assertEquals(listOf(
            "__Host-devserver_gate=gate-token; Path=/; Secure; HttpOnly; SameSite=Lax",
            "__Host-devserver_csrf=csrf-token; Path=/; Secure; SameSite=Lax",
        ), cookies.headers)
        for (value in listOf("", "x; Domain=evil.test", "x\r\nInjected: yes", "x y", "x,other", "\"x\"", "x\\y", "é")) {
            assertThrows(value, IllegalArgumentException::class.java) {
                SessionCookies("https://gateway.test", value, "csrf")
            }
        }
        for (origin in listOf("http://gateway.test", "https://user@gateway.test", "https://gateway.test/path", "https://gateway.test?query", "https://gateway.test#fragment")) {
            assertThrows(origin, IllegalArgumentException::class.java) { SessionCookies(origin, "gate", "csrf") }
        }
    }

    @Test
    fun requiresExactUnambiguousReadbackOfBothValues() {
        assertTrue(cookies.retained("unrelated=x; __Host-devserver_csrf=csrf-token; __Host-devserver_gate=gate-token"))
        for (actual in listOf(null, "", "__Host-devserver_gate=gate-token", "__Host-devserver_gate=gate-token-more; __Host-devserver_csrf=csrf-token", "__Host-devserver_gate=gate-token; __Host-devserver_csrf=wrong", "__Host-devserver_gate=gate-token; __Host-devserver_gate=gate-token; __Host-devserver_csrf=csrf-token")) {
            assertFalse(actual, cookies.retained(actual))
        }
    }

    private class Store : SessionCookieStore {
        val writes = mutableListOf<String>()
        val callbacks = ArrayDeque<(Boolean) -> Unit>()
        var flushed = false
        var deferFlush = false
        var finishFlush: ((Boolean) -> Unit)? = null
        var actual: String? = "__Host-devserver_gate=gate-token; __Host-devserver_csrf=csrf-token"
        override fun set(origin: String, header: String, callback: (Boolean) -> Unit) {
            assertEquals("https://gateway.test", origin)
            writes.add(header)
            callbacks.addLast(callback)
        }
        override fun flush(callback: (Boolean) -> Unit) {
            flushed = true
            if (deferFlush) finishFlush = callback else callback(true)
        }
        override fun read(origin: String): String? {
            assertTrue("Readback must follow flush", flushed)
            return actual
        }
    }

    @Test
    fun completionWaitsForBothNativeCallbacksAndReadback() {
        val store = Store()
        val completed = mutableListOf<String?>()
        CookieWrite(cookies, store, { true }, completed::add).start()
        assertEquals(1, store.writes.size)
        assertTrue(completed.isEmpty())
        store.callbacks.removeFirst()(true)
        assertEquals(2, store.writes.size)
        assertTrue(completed.isEmpty())
        assertFalse(store.flushed)
        store.callbacks.removeFirst()(true)
        assertEquals(listOf<String?>(null), completed)
        assertTrue(store.flushed)
    }

    @Test
    fun timedOutRequestRetainsCompletionUntilItsOutstandingCallbackAndDoesNotWriteAgain() {
        val store = Store()
        val completed = mutableListOf<String?>()
        var current = true
        CookieWrite(cookies, store, { current }, completed::add).start()
        current = false
        assertTrue(completed.isEmpty())
        store.callbacks.removeFirst()(true)
        assertEquals(1, store.writes.size)
        assertEquals(1, completed.size)
        assertNotNull(completed.single())
        assertFalse(store.flushed)
    }

    @Test
    fun refusesRejectedCookiesMissingReadbackAndRevocationAtFinalConfirmation() {
        for (failure in listOf("gate", "csrf", "readback", "epoch")) {
            val store = Store()
            val completed = mutableListOf<String?>()
            CookieWrite(cookies, store, { failure != "epoch" || !store.flushed }, completed::add).start()
            store.callbacks.removeFirst()(failure != "gate")
            if (failure != "gate") {
                if (failure == "readback") store.actual = null
                store.callbacks.removeFirst()(failure != "csrf")
            }
            assertEquals(failure, 1, completed.size)
            assertNotNull(failure, completed.single())
        }
    }

    @Test
    fun duplicateNativeRejectionCompletesOnlyOnce() {
        val store = Store()
        val completed = mutableListOf<String?>()
        CookieWrite(cookies, store, { true }, completed::add).start()
        val callback = store.callbacks.removeFirst()
        callback(false)
        callback(false)
        assertEquals(1, completed.size)
        assertNotNull(completed.single())
        assertEquals(1, store.writes.size)
    }

    @Test
    fun backgroundFlushMustCompleteBeforeReadbackAndRechecksRevocation() {
        for (failure in listOf("none", "flush", "epoch")) {
            val store = Store().apply { deferFlush = true }
            val completed = mutableListOf<String?>()
            var current = true
            CookieWrite(cookies, store, { current }, completed::add).start()
            store.callbacks.removeFirst()(true)
            store.callbacks.removeFirst()(true)
            assertTrue(completed.isEmpty())
            if (failure == "epoch") current = false
            store.finishFlush!!(failure != "flush")
            store.finishFlush!!(true)
            assertEquals(1, completed.size)
            if (failure == "none") assertNull(completed.single()) else assertNotNull(completed.single())
        }
    }
}
