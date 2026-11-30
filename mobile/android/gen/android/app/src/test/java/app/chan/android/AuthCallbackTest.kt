package app.chan.android

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AuthCallbackTest {
    @Test
    fun forwardsOnlyTheRegisteredCallbackEndpoint() {
        assertTrue(AuthCallback.accepts("chan://auth/callback?code=test&state=value"))
        assertTrue(AuthCallback.accepts("chan://auth/callback"))
        for (uri in listOf(
            "https://auth/callback", "chan://evil/callback", "chan://auth:1/callback",
            "chan://user@auth/callback", "chan://auth/callback/extra", "chan:auth/callback",
            "chan://auth/%63allback", "chan://auth/callback%00", "not a URI",
        )) {
            assertFalse(uri, AuthCallback.accepts(uri))
        }
    }
}
