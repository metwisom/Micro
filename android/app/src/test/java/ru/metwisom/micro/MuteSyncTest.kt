package ru.metwisom.micro

import java.nio.ByteBuffer
import java.util.concurrent.Executor
import org.junit.Assert.*
import org.junit.Test

class MuteSyncTest {
    private val immediate = Executor { it.run() }
    private fun command(id: Long, revision: Long, mute: Boolean) = ByteBuffer.allocate(16)
        .put(1).put(if (mute) 1.toByte() else 0.toByte()).put(1)
        .putInt(id.toInt()).putLong(revision).put(0).array()

    @Test fun lostUnmuteReplyCannotUndoTheNextPhoneMute() {
        var saved = true
        fun restored() = PersistentMute(immediate, { saved }, { value -> { saved = value } }) {}
        val state = restored()
        val sync = MuteSync()
        val open = command(1, state.status.revision, false)
        assertTrue(sync.command(open, state))
        assertFalse(state.blocked)
        // Lose the report. The user mutes the phone before the next network retry.
        state.request(true, state.status.revision)
        repeat(5) { assertTrue(sync.command(open, state)) }
        assertTrue(state.blocked)
        assertTrue(restored().blocked)
        assertArrayEquals(command(1, 2, true), sync.report(state.status))
        // A new op with the old revision cannot grant permission either.
        assertTrue(sync.command(command(2, 1, false), state))
        assertArrayEquals(command(2, 2, true), sync.report(state.status))
        assertTrue(sync.command(command(3, 2, false), state))
        assertFalse(state.blocked)
        assertFalse(restored().blocked)
    }

    @Test fun explicitPhoneButtonUsesTheDisplayedActionNotTheLastReceivedCommand() {
        val state = PersistentMute(immediate, { false }, { {} }) {}
        val before = state.status
        val sync = MuteSync()
        sync.command(command(1, before.revision, true), state)
        val pendingUnmute = command(2, state.status.revision, false)
        state.request(!before.blocked, before.revision)
        sync.command(pendingUnmute, state)
        assertTrue(state.blocked)
        val shown = state.status
        sync.command(command(3, shown.revision, true), state)
        state.request(!shown.blocked, shown.revision)
        assertTrue(state.blocked)
    }

    @Test fun sessionChangeResetsAckButPreservesTheCurrentPhoneDecision() {
        val state = PersistentMute(immediate, { true }, { {} }) {}
        val first = MuteSync()
        first.command(command(0xffff_ffffL, 0, false), state)
        state.request(true, state.status.revision)
        assertArrayEquals(command(0xffff_ffffL, 2, true), first.report(state.status))
        val next = MuteSync()
        assertArrayEquals(command(0, 2, true), next.report(state.status))
        next.command(command(1, 2, false), state)
        assertArrayEquals(command(1, 3, false), next.report(state.status))
    }

    @Test fun statusBlocksOutputWhileReadingWritingAndOnFailure() {
        val work = ArrayDeque<Runnable>()
        val state = PersistentMute(Executor { work.addLast(it) }, { false }, { error("disk full") }) {}
        val sync = MuteSync()
        fun assertBlocked(id: Long, revision: Long, code: Byte) {
            val expected = command(id, revision, true).also { it[15] = code }
            assertArrayEquals(expected, sync.report(state.status))
        }
        assertBlocked(0, 0, 1)
        work.removeFirst().run()
        assertFalse(state.blocked)
        val packet = command(1, 0, true)
        sync.command(packet, state)
        assertBlocked(1, 1, 1)
        work.removeFirst().run()
        assertBlocked(1, 1, 2)
        sync.command(packet, state)
        assertTrue(work.isEmpty())
        assertBlocked(1, 1, 2)
        val reporter = MuteReporter()
        assertTrue(reporter.due(MuteStatus(1, null, false), false, 200))
        assertTrue(reporter.due(state.status, false, 201))
    }

    @Test fun legacyClientsCanMuteButCannotReopenTheMicrophone() {
        val state = PersistentMute(immediate, { false }, { {} }) {}
        val sync = MuteSync()
        assertTrue(sync.command(byteArrayOf(1, 1), state))
        assertTrue(state.blocked)
        assertTrue(sync.command(byteArrayOf(1, 0), state))
        assertTrue(state.blocked)
        val open = command(1, state.status.revision, false)
        assertFalse(sync.command(open.copyOf(15), state))
        assertFalse(sync.command(open.copyOf(17), state))
        assertFalse(sync.command(command(0, 1, false), state))
        for (index in listOf(0, 1, 2, 15)) {
            assertFalse(sync.command(open.copyOf().also { it[index] = 2 }, state))
        }
        assertTrue(state.blocked)
    }
}
