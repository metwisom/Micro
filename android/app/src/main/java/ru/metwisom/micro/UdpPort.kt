package ru.metwisom.micro

import java.io.Closeable
import java.net.InetSocketAddress
import java.net.StandardSocketOptions
import java.nio.ByteBuffer
import java.nio.channels.DatagramChannel
import java.nio.channels.SelectionKey
import java.nio.channels.Selector

/** One UDP port for discovery, control and audio. Only mic-rx selects and receives. */
internal class UdpPort(bindAddress: InetSocketAddress) : Closeable {
    private val channel = DatagramChannel.open()
    private val selector: Selector

    init {
        try {
            channel.setOption(StandardSocketOptions.SO_REUSEADDR, true)
            // DSCP EF is a hint. Not all devices support setting it.
            try { channel.setOption(StandardSocketOptions.IP_TOS, AudioProtocol.DSCP_EF_TOS) } catch (_: Exception) {}
            channel.bind(bindAddress)
            channel.configureBlocking(false)
            selector = Selector.open()
            try {
                channel.register(selector, SelectionKey.OP_READ)
            } catch (e: Exception) {
                selector.close()
                throw e
            }
        } catch (e: Exception) {
            channel.close()
            throw e
        }
    }

    val localAddress get() = channel.localAddress as InetSocketAddress

    // wakeup also covers a change between checking state and entering select.
    // Several signals may coalesce because the receiver rechecks all state on every pass.
    fun wakeup() {
        selector.wakeup()
    }

    /** Zero means no pending timer. Null means recheck local state and deadlines. */
    fun receive(buffer: ByteBuffer, timeoutMs: Long): InetSocketAddress? {
        if (selector.select(timeoutMs) == 0) return null
        selector.selectedKeys().clear()
        buffer.clear()
        return channel.receive(buffer) as InetSocketAddress?
    }

    // Concurrent writes are serialized by the channel. A full UDP send queue drops the
    // datagram rather than delaying later audio frames or retrying under a stale session.
    fun send(packet: ByteBuffer, peer: InetSocketAddress): Int = channel.send(packet, peer)

    fun send(bytes: ByteArray, peer: InetSocketAddress): Int = send(ByteBuffer.wrap(bytes), peer)

    override fun close() {
        try {
            selector.close() // unblocks an idle receiver even with no incoming traffic
        } finally {
            channel.close()
        }
    }
}
