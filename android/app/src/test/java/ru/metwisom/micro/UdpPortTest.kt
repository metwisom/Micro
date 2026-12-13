package ru.metwisom.micro

import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.nio.ByteBuffer
import java.nio.channels.ClosedSelectorException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test

class UdpPortTest {
    private val loopback = InetSocketAddress(InetAddress.getLoopbackAddress(), 0)

    @Test fun idleReceiverWakesForLocalUpdatesAndShutdownWithoutNetworkTraffic() {
        val worker = Executors.newSingleThreadExecutor()
        try {
            UdpPort(loopback).use { port ->
                val buffer = ByteBuffer.allocate(64)
                // A local change can arrive after the state check but before select().
                port.wakeup()
                port.wakeup()
                val early = worker.submit<InetSocketAddress?> { port.receive(buffer, 0) }
                assertNull(early.get(2, TimeUnit.SECONDS))

                val entered = CountDownLatch(1)
                val update = worker.submit<InetSocketAddress?> {
                    entered.countDown()
                    port.receive(buffer, 0)
                }
                assertTrue(entered.await(2, TimeUnit.SECONDS))
                port.wakeup()
                assertNull(update.get(2, TimeUnit.SECONDS))

                val started = CountDownLatch(1)
                val stopped = worker.submit<InetSocketAddress?> {
                    started.countDown()
                    try {
                        port.receive(buffer, 0)
                    } catch (_: ClosedSelectorException) {
                        null // close won the race with select()
                    }
                }
                assertTrue(started.await(2, TimeUnit.SECONDS))
                port.close()
                assertNull(stopped.get(2, TimeUnit.SECONDS))
            }
        } finally {
            worker.shutdownNow()
        }
    }

    @Test fun samePortReceivesDifferentSizesAndSendsOnlyTheSelectedFrameBytes() {
        UdpPort(loopback).use { port ->
            DatagramSocket(loopback).use { client ->
                client.soTimeout = 2_000
                val buffer = ByteBuffer.allocate(2048)
                val output = ByteBuffer.allocateDirect(2048)
                for (bytes in listOf(AudioProtocol.DISCOVERY_PROBE.toByteArray(), ByteArray(1500) { it.toByte() })) {
                    client.send(DatagramPacket(bytes, bytes.size, port.localAddress))
                    val peer = port.receive(buffer, 2_000) ?: error("No loopback packet")
                    assertEquals(client.localSocketAddress, peer)
                    assertEquals(bytes.size, buffer.position())
                    assertArrayEquals(bytes, buffer.array().copyOf(buffer.position()))

                    output.clear()
                    output.put(bytes)
                    output.flip()
                    assertEquals(bytes.size, port.send(output, peer))
                    val response = DatagramPacket(ByteArray(2048), 2048)
                    client.receive(response)
                    assertEquals(port.localAddress, response.socketAddress)
                    assertEquals(bytes.size, response.length)
                    assertArrayEquals(bytes, response.data.copyOf(response.length))
                }
                assertNull(port.receive(buffer, 10))
            }
        }
    }

    @Test fun waitingForControlTrafficDoesNotBlockAudioOnTheSameChannel() {
        val workers = Executors.newFixedThreadPool(2)
        try {
            UdpPort(loopback).use { port ->
                DatagramSocket(loopback).use { client ->
                    client.soTimeout = 2_000
                    val peer = client.localSocketAddress as InetSocketAddress
                    val ready = CountDownLatch(1)
                    val receiver = workers.submit<InetSocketAddress?> {
                        ready.countDown()
                        port.receive(ByteBuffer.allocate(64), 0)
                    }
                    assertTrue(ready.await(2, TimeUnit.SECONDS))
                    val frame = byteArrayOf(0, 1, 2, 3)
                    val writer = workers.submit<Int> { port.send(ByteBuffer.wrap(frame), peer) }
                    assertEquals(frame.size, writer.get(2, TimeUnit.SECONDS).toInt())
                    val data = DatagramPacket(ByteArray(64), 64)
                    client.receive(data)
                    assertEquals(port.localAddress, data.socketAddress)
                    assertArrayEquals(frame, data.data.copyOf(data.length))
                    client.send(DatagramPacket(byteArrayOf(9), 1, port.localAddress))
                    assertEquals(peer, receiver.get(2, TimeUnit.SECONDS))
                }
            }
        } finally {
            workers.shutdownNow()
        }
    }
}
