package app.chan.android

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.io.IOException
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.security.MessageDigest
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey

object ChanKeystore {
    private const val PROVIDER = "AndroidKeyStore"
    private const val PREFERENCES = "chan.gateway.pat.v1"

    private fun entry(gateway: String): String {
        require(gateway.isNotBlank()) { "Missing gateway identity" }
        val digest = MessageDigest.getInstance("SHA-256").digest(gateway.toByteArray(Charsets.UTF_8))
        return "chan.pat.v1." + digest.joinToString("") { "%02x".format(it.toInt() and 0xff) }
    }

    private fun keyStore(): KeyStore = KeyStore.getInstance(PROVIDER).apply { load(null) }

    @JvmStatic
    @Synchronized
    fun load(context: Context, gateway: String): String? {
        val alias = entry(gateway)
        val preferences = context.getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE)
        try {
            val encoded = preferences.getString(alias, null) ?: return null
            val key = keyStore().getKey(alias, null) as? SecretKey
                ?: throw GeneralSecurityException("Missing PAT key")
            return PatEnvelope.open(key, alias, encoded)
        } catch (_: GeneralSecurityException) {
            forgetUnreadable(context, gateway)
        } catch (_: IllegalArgumentException) {
            forgetUnreadable(context, gateway)
        } catch (_: ClassCastException) {
            forgetUnreadable(context, gateway)
        }
        return null
    }

    private fun forgetUnreadable(context: Context, gateway: String) {
        try {
            clear(context, gateway)
        } catch (_: GeneralSecurityException) {
            // clear removes the ciphertext before touching an unavailable keystore.
        }
    }

    @JvmStatic
    @Synchronized
    fun store(context: Context, gateway: String, pat: String) {
        require(pat.isNotEmpty()) { "Empty gateway PAT" }
        val alias = entry(gateway)
        val key = keyStore().getKey(alias, null) as? SecretKey ?: KeyGenerator
            .getInstance(KeyProperties.KEY_ALGORITHM_AES, PROVIDER).run {
                init(KeyGenParameterSpec.Builder(
                    alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
                ).setKeySize(256)
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setRandomizedEncryptionRequired(true)
                    .build())
                generateKey()
            }
        val encoded = PatEnvelope.seal(key, alias, pat)
        if (!context.getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE).edit()
                .putString(alias, encoded).commit()) {
            throw IOException("Cannot persist encrypted gateway PAT")
        }
    }

    @JvmStatic
    @Synchronized
    fun clear(context: Context, gateway: String) {
        val alias = entry(gateway)
        if (!context.getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE).edit()
                .remove(alias).commit()) {
            throw IOException("Cannot remove encrypted gateway PAT")
        }
        keyStore().deleteEntry(alias)
    }
}
