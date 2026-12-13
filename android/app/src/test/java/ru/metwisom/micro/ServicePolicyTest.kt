package ru.metwisom.micro

import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread
import org.junit.Assert.*
import org.junit.Test

class ServicePolicyTest {
    @Test fun revocationClosesTheSenderImmediatelyAndWaitsForOutstandingSendBeforeSuccess() {
        val gate = AccessGate()
        val device = TrustedDevice("d", "computer")
        val started = CountDownLatch(1)
        val release = CountDownLatch(1)
        val done = CountDownLatch(1)
        val send = thread {
            gate.send("d") {
                started.countDown()
                release.await(3, TimeUnit.SECONDS)
            }
        }
        assertTrue(started.await(2, TimeUnit.SECONDS))
        gate.block(device)
        assertFalse(gate.allowed("d"))
        assertTrue(gate.allowed("other"))
        assertEquals(listOf(device), gate.pending())
        assertFalse(gate.approve("d", gate.revision("d")) { error("pending removal") })
        val revoke = thread { gate.complete("d"); done.countDown() }
        try {
            assertFalse(done.await(25, TimeUnit.MILLISECONDS))
        } finally {
            release.countDown()
        }
        send.join(2000)
        revoke.join(2000)
        assertTrue(gate.pending().isEmpty())
        repeat(100) { gate.send("d") { fail("audio sent after revocation") } }
        assertTrue(gate.approve("d", gate.revision("d")) { true })
        assertTrue(gate.allowed("d"))
    }

    @Test fun delayedApprovalCannotUndoAnAlreadyCompletedRemoval() {
        val gate = AccessGate()
        val previous = gate.revision("pc")
        gate.block(TrustedDevice("pc", "name"))
        gate.complete("pc")
        assertFalse(gate.approve("pc", previous) { error("stale authorization persisted") })
        assertFalse(gate.allowed("pc"))
        assertTrue(gate.approve("pc", gate.revision("pc")) { true })
        assertTrue(gate.allowed("pc"))
    }

    @Test fun failedOrRevokedApprovalCannotOpenTheSender() {
        val gate = AccessGate()
        assertFalse(gate.approve("pc", gate.revision("pc")) {
            assertFalse(gate.allowed("pc"))
            false
        })
        assertFalse(gate.allowed("pc"))
        assertFalse(gate.approve("pc", gate.revision("pc")) {
            gate.block(TrustedDevice("pc", "name"))
            true
        })
        gate.send("pc") { fail("unexpected audio") }
        assertFalse(gate.allowed("pc"))
    }

    @Test fun dismissedConfirmedPairingStaysDismissedUntilANewRound() {
        val request = PendingReq("id", "addr", "pc", "4431", false, Any())
        val confirmed = request.copy(confirmed = true)
        assertFalse(SessionPolicy.sameStage(request, confirmed))
        assertTrue(SessionPolicy.sameStage(confirmed, confirmed.copy()))
        assertFalse(SessionPolicy.sameStage(confirmed, confirmed.copy(round = Any())))
    }

    @Test fun inputPinsFollowThePhysicalPortOnlyWhenUnambiguous() {
        val mic = InputPin(3, 7, "a", "headset")
        val next = mic.copy(id = 9)
        assertEquals(9, mic.resolve(listOf(next)))
        assertNull(mic.resolve(listOf(mic.copy(address = "b"))))
        assertNull(mic.resolve(listOf(mic.copy(type = 15))))
        assertNull(mic.resolve(listOf(next, mic.copy(id = 10))))
        assertNull(mic.copy(address = "").resolve(listOf(next.copy(address = ""))))
        assertNull(mic.copy(type = 0).resolve(listOf(mic)))
        assertEquals(-1, InputPin.AUTO.resolve(emptyList()))
    }

    @Test fun ringAndRoundCapFitPortraitAndLandscape() {
        for ((size, radius) in listOf(300 to 100f, 260 to 86f)) {
            for (scale in listOf(1f, 2f, 3.5f)) {
                val ring = RingRadii.measure((size * scale).toInt(), radius * scale, scale)
                assertEquals((radius + 7) * scale, ring.start, 0.001f)
                assertTrue(ring.end > ring.start + 3f * scale)
                assertTrue(ring.end + 1.5f * scale <= size * scale / 2)
            }
        }
    }
}
