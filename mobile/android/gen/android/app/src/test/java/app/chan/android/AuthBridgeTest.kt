package app.chan.android

import org.junit.Assert.*
import org.junit.Test

class AuthBridgeTest {
    private val callback = "chan://auth/callback?code=opaque&state=current"
    private val stale = "chan://auth/callback?code=old&state=stale"

    @Test
    fun stoppedActivityCallbackUsesTheStartResumeAndRedeemsOnce() {
        val driver = Driver(callback)
        driver.openBrowser()
        driver.bridge.onStart()
        driver.bridge.queueCallback(callback) // MainActivity.onNewIntent
        driver.bridge.onResume()
        assertTrue(driver.redeemed.isEmpty())
        driver.completeResumes()
        assertEquals(listOf(1L), driver.redeemed)
        assertEquals(listOf(1L to callback), driver.delivered)
        assertEquals(1, driver.resumeCalls.size)
        driver.bridge.queueCallback(callback)
        driver.runTimers()
        assertEquals(listOf(1L), driver.redeemed)
        assertTrue(driver.dismissed.isEmpty())
    }

    @Test
    fun readyForegroundCallbackDoesNotStartAnotherResume() {
        val driver = Driver(callback)
        driver.ready()
        driver.begin(1)
        driver.bridge.queueCallback(callback)
        assertEquals(listOf(1L), driver.redeemed)
        assertTrue(driver.resumeCalls.isEmpty())
    }

    @Test
    fun staleCallbackThenCurrentCallbackKeepFifoWithoutInvalidatingResume() {
        val driver = Driver(callback)
        driver.openBrowser()
        driver.bridge.onStart()
        driver.bridge.queueCallback(stale)
        driver.bridge.queueCallback(callback)
        driver.bridge.onResume()
        driver.completeResumes()
        assertEquals(listOf(1L to stale, 1L to callback), driver.delivered)
        assertEquals(listOf(1L), driver.redeemed)
        assertEquals(1, driver.resumeCalls.size)
        driver.runTimers()
        assertTrue(driver.dismissed.isEmpty())
    }

    @Test
    fun dismissalWaitsForRecoveryAndGraceAndRunsOnce() {
        val driver = Driver(callback)
        driver.openBrowser()
        driver.bridge.onStart()
        driver.bridge.onResume()
        driver.runTimers()
        assertTrue(driver.dismissed.isEmpty())
        driver.completeResumes()
        assertTrue(driver.dismissed.isEmpty())
        assertEquals(listOf(250L), driver.timerDelays)
        driver.bridge.onResume()
        driver.runTimers()
        assertEquals(listOf(1L), driver.dismissed)
        assertTrue(driver.redeemed.isEmpty())
    }

    @Test
    fun dismissalStartsAtOnResumeWhenRecoveryAlreadyCompleted() {
        val driver = Driver(callback)
        driver.openBrowser()
        driver.bridge.onStart()
        driver.completeResumes()
        assertTrue(driver.timerDelays.isEmpty())
        assertTrue(driver.dismissed.isEmpty())
        driver.bridge.onResume()
        assertEquals(listOf(250L), driver.timerDelays)
        driver.runTimers()
        assertEquals(listOf(1L), driver.dismissed)
        assertTrue(driver.redeemed.isEmpty())
    }

    @Test
    fun stopSuspendsNativeTransportAndInvalidatesItsRecoveryTicket() {
        val driver = Driver(callback)
        driver.openBrowser()
        driver.bridge.onStart()
        driver.bridge.queueCallback(callback)
        val suspendsBeforeStop = driver.suspendCalls
        driver.bridge.onPause()
        driver.bridge.onStop()
        assertEquals(suspendsBeforeStop + 1, driver.suspendCalls)
        driver.completeNextResume()
        assertFalse(driver.completedResumes.last().second)
        assertTrue(driver.delivered.isEmpty())
        assertTrue(driver.redeemed.isEmpty())
    }

    @Test
    fun callbackAfterPauseWithoutStopRequestsOneRecoveryBeforeOnResume() {
        val driver = Driver(callback)
        driver.ready()
        driver.begin(1)
        driver.bridge.onPause()
        driver.bridge.queueCallback(callback)
        driver.bridge.onResume()
        assertEquals(1, driver.resumeCalls.size)
        driver.completeResumes()
        assertEquals(listOf(1L), driver.redeemed)
        driver.runTimers()
        assertTrue(driver.dismissed.isEmpty())
    }

