package app.chan.android

internal data class InsetPadding(val left: Int, val top: Int, val right: Int, val bottom: Int) {
    fun aboveKeyboard(imeVisible: Boolean): InsetPadding =
        if (imeVisible) copy(bottom = 0) else this
}
