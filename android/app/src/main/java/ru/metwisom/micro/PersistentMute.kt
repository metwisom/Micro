package ru.metwisom.micro

import android.system.Os
import android.system.OsConstants
import java.io.FileOutputStream
import java.io.IOException
import java.nio.file.Files
import java.nio.file.NoSuchFileException
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import java.nio.file.attribute.BasicFileAttributes
import java.util.concurrent.Executor

/** Published atomically so a report can never combine an old value and a new revision. */
internal data class MuteStatus(val revision: Long, val confirmed: Boolean?, val failed: Boolean) {
    val blocked get() = confirmed != false
    val pending get() = confirmed == null && !failed
}

/** One instance per process. Only the serial worker touches the disk. Unknown always gates audio. */
internal class PersistentMute(
    private val worker: Executor,
    private val read: () -> Boolean,
    private val prepare: (Boolean) -> (() -> Unit),
    private val changed: () -> Unit,
) {
    @Volatile var status = MuteStatus(0, null, false)
        private set
    val blocked get() = status.blocked
    private var requested: Boolean? = null

    init {
        worker.execute { run(0, null) }
    }

    /** A stale button or packet may close the mic, but must never re-open it. */
    @Synchronized
    fun request(mute: Boolean, expectedRevision: Long) {
        val current = status
        if (!mute && (current.pending || expectedRevision != current.revision)) return
        if (requested == mute && !current.failed) {
            // A second deliberate mute supersedes an unmute still crossing the network.
            if (mute && !current.pending) status = current.copy(revision = current.revision + 1)
            return
        }
        val ticket = current.revision + 1
        requested = mute
        status = MuteStatus(ticket, null, false)
        worker.execute { run(ticket, mute) }
    }

    private fun run(ticket: Long, mute: Boolean?) {
        if (ticket != status.revision) return
        try {
            // A new mute can cancel an unmute even during fsync. Only the atomic rename
            // and publication share the request lock. A cancelled write stays blocked on disk.
            val commit = mute?.let(prepare)
            val result = mute ?: read()
            synchronized(this) {
                if (ticket != status.revision) return
                commit?.invoke()
                requested = result
                status = MuteStatus(ticket, result, false)
            }
        } catch (_: Exception) {
            synchronized(this) {
                if (ticket != status.revision) return
                requested = true
                status = MuteStatus(ticket, null, true)
            }
        }
        changed()
    }
}

internal class MuteFile(
    private val path: Path,
    private val syncDirectory: (Path) -> Unit = { dir ->
        val fd = Os.open(dir.toString(), OsConstants.O_RDONLY, 0)
        try {
            Os.fsync(fd)
        } finally {
            Os.close(fd)
        }
    },
) {
    private val pending = path.resolveSibling("mute.tmp")

    fun read(): Boolean {
        // The pending name itself means "blocked", including an old, empty or partial
        // transaction. Files.exists would silently treat some I/O errors as absence.
        try {
            Files.readAttributes(pending, BasicFileAttributes::class.java)
            return true
        } catch (_: NoSuchFileException) {
            // No interrupted transaction.
        }
        val data = try {
            Files.readAllBytes(path)
        } catch (_: NoSuchFileException) {
            return false // first launch
        }
        return when (data.singleOrNull()?.toInt()) {
            1 -> true
            0 -> false
            else -> throw IOException("Invalid mute flag")
        }
    }

    /** Prepare on the serial worker and return the single operation that publishes the flag. */
    fun write(mute: Boolean): () -> Unit {
        val dir = path.parent ?: throw IOException("Missing mute directory")
        try {
            // Reuse the existing file even when there is no space to allocate another inode.
            Files.move(path, pending, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
        } catch (_: NoSuchFileException) {
            // First write or retry of an interrupted transaction.
        }
        FileOutputStream(pending.toFile()).use { file ->
            // Persist the blocked name before writing the flag. Even if a sudden power loss
            // rolls back the final rename, the recovered state can only be more restrictive.
            syncDirectory(dir)
            file.write(if (mute) 1 else 0)
            file.fd.sync()
        }
        return {
            Files.move(pending, path, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
        }
    }
}
