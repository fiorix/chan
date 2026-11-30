package app.chan.android

import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

internal object PatEnvelope {
    private const val VERSION: Byte = 1
    private const val IV_SIZE = 12
    private const val TAG_SIZE = 16

    fun seal(key: SecretKey, account: String, pat: String): String {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key)
        cipher.updateAAD(account.toByteArray(Charsets.UTF_8))
        return encode(cipher.iv, cipher.doFinal(pat.toByteArray(Charsets.UTF_8)))
    }

    fun open(key: SecretKey, account: String, encoded: String): String {
        val (iv, ciphertext) = decode(encoded)
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, iv))
        cipher.updateAAD(account.toByteArray(Charsets.UTF_8))
        return String(cipher.doFinal(ciphertext), Charsets.UTF_8)
    }

    fun encode(iv: ByteArray, ciphertext: ByteArray): String {
        require(iv.size == IV_SIZE) { "Invalid PAT nonce length" }
        require(ciphertext.size >= TAG_SIZE) { "Invalid PAT ciphertext length" }
        return Base64.getEncoder().encodeToString(byteArrayOf(VERSION) + iv + ciphertext)
    }

    fun decode(encoded: String): Pair<ByteArray, ByteArray> {
        val bytes = Base64.getDecoder().decode(encoded)
        require(bytes.size >= 1 + IV_SIZE + TAG_SIZE && bytes[0] == VERSION) {
            "Invalid PAT envelope"
        }
        return bytes.copyOfRange(1, 1 + IV_SIZE) to bytes.copyOfRange(1 + IV_SIZE, bytes.size)
    }
}
