package ru.metwisom.micro

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.IOException
import java.nio.file.Files

class HeloCounterTest {
    @get:Rule val folder = TemporaryFolder()

    @Test fun previousVersionAndRestartRetainTheirHighWaterMarks() {
        val path = folder.root.toPath().resolve("client")
        var syncs = 0
        assertFalse(HeloCounter.advance(path, 42, 42) { ++syncs })
        assertTrue(HeloCounter.advance(path, 42, 43) { ++syncs })
        assertFalse(HeloCounter.advance(path, -1, 42) { ++syncs })
        assertFalse(HeloCounter.advance(path, -1, 43) { ++syncs })
        assertTrue(HeloCounter.advance(path, -1, 44) { ++syncs })
        assertEquals(2, syncs)
        assertEquals(1, folder.root.listFiles()!!.size)
    }

    @Test fun corruptionIsNeverTreatedAsFirstContact() {
        val path = folder.root.toPath().resolve("client")
        for (invalid in listOf(byteArrayOf(1, 2), ByteArray(16))) {
            Files.write(path, invalid)
            assertThrows(IOException::class.java) {
                HeloCounter.advance(path, -1, 100) { error("must not replace corrupt file") }
            }
            assertArrayEquals(invalid, Files.readAllBytes(path))
        }
    }

    @Test fun ioFailureCannotAuthorizeAReply() {
        val path = folder.root.toPath().resolve("client")
        assertThrows(IOException::class.java) {
            HeloCounter.advance(path, -1, 5) { throw IOException("directory sync failed") }
        }
        // If rename succeeded before sync failed, burning one number is safe.
        assertFalse(HeloCounter.advance(path, -1, 5) {})
        assertTrue(HeloCounter.advance(path, -1, 6) {})
        assertThrows(IOException::class.java) {
            HeloCounter.advance(path.resolve("bad"), -1, 7) {}
        }
    }
}
