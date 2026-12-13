package ru.metwisom.micro

import java.io.IOException
import java.nio.file.Files
import org.junit.Assert.*
import org.junit.Test

class InputPinTest {
    @Test fun onlyAnExplicitAutoOrFreshPreferencesMayChooseAnUnpinnedMic() {
        assertEquals(InputPin.AUTO, InputPin.restore(null, null, null, null))
        assertEquals(InputPin.AUTO, InputPin.restore(-1, null, null, null))
        assertEquals(InputPin.AUTO, InputPin.restore(-1, 0, "", ""))
        for (id in listOf(null, "4", -1, 0)) {
            assertEquals(InputPin.UNAVAILABLE, InputPin.restore(id, 7, "addr", "headset"))
        }
        assertEquals(InputPin.UNAVAILABLE, InputPin.restore(4, null, null, null))
        assertNull(InputPin.UNAVAILABLE.resolve(listOf(InputPin.AUTO)))
        assertEquals(InputPin(4, 7, "addr", "headset"), InputPin.restore(4, 7, "addr", "headset"))
    }

    @Test fun recycledOrChangedPortsCannotReuseAnEarlierVerification() {
        val pin = InputPin(3, 7, "a", "headset")
        val actual = pin.resolve(listOf(pin.copy(id = 9)))!!
        assertTrue(pin.matches(actual, 9, 7, "a", "headset"))
        assertFalse(pin.matches(actual, 3, 7, "a", "headset"))
        assertFalse(pin.matches(actual, 9, 7, "b", "headset"))
        assertFalse(pin.matches(actual, 9, 15, "a", "headset"))
        assertFalse(pin.matches(actual, 9, 7, "a", "other"))
    }

    @Test fun aRouteChangeDropsTheTransitionAndBufferedPcmAndInvalidatesEncoderHistory() {
        val gate = PinnedFrames(1000)
        fun drain() {
            repeat(3) { assertFalse(gate.accept(true, true, false, 480)) }
            assertTrue(gate.accept(true, true, false, 480))
        }
        drain()
        assertEquals(0L, gate.generation)
        assertFalse(gate.accept(true, false, false, 480))
        assertEquals(1L, gate.generation)
        drain()
        assertFalse(gate.accept(false, true, false, 480))
        assertEquals(2L, gate.generation)
        drain()
        assertFalse(gate.accept(true, true, true, 480))
        assertEquals(3L, gate.generation)
        drain()
    }

    @Test fun failedOrInterruptedPreferencesWritesNeverFallBackToAutoOnRestart() {
        val dir = Files.createTempDirectory("input-pin-")
        val path = dir.resolve("input.revision")
        val pin = InputPin(4, 7, "addr", "headset")
        val storage = InputPinStorage(path) {}
        fun afterRestart(revision: Long?) = InputPinStorage(path) {}.read(revision) { InputPin.AUTO }
        try {
            assertEquals(InputPin.AUTO, afterRestart(null))
            assertEquals(pin, storage.read(null) { pin })
            assertThrows(IOException::class.java) { storage.save(1L) { false } }
            assertThrows(IOException::class.java) { afterRestart(null) }
            assertThrows(IOException::class.java) { afterRestart(1L) }
            storage.save(2L) { true }
            assertEquals(pin, storage.read(2L) { pin })
            assertThrows(IOException::class.java) { afterRestart(null) }
            assertThrows(IOException::class.java) { afterRestart(1L) }
            val failing = InputPinStorage(path) { throw IOException("directory sync failed") }
            assertThrows(IOException::class.java) { failing.save(3L) { error("must not commit") } }
            assertThrows(IOException::class.java) { afterRestart(2L) }
            storage.save(4L) { true }
            assertEquals(InputPin.AUTO, afterRestart(4L))
        } finally {
            Files.deleteIfExists(path)
            Files.delete(dir)
        }
    }
}
