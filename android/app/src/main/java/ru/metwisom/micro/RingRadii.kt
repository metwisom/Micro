package ru.metwisom.micro

/** Leave room for the round end cap of the 3dp meter stroke. */
internal data class RingRadii(val start: Float, val end: Float) {
    companion object {
        fun measure(size: Int, buttonRadius: Float, density: Float): RingRadii {
            val start = buttonRadius + 7f * density
            val end = minOf(start + 41f * density, size / 2f - 1.5f * density)
            return RingRadii(start, end)
        }
    }
}
