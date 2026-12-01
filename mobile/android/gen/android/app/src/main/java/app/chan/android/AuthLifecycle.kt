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
    private var browserAway = false
    private val callbacks = ArrayDeque<String>()
    private var dismissalDelivered = false

    fun enableNative(resume: (Long) -> Unit, suspend: () -> Unit) {
        if (started) resume(requestResume()) else suspend()
    }

    fun begin(id: Long) {
        require(id > 0) { "Invalid sign-in attempt" }
        attempt = id
        browserAway = false
        callbacks.clear()
        dismissalDelivered = false
    }

    fun finish(id: Long) {
        if (attempt == id) {
            attempt = null
            callbacks.clear()
        }
    }

    fun start(): Long {
        started = true
        return requestResume()
    }

    fun resume(): Long? {
        resumed = true
        return requestResumeIfNeeded()
    }

    fun requestResumeIfNeeded(): Long? {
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
        if (!AuthCallback.accepts(raw) || callbacks.size >= 8) return false
        callbacks.addLast(raw)
        return true
    }

    fun takeCallback(): Pair<Long, String>? {
        val id = attempt ?: return null
        if (!started || !foregroundReady) return null
        return callbacks.removeFirstOrNull()?.let { id to it }
    }

    fun dismissalCandidate(): Long? = attempt?.takeIf {
        started && resumed && foregroundReady && browserAway && callbacks.isEmpty() && !dismissalDelivered
    }

    fun dismiss(id: Long): Boolean {
        if (dismissalCandidate() != id) return false
        dismissalDelivered = true
        return true
    }
}
