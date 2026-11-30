package app.chan.android

/** UI-thread state; Rust still validates OAuth state and the GatewayAttempt identity. */
internal class AuthLifecycle {
    var started = false
        private set
    private var resumed = false
    private var resumeSerial = 0L
    private var resumePending = false
    private var foregroundReady = false
    private var attempt: Long? = null
    private var expectedState: String? = null
    private var browserAway = false
    private var callback: String? = null
    private var callbackDelivered = false
    private var dismissalDelivered = false

    fun begin(id: Long, authorizeUrl: String) {
        require(id > 0) { "Invalid sign-in attempt" }
        val state = AuthCallback.parameter(authorizeUrl, "state")
        require(!state.isNullOrEmpty()) { "Sign-in URL has no unique state" }
        attempt = id
        expectedState = state
        browserAway = false
        callback = null
        callbackDelivered = false
        dismissalDelivered = false
    }

    fun finish(id: Long) {
        if (attempt == id) {
            attempt = null
            expectedState = null
            callback = null
        }
    }

    fun start(): Long {
        started = true
        return requestResume()
    }

    fun resume(): Long? {
        resumed = true
        return if (started && !resumePending && !foregroundReady) requestResume() else null
    }

    fun pause() {
        resumed = false
        browserAway = browserAway || attempt != null
        invalidateResume()
    }

    fun stop() {
        started = false
        resumed = false
        invalidateResume()
    }

    private fun invalidateResume() {
        resumeSerial++
        resumePending = false
        foregroundReady = false
    }

    fun requestResume(): Long {
        resumePending = true
        foregroundReady = false
        return ++resumeSerial
    }

    fun completeResume(serial: Long, completedCurrent: Boolean): Boolean {
        if (serial != resumeSerial || !started) return false
        resumePending = false
        foregroundReady = completedCurrent
        return completedCurrent
    }

    fun receive(raw: String): Boolean {
        if (attempt == null || callback != null || !AuthCallback.accepts(raw) ||
            AuthCallback.parameter(raw, "state") != expectedState) return false
        callback = raw
        return true
    }

    fun takeCallback(): Pair<Long, String>? {
        val id = attempt ?: return null
        val raw = callback ?: return null
        if (!started || !foregroundReady || callbackDelivered) return null
        callbackDelivered = true
        return id to raw
    }

    fun dismissalCandidate(): Long? = attempt?.takeIf {
        started && resumed && foregroundReady && browserAway && callback == null && !dismissalDelivered
    }

    fun dismiss(id: Long): Boolean {
        if (dismissalCandidate() != id) return false
        dismissalDelivered = true
        return true
    }
}
