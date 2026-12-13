package ru.metwisom.micro

import java.nio.ByteBuffer

/**
 * One instance per session key, owned by mic-rx. Transport counters reject old datagrams.
 * The operation id also suppresses a retry freshly encrypted after a local change on the phone.
 */
internal class MuteSync {
    private var acknowledged = 0L

    fun command(body: ByteArray, state: PersistentMute): Boolean {
        if (body.size < 2 || body[0].toInt() != AudioProtocol.CT_MUTE) return false
        val mute = when (body[1].toInt()) {
            1 -> true
            0 -> false
            else -> return false
        }
        if (body.size == 2) {
            // Legacy clients have no way to prove a permission to unmute is still current.
            if (mute && state.status.confirmed != true) state.request(true, state.status.revision)
            return true
        }
        if (body.size != LENGTH || body[2] != VERSION || body.last() != CONFIRMED) return false
        val bytes = ByteBuffer.wrap(body, 3, 12)
        val operation = bytes.int.toLong() and 0xffff_ffffL
        if (operation == 0L) return false
        if (operation > acknowledged) {
            state.request(mute, bytes.long)
            // A stale request to open the mic is complete too. Return the authoritative state.
            acknowledged = operation
        }
        return true
    }

    fun report(status: MuteStatus): ByteArray = ByteBuffer.allocate(LENGTH)
        .put(AudioProtocol.CT_MUTE.toByte())
        .put(if (status.blocked) 1.toByte() else 0.toByte())
        .put(VERSION)
        .putInt(acknowledged.toInt())
        .putLong(status.revision)
        .put(when {
            status.failed -> FAILED
            status.pending -> PENDING
            else -> CONFIRMED
        })
        .array()

    companion object {
        const val LENGTH = 16
        const val VERSION: Byte = 1
        const val CONFIRMED: Byte = 0
        const val PENDING: Byte = 1
        const val FAILED: Byte = 2
    }
}
