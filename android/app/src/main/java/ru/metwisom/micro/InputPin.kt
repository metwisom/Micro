package ru.metwisom.micro

import java.io.FileOutputStream
import java.io.IOException
import java.nio.ByteBuffer
import java.nio.file.Files
import java.nio.file.NoSuchFileException
import java.nio.file.Path

/** AudioDeviceInfo.id names a connected port, not the physical device across reconnects. */
internal data class InputPin(val id: Int, val type: Int, val address: String, val product: String) {
    /** A port number can be recycled while the service is running. Check its identity too. */
    fun matches(resolvedId: Int, portId: Int, portType: Int, portAddress: String, portProduct: CharSequence) =
        SessionPolicy.inputMatches(resolvedId, portId) &&
            portType == type && address == portAddress && product.contentEquals(portProduct)

    fun resolve(inputs: List<InputPin>): Int? {
        if (id == AppSettings.DEVICE_AUTO) return AppSettings.DEVICE_AUTO
        // Old preferences include no identity to check. Require an explicit selection once.
        if (type <= 0) return null
        val matching = inputs.filter { it.type == type && it.address == address && it.product == product }
        return matching.firstOrNull { it.id == id }?.id
            ?: matching.singleOrNull()?.takeIf { address.isNotBlank() }?.id
    }

    companion object {
        val AUTO = InputPin(AppSettings.DEVICE_AUTO, 0, "", "")
        val UNAVAILABLE = InputPin(-2, 0, "", "")

        fun restore(id: Any?, type: Any?, address: Any?, product: Any?): InputPin {
            if (id == null && type == null && address == null && product == null) return AUTO
            if (id == AppSettings.DEVICE_AUTO && (type == null || type == 0) &&
                (address == null || address == "") && (product == null || product == "")
            ) return AUTO
            if (id !is Int || id <= 0 || type !is Int || type <= 0 ||
                address !is String || product !is String
            ) return UNAVAILABLE
            return InputPin(id, type, address, product)
        }
    }
}

/** A missing, rolled-back or unfinished preferences update must not restore an older Auto selection. */
internal class InputPinStorage(private val path: Path, private val syncDirectory: (Path) -> Unit) {
    fun read(revision: Any?, stored: () -> InputPin): InputPin {
        val bytes = try {
            Files.readAllBytes(path)
        } catch (_: NoSuchFileException) {
            if (revision == null) return stored() // first launch or pre-journal preferences
            throw IOException("Missing microphone selection record")
        }
        if (bytes.size != 8 || ByteBuffer.wrap(bytes).long != revision) {
            throw IOException("Unfinished microphone selection")
        }
        return stored()
    }

    fun save(revision: Long, commit: () -> Boolean) {
        // Keep and reuse this inode. Empty means the preference write has not been confirmed.
        FileOutputStream(path.toFile()).use { journal ->
            journal.fd.sync()
            syncDirectory(path.parent ?: throw IOException("Missing input directory"))
            if (!commit()) throw IOException("Cannot save microphone")
            journal.write(ByteBuffer.allocate(8).putLong(revision).array())
            journal.fd.sync()
        }
    }
}

/** AudioRecord can still contain PCM queued on a previous route after the OS reports a switch. */
internal class PinnedFrames(private val capacity: Int) {
    private var remaining = capacity
    var generation = 0L
        private set

    fun accept(before: Boolean, after: Boolean, changed: Boolean, frames: Int): Boolean {
        if (!before || !after || changed) {
            remaining = capacity
            generation++
            return false
        }
        if (remaining > 0) {
            remaining -= frames
            return false
        }
        return true
    }
}
