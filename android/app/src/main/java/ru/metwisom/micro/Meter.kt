package ru.metwisom.micro

import kotlin.math.abs
import kotlin.math.pow

/** Capture thread only. Changes the cost of the meter, never the audio sent to the client. */
internal class MeterCadence {
    private var nextAnalysis = 0L
    private var fastUntil = 0L
    private var lastAnalysis = -QUIET_MS
    val quiet get() = lastAnalysis >= fastUntil

    fun due(pcm: ShortArray, nowMs: Long): Boolean {
        if (nowMs < nextAnalysis) return false
        if (audible(pcm)) fastUntil = nowMs + HOLD_MS
        // Once quiet, still inspect incoming frames so speech needn't wait for the slow tick.
        if (nowMs >= fastUntil && nowMs - lastAnalysis < QUIET_MS) return false
        lastAnalysis = nowMs
        nextAnalysis = if (quiet) nowMs else nowMs + FRAME_MS
        return true
    }

    private fun audible(pcm: ShortArray): Boolean {
        val threshold = QUIET_RMS * QUIET_RMS * pcm.size
        var energy = 0L
        for (sample in pcm) {
            energy += sample.toLong() * sample
            if (energy >= threshold) return true
        }
        return false
    }

    companion object {
        const val FRAME_MS = 33L
        private const val QUIET_MS = 200L
        private const val HOLD_MS = 400L
        private const val QUIET_RMS = 104L // approximately -50 dBFS on 16-bit PCM
    }
}

/** Filled before publishing through MicService's volatile reference. No per-frame allocations. */
internal class MeterFrame(val bands: FloatArray) {
    var sampleMs = 0L
    var quiet = false

    fun freshAt(nowMs: Long) = nowMs - sampleMs < 500L
}

/** UI thread only. Preserve the ring's response time when the spectrum updates less often. */
internal class MeterLevels(size: Int) {
    val values = FloatArray(size)
    private var previous: MeterFrame? = null
    private var sampleMs = 0L
    private var lastNs = 0L

    fun reset() {
        previous = null
        lastNs = 0L
        values.fill(0f)
    }

    fun update(frame: MeterFrame?, nowNs: Long): Boolean {
        if (frame == null) {
            if (previous == null) return false
            reset()
            return true
        }
        // A busy UI may miss a complete rotation of the capture buffers.
        if (frame === previous && frame.sampleMs == sampleMs) return false
        previous = frame
        sampleMs = frame.sampleMs
        val frames = if (lastNs == 0L) 1f else ((nowNs - lastNs) / 33_333_333f).coerceIn(0.5f, 10f)
        lastNs = nowNs
        val attack = 1f - 0.16f.pow(frames)
        val release = 1f - 0.67f.pow(frames)
        var changed = false
        for (i in values.indices) {
            val current = values[i]
            val target = frame.bands[i].coerceIn(0f, 1f)
            val next = current + (target - current) * if (target > current) attack else release
            // Ignore subpixel noise relative to the last level committed for drawing.
            if (abs(next - current) >= 0.006f || (target == 0f && current > 0f)) {
                values[i] = if (next < 0.006f) 0f else next
                changed = true
            }
        }
        return changed
    }
}
