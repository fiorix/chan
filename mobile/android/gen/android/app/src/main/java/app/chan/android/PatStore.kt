package app.chan.android

import java.security.GeneralSecurityException
import java.security.MessageDigest
import java.security.ProviderException
import javax.crypto.SecretKey

internal interface PatStorage {
    fun read(alias: String): String?
    fun write(alias: String, ciphertext: String)
    fun remove(alias: String)
    fun key(alias: String): SecretKey?
    fun newKey(alias: String): SecretKey
    fun deleteKey(alias: String)
}

/** Called under ChanKeystore's monitor, with platform storage or a JVM test backend. */
internal class PatStore(private val storage: PatStorage) {
    fun load(account: String): String? {
        val alias = alias(account)
        try {
            val encoded = storage.read(alias)
            if (encoded == null) {
                deleteKey(alias)
                return null
            }
            val key = storage.key(alias) ?: throw GeneralSecurityException("Missing PAT key")
            return PatEnvelope.open(key, alias, encoded)
        } catch (_: GeneralSecurityException) {
            forget(alias)
        } catch (_: IllegalArgumentException) {
            forget(alias)
        } catch (_: ClassCastException) {
            forget(alias)
        } catch (_: ProviderException) {
            forget(alias)
        }
        return null
    }

    fun store(account: String, pat: String) {
        require(pat.isNotEmpty()) { "Empty gateway PAT" }
        val alias = alias(account)
        // One PAT per account: replacing the alias avoids reusing an invalidated key.
        storage.remove(alias)
        val key = storage.newKey(alias)
        storage.write(alias, PatEnvelope.seal(key, alias, pat))
    }

    fun clear(account: String) {
        val alias = alias(account)
        storage.remove(alias)
        storage.deleteKey(alias)
    }

    private fun forget(alias: String) {
        storage.remove(alias)
        deleteKey(alias)
    }

    private fun deleteKey(alias: String) {
        try {
            storage.deleteKey(alias)
        } catch (_: GeneralSecurityException) {
            // Ciphertext is gone even if the platform keystore is unavailable.
        } catch (_: ProviderException) {
            // An unavailable provider must not revive an unreadable credential.
        }
    }

    private fun alias(account: String): String {
        require(account.isNotBlank()) { "Missing gateway identity" }
        val digest = MessageDigest.getInstance("SHA-256").digest(account.toByteArray(Charsets.UTF_8))
        return "chan.pat.v1." + digest.joinToString("") { "%02x".format(it.toInt() and 0xff) }
    }
}
