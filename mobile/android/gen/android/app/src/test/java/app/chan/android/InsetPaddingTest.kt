package app.chan.android

import org.junit.Assert.assertEquals
import org.junit.Test

class InsetPaddingTest {
    @Test
    fun resizedKeyboardDoesNotAddBottomNavigationPadding() {
        val bars = InsetPadding(12, 48, 16, 24)
        assertEquals(bars, bars.aboveKeyboard(false))
        assertEquals(InsetPadding(12, 48, 16, 0), bars.aboveKeyboard(true))
    }
}
