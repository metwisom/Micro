package ru.metwisom.micro

import java.io.IOException
import java.nio.file.Files
import java.util.concurrent.Executor
import org.junit.Assert.*
import org.junit.Test

class PersistentMuteTest {
    private val immediate = Executor { it.run() }

    @Test fun phoneAndDesktopCommandsSurviveRestart() {
        val dir = Files.createTempDirectory("mute-test-")
        val file = MuteFile(dir.resolve("mute")) {}
        fun start() = PersistentMute(immediate, file::read, file::write) {}
        try {
            val a = start()
            assertFalse(a.blocked)
            a.request(!a.blocked, a.status.revision)
            val b = start()
            assertTrue(b.status.confirmed == true)
            b.request(false, b.status.revision)
            val c = start()
            assertFalse(c.blocked)
            c.request(true, c.status.revision)
            val d = start()
            assertTrue(d.blocked)
            d.request(!d.blocked, d.status.revision)
            assertFalse(start().blocked)
        } finally {
            Files.deleteIfExists(dir.resolve("mute.tmp"))
            Files.deleteIfExists(dir.resolve("mute"))
            Files.delete(dir)
        }
    }

    @Test fun unknownAndPendingGateAudioAndDuplicatesAreIgnored() {
        val queue = ArrayDeque<Runnable>()
        val writes = mutableListOf<Boolean>()
        val state = PersistentMute(Executor { queue.addLast(it) }, { true }, { value -> { writes.add(value) } }) {}
        assertTrue(state.blocked)
        state.request(!state.blocked, state.status.revision)
        queue.removeFirst().run()
        assertTrue(state.status.confirmed == true)
        state.request(true, state.status.revision)
        assertTrue(queue.isEmpty())
        state.request(false, state.status.revision)
        state.request(false, state.status.revision)
        assertNull(state.status.confirmed)
        assertTrue(state.blocked)
        queue.removeFirst().run()
        assertFalse(state.blocked)
        state.request(!state.blocked, state.status.revision)
        assertTrue(state.blocked)
        queue.removeFirst().run()
        assertEquals(listOf(false, true), writes)
        assertTrue(queue.isEmpty())
    }

    @Test fun obsoleteUnmuteNeverReopensAudioOrReportsSuccess() {
        val queue = ArrayDeque<Runnable>()
        var updates = 0
        lateinit var state: PersistentMute
        state = PersistentMute(Executor { queue.addLast(it) }, { true }, { muted ->
            val commit = { assertTrue("A cancelled unmute reached commit", muted) }
            if (!muted) state.request(true, state.status.revision)
            commit
        }) { updates++ }
        queue.removeFirst().run()
        state.request(!state.blocked, state.status.revision)
        queue.removeFirst().run()
        assertNull(state.status.confirmed)
        assertTrue(state.blocked)
        assertEquals(1, updates)
        queue.removeFirst().run()
        assertTrue(state.status.confirmed == true)
        assertEquals(2, updates)
    }

    @Test fun readAndWriteErrorsKeepMicBlockedUntilExplicitSuccessfulRetry() {
        var fail = true
        val state = PersistentMute(immediate, { throw IOException() }, { { if (fail) throw IOException() } }) {}
        assertTrue(state.status.failed)
        assertTrue(state.blocked)
        state.request(false, state.status.revision)
        assertTrue(state.status.failed)
        assertNull(state.status.confirmed)
        assertTrue(state.blocked)
        fail = false
        state.request(!state.blocked, state.status.revision)
        assertFalse(state.status.failed)
        assertFalse(state.blocked)
    }

    @Test fun cancellingUnmuteDuringSyncSurvivesProcessDeathAndFailedMuteWrite() {
        val dir = Files.createTempDirectory("mute-cancel-")
        val path = dir.resolve("mute")
        val queue = ArrayDeque<Runnable>()
        lateinit var state: PersistentMute
        var failSync = false
        val file = MuteFile(path) {
            if (failSync) throw IOException("directory sync failed")
            state.request(true, state.status.revision)
        }
        fun restored() = MuteFile(path) {}.read()
        try {
            Files.write(path, byteArrayOf(1))
            state = PersistentMute(Executor { queue.addLast(it) }, file::read, file::write) {}
            queue.removeFirst().run()
            state.request(false, state.status.revision)
            queue.removeFirst().run()
            // Simulate process death before the next queued write. The prepared byte
            // explicitly says "open", but it has not been committed.
            assertArrayEquals(byteArrayOf(0), Files.readAllBytes(dir.resolve("mute.tmp")))
            assertTrue(state.status.pending)
            assertTrue(restored())
            failSync = true
            queue.removeFirst().run()
            assertTrue(state.status.failed)
            assertTrue(restored())
            assertTrue(queue.isEmpty())
        } finally {
            Files.deleteIfExists(dir.resolve("mute.tmp"))
            Files.deleteIfExists(path)
            Files.delete(dir)
        }
    }

    @Test fun failedMuteOfAnOpenMicLeavesDurableBlockUntilExplicitRetry() {
        val dir = Files.createTempDirectory("mute-failure-")
        val path = dir.resolve("mute")
        try {
            Files.write(path, byteArrayOf(0))
            val failing = MuteFile(path) { throw IOException("directory sync failed") }
            val state = PersistentMute(immediate, failing::read, failing::write) {}
            assertFalse(state.blocked)
            state.request(true, state.status.revision)
            assertTrue(state.status.failed)
            val recovered = MuteFile(path) {}
            val next = PersistentMute(immediate, recovered::read, recovered::write) {}
            assertTrue(next.blocked)
            next.request(false, next.status.revision)
            assertFalse(next.blocked)
            assertFalse(recovered.read())
        } finally {
            Files.deleteIfExists(dir.resolve("mute.tmp"))
            Files.deleteIfExists(path)
            Files.delete(dir)
        }
    }
}
