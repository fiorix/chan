package app.chan.android

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.io.IOException
import java.security.KeyStore
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey

object ChanKeystore {
    private const val PROVIDER = "AndroidKeyStore"
    private const val PREFERENCES = "chan.gateway.pat.v1"

    private class Storage(context: Context) : PatStorage {
        private val preferences = context.getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE)
        private fun keyStore(): KeyStore = KeyStore.getInstance(PROVIDER).apply { load(null) }

        override fun read(alias: String): String? = preferences.getString(alias, null)

        override fun write(alias: String, ciphertext: String) {
            if (!preferences.edit().putString(alias, ciphertext).commit()) {
                throw IOException("Cannot persist encrypted gateway PAT")
            }
        }

        override fun remove(alias: String) {
            if (!preferences.contains(alias)) return
            if (!preferences.edit().remove(alias).commit()) {
                throw IOException("Cannot remove encrypted gateway PAT")
            }
        }

        override fun key(alias: String): SecretKey? = keyStore().getKey(alias, null) as? SecretKey
        override fun deleteKey(alias: String) = keyStore().deleteEntry(alias)

        override fun newKey(alias: String): SecretKey = KeyGenerator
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
    }

    @JvmStatic
    @Synchronized
    fun load(context: Context, account: String): String? = PatStore(Storage(context)).load(account)

    @JvmStatic
    @Synchronized
    fun store(context: Context, account: String, pat: String) = PatStore(Storage(context)).store(account, pat)

    @JvmStatic
    @Synchronized
    fun clear(context: Context, account: String) = PatStore(Storage(context)).clear(account)
}
