package app.chan.android

import org.junit.Assert.*
import org.junit.Test

class AuthLifecycleTest {
    private val callback = "chan://auth/callback?code=opaque&state=first"

    @Test
    fun callbackWaitsForCompletedCurrentResumeIncludingAlreadyStartedIntent() {
        val auth = AuthLifecycle()
        val initial = auth.start()
        auth.resume()
        assertTrue(auth.completeResume(initial, true))
        auth.begin(1)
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
        auth.begin(1)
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
        auth.begin(1)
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
        auth.begin(2)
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
    fun callbackFifoPreservesOrderAndLeavesClassificationToPendingAuth() {
        val auth = returnedFromBrowser()
        val stale = "chan://auth/callback?state=stale"
        val malformed = "chan://auth/callback"
        assertTrue(auth.receive(stale))
        assertTrue(auth.receive(callback))
        assertTrue(auth.receive(malformed))
        assertNull(auth.dismissalCandidate())
        assertEquals(1L to stale, auth.takeCallback())
        assertEquals(1L to callback, auth.takeCallback())
        assertEquals(1L to malformed, auth.takeCallback())
        assertNull(auth.takeCallback())
        // Rust checks whether the PendingAuth slot survived these callbacks.
        assertEquals(1L, auth.dismissalCandidate())
    }

    @Test
    fun launchClearsUnsolicitedCallbacksAndQueueCapacityPreservesEarlierEntries() {
        val auth = AuthLifecycle()
        assertTrue(auth.receive("chan://auth/callback?state=unsolicited"))
        auth.begin(1)
        val serial = auth.start()
        auth.resume()
        auth.completeResume(serial, true)
        assertNull(auth.takeCallback())
        val callbacks = (0..7).map { "chan://auth/callback?state=$it" }
        callbacks.forEach { assertTrue(auth.receive(it)) }
        assertFalse(auth.receive(callback))
        callbacks.forEach { assertEquals(1L to it, auth.takeCallback()) }
        assertNull(auth.takeCallback())
        assertFalse(auth.receive("chan://evil/callback"))
    }

    @Test
    fun openingBrowserDoesNotImmediatelyScheduleDismissal() {
        val auth = AuthLifecycle()
        val resume = auth.start()
        auth.resume()
        auth.completeResume(resume, true)
        auth.begin(1)
        assertNull(auth.dismissalCandidate())
        assertThrows(IllegalArgumentException::class.java) {
            auth.begin(0)
        }
    }

    private fun returnedFromBrowser(): AuthLifecycle {
        val auth = AuthLifecycle()
        auth.start()
        auth.resume()
        auth.begin(1)
        auth.pause()
        auth.stop()
        val resume = auth.start()
        auth.resume()
        auth.completeResume(resume, true)
        return auth
    }

    @Test
    fun dismissalNeedsCurrentRecoveryAndResumedActivity() {
        val auth = returnedFromBrowser()
        val serial = auth.requestResume()
        assertNull(auth.dismissalCandidate())
        assertFalse(auth.dismiss(1))
        assertTrue(auth.completeResume(serial, true))
        assertEquals(1L, auth.dismissalCandidate())
        auth.pause()
        val whilePaused = auth.requestResume()
        assertTrue(auth.completeResume(whilePaused, true))
        assertNull(auth.dismissalCandidate())
        auth.resume()
        assertEquals(1L, auth.dismissalCandidate())
    }

    @Test
    fun newAttemptMustLeaveForBrowserBeforeDismissal() {
        val auth = returnedFromBrowser()
        auth.begin(2)
        assertNull(auth.dismissalCandidate())
        assertFalse(auth.dismiss(2))
    }

    @Test
    fun finishDropsQueuedCallbacksWithoutWaitingForAnotherAttempt() {
        val auth = returnedFromBrowser()
        assertTrue(auth.receive(callback))
        auth.finish(1)
        repeat(8) { assertTrue(auth.receive("chan://auth/callback?state=$it")) }
        assertFalse(auth.receive(callback))
        assertNull(auth.takeCallback())
    }

    @Test
    fun completedRecoveryDeliversCallbackOrDismissalEvenWhenNetworkRecoveryFailed() {
        // The Rust adapter maps Complete and RecoveryFailed to completedCurrent=true.
        val callbackAuth = returnedFromBrowser()
        val callbackSerial = callbackAuth.requestResume()
        callbackAuth.receive(callback)
        assertTrue(callbackAuth.completeResume(callbackSerial, true))
        assertEquals(1L to callback, callbackAuth.takeCallback())
        val dismissalAuth = returnedFromBrowser()
        val dismissalSerial = dismissalAuth.requestResume()
        assertNull(dismissalAuth.dismissalCandidate())
        assertTrue(dismissalAuth.completeResume(dismissalSerial, true))
        assertTrue(dismissalAuth.dismiss(1))
    }

    @Test
    fun enablingNativeWhileStoppedSuspendsAndWhileStartedRequestsFreshResume() {
        val auth = AuthLifecycle()
        var suspended = 0
        val resumes = mutableListOf<Long>()
        fun enable() = auth.enableNative(resumes::add) { suspended++ }
        enable()
        assertEquals(1, suspended)
        assertTrue(resumes.isEmpty())
        val initial = auth.start()
        enable()
        assertTrue(resumes.single() > initial)
        auth.stop()
        enable()
        assertEquals(2, suspended)
        assertEquals(1, resumes.size)
    }
}
