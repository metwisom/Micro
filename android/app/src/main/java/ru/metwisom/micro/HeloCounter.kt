package ru.metwisom.micro

import java.io.DataOutputStream
import java.io.FileOutputStream
import java.io.IOException
import java.nio.ByteBuffer
import java.nio.file.Files
import java.nio.file.NoSuchFileException
import java.nio.file.Path
import java.nio.file.StandardCopyOption

/**
 * Persist the highest accepted HELO counter before issuing KEYS. Each key gets
 * its own file. This survives re-pairing as well as a service or process restart.
 * The receiver performs the I/O, never the microphone or UI thread.
 */
internal object HeloCounter {
    private fun read(path: Path): Long {
        val bytes = try {
            Files.readAllBytes(path)
        } catch (_: NoSuchFileException) {
            return -1L
        }
        if (bytes.size != 16) throw IOException("Incomplete HELO mark")
        val data = ByteBuffer.wrap(bytes)
        val mark = data.long
        if (mark < 0 || data.long != mark.inv()) throw IOException("Invalid HELO mark")
        return mark
    }

    /** False means stale. Any storage error propagates, including a failed directory sync. */
    @Synchronized
    fun advance(path: Path, legacy: Long, counter: Long, syncDirectory: (Path) -> Unit): Boolean {
        val last = maxOf(legacy, read(path))
        if (!SessionPolicy.heloCounterAccepted(counter, last)) return false
        val dir = path.parent ?: throw IOException("Missing HELO directory")
        val next = Files.createTempFile(dir, ".micro-helo-", ".tmp")
        try {
            FileOutputStream(next.toFile()).use { stream ->
                val data = DataOutputStream(stream)
                data.writeLong(counter)
                data.writeLong(counter.inv())
                data.flush()
                stream.fd.sync()
            }
            Files.move(next, path, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
            syncDirectory(dir)
            return true
        } finally {
            Files.deleteIfExists(next)
        }
    }
}
