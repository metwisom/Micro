package ru.metwisom.micro

import org.junit.Assert.*
import org.junit.Test

class MeterTest {
    private val quiet = ShortArray(AudioProtocol.FRAME_SAMPLES) { 40 }
    private val speech = ShortArray(quiet.size) { if (it % 2 == 0) 900 else -900 }

    @Test fun quietRoomLimitsAnalysisToFivePerSecondAndDoesNotTouchAudio() {
        val cadence = MeterCadence()
        val original = quiet.copyOf()
        val ticks = (0L until 1000L step 10).filter { cadence.due(quiet, it) }
        assertEquals(listOf(0L, 200L, 400L, 600L, 800L), ticks)
        assertArrayEquals(original, quiet)
    }

    @Test fun onsetWakesQuietMeterAndBriefPausesKeepItMoving() {
        val cadence = MeterCadence()
        assertTrue(cadence.due(quiet, 0))
        assertFalse(cadence.due(quiet, 80))
        assertTrue(cadence.due(speech, 90))
        assertFalse(cadence.due(speech, 110))
        for (t in 130L..450L step 40L) assertTrue(cadence.due(quiet, t))
        assertFalse(cadence.due(quiet, 490))
        assertTrue(cadence.due(quiet, 650))
        assertTrue(cadence.due(ShortArray(quiet.size) { Short.MIN_VALUE }, 700))
    }

    @Test fun singleLoudFrameAfterQuietTickIsVisibleWithoutRaisingSteadyRate() {
        val cadence = MeterCadence()
        assertTrue(cadence.due(quiet, 0))
        assertTrue(cadence.quiet)
        assertTrue(cadence.due(speech, 10))
        assertFalse(cadence.quiet)
        assertEquals(25, (20L..1010L step 10).count { cadence.due(speech, it) })
        val frame = MeterFrame(floatArrayOf(1f)).apply { sampleMs = 10L }
        assertTrue(frame.freshAt(509))
        assertFalse(frame.freshAt(510))
    }

    @Test fun sameBufferAndSubpixelNoiseNeedNoRedraw() {
        val meter = MeterLevels(2)
        val bands = MeterFrame(floatArrayOf(1f, 0f))
        assertTrue(meter.update(bands, 1))
        assertEquals(0.84f, meter.values[0], 0.0001f)
        assertFalse(meter.update(bands, 33_333_334))
        assertFalse(meter.update(MeterFrame(floatArrayOf(0.841f, 0.001f)), 66_666_667))
        assertTrue(meter.update(MeterFrame(floatArrayOf(0.88f, 0f)), 100_000_000))
        meter.reset()
        assertArrayEquals(FloatArray(2), meter.values, 0f)
        assertTrue(meter.update(bands, 200_000_000))
        assertEquals(0.84f, meter.values[0], 0.0001f)
    }

    @Test fun missedRotationAndLostCaptureCannotLeaveAStaleLevel() {
        val levels = MeterLevels(1)
        val frame = MeterFrame(floatArrayOf(1f))
        assertTrue(levels.update(frame, 1))
        frame.bands[0] = 0.1f
        frame.sampleMs = 200
        assertTrue(levels.update(frame, 200_000_001))
        assertTrue(levels.values[0] < 0.2f)
        assertTrue(levels.update(null, 220_000_000))
        assertEquals(0f, levels.values[0], 0f)
        assertFalse(levels.update(null, 240_000_000))
    }

    @Test fun decayDependsOnElapsedTimeAcrossSlowAndFastTicks() {
        val slow = MeterLevels(1)
        val fast = MeterLevels(1)
        for (meter in listOf(slow, fast)) meter.update(MeterFrame(floatArrayOf(1f)), 1)
        repeat(6) { fast.update(MeterFrame(floatArrayOf(0f)), (it + 1) * 33_333_333L + 1) }
        slow.update(MeterFrame(floatArrayOf(0f)), 200_000_001)
        assertEquals(fast.values[0], slow.values[0], 0.0001f)
    }
}
