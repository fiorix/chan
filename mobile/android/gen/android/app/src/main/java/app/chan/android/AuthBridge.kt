package app.chan.android

/** UI-thread authentication dispatch; native recovery must finish before callbacks. */
internal class AuthBridge(
    private val nativeResume: (Long) -> Unit,
    private val nativeSuspend: () -> Unit,
    private val nativeAuthCallback: (Long, String) -> Unit,
    private val nativeAuthDismissed: (Long) -> Unit,
    private val postDelayed: (Long, () -> Unit) -> Unit,
) {
    private data class ResumeFlight(val nativeSerial: Long, var authSerial: Long)

    private val auth = AuthLifecycle()
    private var resumeFlight: ResumeFlight? = null
    var nativeEnabled = false
        private set

    fun enableNative() {
        nativeEnabled = true
        auth.enableNative(::requestNativeResume, nativeSuspend)
    }

    fun begin(id: Long) = auth.begin(id)

    fun finish(id: Long) = auth.finish(id)

    fun onStart() {
        val serial = auth.start()
        if (nativeEnabled) requestNativeResume(serial)
    }

    fun onResume() {
        auth.resume()?.let { if (nativeEnabled) requestNativeResume(it) }
        deliverAuth()
    }

    fun onPause() = auth.pause()

    fun onStop() {
        auth.stop()
        // A stop advances Rust's fabric epoch; its old completion cannot
        // release the next start, even if it arrives after that start.
        resumeFlight = null
        if (nativeEnabled) nativeSuspend()
    }

    fun queueCallback(value: String) {
        if (!auth.receive(value) || !nativeEnabled) return
        // onNewIntent can follow onStart before its recovery completes, or
        // arrive after readiness. Keep the existing barrier in either case.
        auth.requestResumeIfNeeded()?.let(::requestNativeResume)
        deliverAuth()
    }

    fun completeForegroundResume(serial: Long, completedCurrent: Boolean) {
        val flight = resumeFlight ?: return
        if (serial != flight.nativeSerial) return
        resumeFlight = null
        if (auth.completeResume(flight.authSerial, completedCurrent)) deliverAuth()
    }

    private fun requestNativeResume(serial: Long) {
        val flight = resumeFlight
        if (flight != null) {
            // A pause without a stop invalidates Java readiness but leaves
            // Rust's epoch intact. Share its pending recovery, not its ticket.
            flight.authSerial = serial
        } else {
            resumeFlight = ResumeFlight(serial, serial)
            nativeResume(serial)
        }
    }

    private fun deliverAuth() {
        if (!nativeEnabled) return
        while (true) {
            val (id, raw) = auth.takeCallback() ?: break
            nativeAuthCallback(id, raw)
        }
        auth.dismissalCandidate()?.let { id ->
            postDelayed(250) {
                if (auth.dismiss(id)) nativeAuthDismissed(id)
            }
        }
    }
}
