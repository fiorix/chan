package app.chan.android

import java.io.IOException
import java.security.UnrecoverableKeyException
import java.security.ProviderException
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import org.junit.Assert.*
import org.junit.Test

class PatStoreTest {
    private val account = "gateway:https://gateway.test"

    private class Storage : PatStorage {
        val entries = mutableMapOf<String, String>()
        val keys = mutableMapOf<String, SecretKey>()
        val events = mutableListOf<String>()
        var brokenKey = false
        var providerUnavailable = false
        var failWrite = false
        var failRemove = false
        var generations = 0
        override fun read(alias: String) = entries[alias]
        override fun write(alias: String, ciphertext: String) {
            if (failWrite) throw IOException("disk failure")
            entries[alias] = ciphertext
        }
        override fun remove(alias: String) {
            if (failRemove) throw IOException("disk failure")
            events.add("remove")
            entries.remove(alias)
        }
        override fun key(alias: String): SecretKey? {
            if (providerUnavailable) throw ProviderException("unavailable")
            if (brokenKey) throw UnrecoverableKeyException("invalidated")
            return keys[alias]
        }
        override fun newKey(alias: String): SecretKey {
            generations++
            brokenKey = false
            return KeyGenerator.getInstance("AES").apply { init(256) }.generateKey().also { keys[alias] = it }
        }
        override fun deleteKey(alias: String) {
            events.add("deleteKey")
            keys.remove(alias)
            brokenKey = false
        }
    }

    @Test
    fun encryptedEntryUsesStableAccountAlias() {
        val storage = Storage()
        val store = PatStore(storage)
        store.store(account, "test-secret")
        val alias = storage.entries.keys.single()
        assertEquals("chan.pat.v1.42aa8cb97e14162dad52a17495d4bd09c51f17a019572dc5a7ba4adbf5518655", alias)
        assertFalse(alias.contains(account))
        assertFalse(storage.entries.getValue(alias).contains("test-secret"))
        assertEquals("test-secret", store.load(account))
        store.store("gateway:https://other.test", "other-secret")
        assertEquals(2, storage.entries.size)
        assertEquals("test-secret", store.load(account))
    }

    @Test
    fun corruptEnvelopeDeletesCiphertextBeforeKey() {
        val storage = Storage()
        val store = PatStore(storage)
        store.store(account, "test-secret")
        storage.entries[storage.entries.keys.single()] = "corrupt!"
        storage.events.clear()
        assertNull(store.load(account))
        assertTrue(storage.entries.isEmpty())
        assertTrue(storage.keys.isEmpty())
        assertEquals(listOf("remove", "deleteKey"), storage.events)
    }

    @Test
    fun missingOrUnreadableKeyDeletesRestoredCiphertext() {
        for (missing in listOf(true, false)) {
            val storage = Storage()
            val store = PatStore(storage)
            store.store(account, "test-secret")
            if (missing) storage.keys.clear() else storage.brokenKey = true
            assertNull(store.load(account))
            assertTrue(storage.entries.isEmpty())
            assertTrue(storage.keys.isEmpty())
        }
    }

    @Test
    fun newMintReplacesInvalidatedOrphanAliasWithoutReadingIt() {
        val storage = Storage()
        val store = PatStore(storage)
        store.store(account, "old-secret")
        storage.entries.clear()
        storage.brokenKey = true
        store.store(account, "new-secret")
        assertEquals(2, storage.generations)
        assertEquals("new-secret", store.load(account))
    }

    @Test
    fun loadRemovesOrphanKeyAfterFailedCiphertextWrite() {
        val storage = Storage().apply { failWrite = true }
        val store = PatStore(storage)
        assertThrows(IOException::class.java) { store.store(account, "test-secret") }
        assertEquals(1, storage.keys.size)
        assertNull(store.load(account))
        assertTrue(storage.keys.isEmpty())
    }

    @Test
    fun cleanupFailureDoesNotPretendTheCredentialWasRemoved() {
        val storage = Storage()
        val store = PatStore(storage)
        store.store(account, "test-secret")
        storage.failRemove = true
        assertThrows(IOException::class.java) { store.clear(account) }
        assertEquals(1, storage.entries.size)
        assertEquals("test-secret", store.load(account))
    }

    @Test
    fun clearRemovesOnlyTheSelectedAccountsCiphertextAndKey() {
        val storage = Storage()
        val store = PatStore(storage)
        store.store(account, "first")
        store.store("other", "second")
        storage.events.clear()
        store.clear(account)
        assertEquals(listOf("remove", "deleteKey"), storage.events)
        assertEquals(1, storage.keys.size)
        assertEquals(1, storage.entries.size)
        assertEquals("second", store.load("other"))
    }

    @Test
    fun emptyPatDoesNotReplaceTheStoredCredential() {
        val storage = Storage()
        val store = PatStore(storage)
        store.store(account, "original")
        assertThrows(IllegalArgumentException::class.java) { store.store(account, "") }
        assertEquals(1, storage.generations)
        assertEquals("original", store.load(account))
    }

    @Test
    fun providerFailureDiscardsTheUnreadableCredential() {
        val storage = Storage()
        val store = PatStore(storage)
        store.store(account, "original")
        storage.providerUnavailable = true
        assertNull(store.load(account))
        assertTrue(storage.entries.isEmpty())
        assertTrue(storage.keys.isEmpty())
    }

    @Test
    fun absentCiphertextDoesNotCommitAnEmptyRemoval() {
        val storage = Storage().apply { failRemove = true }
        assertNull(PatStore(storage).load(account))
        assertFalse(storage.events.contains("remove"))
    }
}