    @Test
    fun pauseDuringStartRecoveryReusesThePendingNativeTicket() {
        val driver = Driver(callback)
        driver.openBrowser()
        driver.bridge.onStart()
        driver.bridge.onPause()
        driver.bridge.onResume()
        driver.bridge.queueCallback(callback)
        driver.completeResumes()
        assertEquals(listOf(1L), driver.redeemed)
        assertEquals(1, driver.resumeCalls.size)
    }

    @Test
    fun stoppedGenerationCannotDeliverCallbackBeforeTheNextStartCompletes() {
        val driver = Driver(callback)
        driver.openBrowser()
        driver.bridge.onStart()
        driver.bridge.onPause()
        driver.bridge.onStop()
        driver.bridge.queueCallback(callback)
        driver.bridge.onStart()
        driver.bridge.onResume()
        driver.completeNextResume()
        assertTrue(driver.delivered.isEmpty())
        driver.completeResumes()
        assertEquals(listOf(1L), driver.redeemed)
    }

    @Test
    fun nativeEnableReleasesTheCallbackQueuedDuringColdStart() {
        val driver = Driver(callback)
        driver.begin(1)
        driver.bridge.onStart()
        driver.bridge.queueCallback(callback)
        driver.bridge.onResume()
        assertTrue(driver.resumeCalls.isEmpty())
        driver.bridge.enableNative()
        driver.completeResumes()
        assertEquals(1, driver.resumeCalls.size)
        assertEquals(listOf(1L), driver.redeemed)
    }

    /** JNI and UI-scheduler seam; all event dispatch runs in the production AuthBridge. */
    private class Driver(private val expectedCallback: String) {
        private var epoch = 0L
        private var pendingAuth: Long? = null
        private val resumes = ArrayDeque<Pair<Long, Long>>()
        private val timers = ArrayDeque<() -> Unit>()
        val timerDelays = mutableListOf<Long>()
        val resumeCalls = mutableListOf<Long>()
        val completedResumes = mutableListOf<Pair<Long, Boolean>>()
        var suspendCalls = 0
            private set
        val delivered = mutableListOf<Pair<Long, String>>()
        val redeemed = mutableListOf<Long>()
        val dismissed = mutableListOf<Long>()
        val bridge = AuthBridge(
            nativeResume = { serial ->
                resumeCalls.add(serial)
                resumes.addLast(serial to epoch)
            },
            nativeSuspend = {
                suspendCalls++
                epoch = (epoch + 2) or 1
            },
            nativeAuthCallback = ::receiveNativeCallback,
            nativeAuthDismissed = { dismissed.add(it) },
            postDelayed = { delay, callback ->
                timerDelays.add(delay)
                timers.addLast(callback)
            },
        )

        fun ready() {
            bridge.enableNative()
            bridge.onStart()
            bridge.onResume()
            completeResumes()
            resumeCalls.clear()
        }

        fun begin(id: Long) {
            pendingAuth = id
            bridge.begin(id)
        }

        fun openBrowser() {
            ready()
            begin(1)
            bridge.onPause()
            bridge.onStop()
        }

        fun completeResumes() {
            while (resumes.isNotEmpty()) completeNextResume()
        }

        fun completeNextResume() {
            val (serial, ticket) = resumes.removeFirst()
            // A second completion with the same odd ticket is superseded
            // after the first clears its low bit, as in the Rust fabric.
            val completedCurrent = ticket == epoch
            if (completedCurrent) epoch = ticket and -2L
            completedResumes.add(serial to completedCurrent)
            bridge.completeForegroundResume(serial, completedCurrent)
        }

        private fun receiveNativeCallback(id: Long, raw: String) {
            delivered.add(id to raw)
            // The native recipient owns OAuth-state classification and takes
            // its pending slot once; stale callbacks leave that slot intact.
            if (pendingAuth == id && raw == expectedCallback) {
                pendingAuth = null
                redeemed.add(id)
                bridge.finish(id)
            }
        }

        fun runTimers() {
            while (timers.isNotEmpty()) timers.removeFirst()()
        }
    }
}
