package app.chan.android

import org.junit.Assert.*
import org.junit.Test

class AuthLifecycleTest {
    private val authorize = "https://gateway.test/authorize?state=first"
    private val callback = "chan://auth/callback?code=opaque&state=first"

    @Test
    fun callbackWaitsForCompletedCurrentResumeIncludingAlreadyStartedIntent() {
        val auth = AuthLifecycle()
        val initial = auth.start()
        auth.resume()
        assertTrue(auth.completeResume(initial, true))
        auth.begin(1, authorize)
        assertTrue(auth.receive(callback))
        val barrier = auth.requestResume()
        assertNull(auth.takeCallback())
        assertFalse(auth.completeResume(initial, true))
        assertNull(auth.takeCallback())
        assertFalse(auth.completeResume(barrier, false))
        assertNull(auth.takeCallback())
        val retry = auth.requestResume()
        assertTrue(auth.completeResume(retry, true))
        assertEquals(1L to callback, auth.takeCallback())
        assertNull(auth.takeCallback())
        assertNull(auth.dismissalCandidate())
    }

    @Test
    fun backgroundCallbackCannotSettleBeforeMainStartsAndResumes() {
        val auth = AuthLifecycle()
        auth.start()
        auth.resume()
        auth.begin(1, authorize)
        auth.pause()
        auth.stop()
        assertTrue(auth.receive(callback))
        assertNull(auth.takeCallback())
        val resume = auth.start()
        auth.resume()
        assertNull(auth.takeCallback())
        assertTrue(auth.completeResume(resume, true))
        assertEquals(1L to callback, auth.takeCallback())
    }

    @Test
    fun pauseInvalidatesOutstandingResumeEvenWithoutStop() {
        val auth = AuthLifecycle()
        val beforePause = auth.start()
        auth.begin(1, authorize)
        auth.pause()
        assertFalse(auth.completeResume(beforePause, true))
        val afterPause = auth.resume()!!
        assertTrue(auth.completeResume(afterPause, true))
        assertEquals(1L, auth.dismissalCandidate())
    }

    @Test
    fun dismissalGraceCannotCancelAReceivedCallbackOrSuccessorAttempt() {
        val auth = returnedFromBrowser()
        val oldTimer = auth.dismissalCandidate()!!
        assertTrue(auth.receive(callback))
        assertFalse(auth.dismiss(oldTimer))
        auth.finish(1)
        auth.begin(2, "https://gateway.test/authorize?state=second")
        assertFalse(auth.receive(callback))
        auth.pause()
        auth.stop()
        val resume = auth.start()
        auth.resume()
        assertTrue(auth.completeResume(resume, true))
        auth.finish(1)
        assertFalse(auth.dismiss(oldTimer))
        assertTrue(auth.dismiss(2))
        assertFalse(auth.dismiss(2))
    }

    @Test
    fun onlyMatchingUniqueStateCanSuppressDismissal() {
        val auth = returnedFromBrowser()
        for (raw in listOf("chan://auth/callback?state=wrong", "chan://auth/callback?state=first&state=first", "chan://evil/callback?state=first", "chan://auth/callback?state=%", "chan://auth/callback")) {
            assertFalse(raw, auth.receive(raw))
        }
        assertEquals(1L, auth.dismissalCandidate())
        assertTrue(auth.receive(callback))
        assertFalse(auth.receive("chan://auth/callback?state=first&error=cancelled"))
        assertNull(auth.dismissalCandidate())
    }

    @Test
    fun openingBrowserDoesNotImmediatelyScheduleDismissal() {
        val auth = AuthLifecycle()
        val resume = auth.start()
        auth.resume()
        auth.completeResume(resume, true)
        auth.begin(1, authorize)
        assertNull(auth.dismissalCandidate())
        assertThrows(IllegalArgumentException::class.java) {
            auth.begin(2, "https://gateway.test/authorize?state=a&state=b")
        }
    }

    private fun returnedFromBrowser(): AuthLifecycle {
        val auth = AuthLifecycle()
        auth.start()
        auth.resume()
        auth.begin(1, authorize)
        auth.pause()
        auth.stop()
        val resume = auth.start()
        auth.resume()
        auth.completeResume(resume, true)
        return auth
    }
}
