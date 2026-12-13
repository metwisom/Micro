package ru.metwisom.micro

import java.util.concurrent.ConcurrentHashMap

/**
 * UI revocation is immediate. The background writer drains any send already in progress before
 * reporting success. Neither the UI nor the sender waits for disk I/O or for UDP receive.
 */
internal class AccessGate {
    // Each revocation invalidates every older Allow, even if its disk worker
    // completes before a delayed pairing confirmation enters AuthStore.
    private val revoked = ConcurrentHashMap<String, Any>()
    private val removing = ConcurrentHashMap<String, TrustedDevice>()
    private val sending = Any()

    fun allowed(uuid: String) = !revoked.containsKey(uuid)
    fun revision(uuid: String): Any? = revoked[uuid]

    @Synchronized
    fun block(device: TrustedDevice) {
        removing[device.uuid] = device
        revoked[device.uuid] = Any()
    }

    fun pending() = ArrayList(removing.values)

    fun complete(uuid: String) {
        synchronized(sending) { removing.remove(uuid) }
    }

    // Do not hold this gate across disk I/O. Revocation from the UI must
    // always win, including while the receiver commits an approval.
    fun approve(uuid: String, expected: Any?, persist: () -> Boolean): Boolean {
        val pending = Any()
        synchronized(this) {
            if (removing.containsKey(uuid) || revision(uuid) !== expected) return false
            revoked[uuid] = pending
        }
        if (!persist()) return false
        return synchronized(this) { revoked.remove(uuid, pending) }
    }

    inline fun send(uuid: String, send: () -> Unit) {
        synchronized(sending) { if (allowed(uuid)) send() }
    }
}
