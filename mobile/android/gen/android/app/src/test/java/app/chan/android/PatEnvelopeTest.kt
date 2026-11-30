package app.chan.android

import java.util.Base64
import javax.crypto.KeyGenerator
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class PatEnvelopeTest {
    @Test
    fun roundTripsCiphertextAndNonce() {
        val iv = ByteArray(12) { it.toByte() }
        val ciphertext = ByteArray(32) { (it + 50).toByte() }
        val (decodedIv, decodedCiphertext) = PatEnvelope.decode(PatEnvelope.encode(iv, ciphertext))
        assertArrayEquals(iv, decodedIv)
        assertArrayEquals(ciphertext, decodedCiphertext)
    }

    @Test
    fun rejectsMalformedRestoredEntries() {
        for (entry in listOf("", "!base64", "AQ==", Base64.getEncoder().encodeToString(ByteArray(30)))) {
            assertThrows(IllegalArgumentException::class.java) { PatEnvelope.decode(entry) }
        }
        assertThrows(IllegalArgumentException::class.java) {
            PatEnvelope.encode(ByteArray(11), ByteArray(16))
        }
        assertThrows(IllegalArgumentException::class.java) {
            PatEnvelope.encode(ByteArray(12), ByteArray(15))
        }
    }

    @Test
    fun gcmDetectsTamperingAndGatewaySubstitution() {
        val key = KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()
        val encoded = PatEnvelope.seal(key, "gateway-one", "test-pat")
        val (iv, ciphertext) = PatEnvelope.decode(encoded)
        assertEquals("test-pat", PatEnvelope.open(key, "gateway-one", encoded))
        assertThrows(javax.crypto.AEADBadTagException::class.java) {
            PatEnvelope.open(key, "gateway-two", encoded)
        }
        ciphertext[0] = (ciphertext[0].toInt() xor 1).toByte()
        assertThrows(javax.crypto.AEADBadTagException::class.java) {
            PatEnvelope.open(key, "gateway-one", PatEnvelope.encode(iv, ciphertext))
        }
    }
}
