package app.chan.android

import org.junit.Assert.assertEquals
import org.junit.Test

class InsetPaddingTest {
    @Test
    fun nativeResizeReservesTheLargerOfKeyboardAndNavigationBar() {
        val bars = InsetPadding(12, 48, 16, 24)
        assertEquals(bars, bars.aboveKeyboard(0))
        assertEquals(bars, bars.aboveKeyboard(16))
        assertEquals(InsetPadding(12, 48, 16, 320), bars.aboveKeyboard(320))
    }
}
