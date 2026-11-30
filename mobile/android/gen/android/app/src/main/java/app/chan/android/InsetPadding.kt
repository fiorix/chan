package app.chan.android

internal data class InsetPadding(val left: Int, val top: Int, val right: Int, val bottom: Int) {
    fun aboveKeyboard(imeHeight: Int): InsetPadding = copy(bottom = maxOf(bottom, imeHeight))
}
