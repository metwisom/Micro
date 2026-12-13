package ru.metwisom.micro

import android.content.Context
import android.os.SystemClock
import android.system.Os
import android.system.OsConstants
import android.util.Base64
import androidx.core.content.edit
import java.util.Collections

/**
 * A client awaiting the user's decision, with the pairing code to show. [confirmed] flips once the
 * desktop has verified the code (`PK` seen) — only then may the user tap Allow, which enforces the safe
 * order: the computer compares the codes first, the phone authorizes second.
 */
data class PendingReq(
    val uuid: String, val ip: String, val name: String, val code: String, val confirmed: Boolean,
    // Local to this service invocation, unique even if the same four digits recur.
    val round: Any,
)

/** An approved client (for the trusted-devices list). */
data class TrustedDevice(val uuid: String, val name: String)

/**
 * Tracks which client UUIDs may use the microphone.
 *
 * - Approvals are persisted (uuid set + uuid→name map + pinned key) and survive restarts.
 * - Denials and the pending prompt live only for the current service run ([clearSession]).
 * - [pending] holds the in-flight pairing request so the UI can prompt the user.
 */
object AuthStore {
    private const val PREFS = "micro_auth"
    private const val PREFS_NAMES = "micro_auth_names"
    private const val PREFS_PINS = "micro_pins"
    private const val PREFS_HELO = "micro_helo_ctr"
    private const val KEY_APPROVED = "approved_uuids"
    private const val KEY_REVOCATION = "revocation"

    private val sessionDenied = Collections.synchronizedSet(HashSet<String>())

    internal val access = AccessGate()

    @Volatile var pending: PendingReq? = null
        private set
    @Volatile private var pendingAt: Long = 0L
    @Volatile private var dismissed: PendingReq? = null

    private fun prefs(ctx: Context) = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
    private fun names(ctx: Context) = ctx.getSharedPreferences(PREFS_NAMES, Context.MODE_PRIVATE)
    private fun pins(ctx: Context) = ctx.getSharedPreferences(PREFS_PINS, Context.MODE_PRIVATE)
    private fun heloCtrs(ctx: Context) = ctx.getSharedPreferences(PREFS_HELO, Context.MODE_PRIVATE)
    private fun now() = SystemClock.elapsedRealtime()

    /** Read the previous version's mark as a floor. A fresh mark belongs to the pinned
     * identity, so removing and later approving the same key cannot rewind it. */
    fun reserveHelo(ctx: Context, uuid: String, pinned: ByteArray, ctr: Long): Boolean {
        val name = Base64.encodeToString(pinned, Base64.NO_WRAP or Base64.URL_SAFE or Base64.NO_PADDING)
        val path = ctx.noBackupFilesDir.toPath().resolve("micro-helo-$name")
        val legacy = if (prefs(ctx).getBoolean("retired:$uuid", false)) -1L else heloCtrs(ctx).getLong(uuid, -1L)
        return HeloCounter.advance(path, legacy, ctr) { dir ->
            val fd = Os.open(dir.toString(), OsConstants.O_RDONLY, 0)
            try {
                Os.fsync(fd)
            } finally {
                Os.close(fd)
            }
        }
    }

    // Earlier releases used separate files for pins and names. Read them
    // only as a fallback until the next successful approval or revocation.
    fun pinnedPub(ctx: Context, uuid: String): ByteArray? =
        (prefs(ctx).getString("pin:$uuid", null) ?: pins(ctx).getString(uuid, null))?.let {
            try { Base64.decode(it, Base64.DEFAULT).takeIf { key -> key.size == 32 } }
            catch (_: IllegalArgumentException) { null }
        }
    private fun approvedSet(ctx: Context) =
        prefs(ctx).getStringSet(KEY_APPROVED, emptySet())!!.toMutableSet()

    fun isApproved(ctx: Context, uuid: String): Boolean = access.allowed(uuid) && approvedSet(ctx).contains(uuid)

    fun isDenied(uuid: String): Boolean = sessionDenied.contains(uuid)

    /**
     * Record an in-flight pairing so the UI can show the code. Returns true when the prompt changed
     * (a new device, or a rotated code after a wrong entry) so the caller can (re)notify; an unchanged
     * repeat (keepalive PR, ~1/s while the desktop waits for the code) only keeps the prompt alive.
     */
    fun requestPending(req: PendingReq): Boolean {
        val cur = pending
        if (cur?.round === req.round && cur.code == req.code) {
            if (cur != req) pending = req
            pendingAt = now() // the desktop is still there → the prompt must not expire under it
            return false
        }
        pending = req
        pendingAt = now()
        dismissed = null
        return true
    }

    /**
     * The desktop verified the code (`PK`, repeated ~1/s until answered) → the phone may now offer
     * Allow. Only a stage change may re-open a prompt dismissed with "Later".
     */
    fun markConfirmed(req: PendingReq): Boolean {
        val cur = pending
        val changed = cur == null || cur.round !== req.round || !cur.confirmed
        if (cur != req) pending = req
        pendingAt = now()
        return changed
    }

    /** A dismissed stage is accessible only via an explicit action on the phone. */
    fun pendingFresh(includeDismissed: Boolean = false): PendingReq? {
        val p = pending ?: return null
        // Only the service clears a pending request, under its pairing lock.
        if (now() - pendingAt >= SessionPolicy.PAIR_IDLE_MS) return null
        if (!includeDismissed && isDismissed(p)) return null
        return p
    }

    fun isDismissed(req: PendingReq) = SessionPolicy.sameStage(dismissed, req)

    fun dismissPending() {
        dismissed = pending
    }

    fun reopenPending() {
        dismissed = null
    }

    fun clearPending() {
        pending = null
        dismissed = null
    }

    // @Synchronized: approve() (receiver thread) and removeApproved() (storage worker) both do a
    // read-modify-write of the persisted approved-uuid set, which isn't atomic on SharedPreferences;
    // serializing them stops a concurrent edit from clobbering the other's change.
    @Synchronized
    internal fun approve(ctx: Context, uuid: String, name: String, pub: ByteArray, revision: Any?): Boolean {
        if (pub.size != 32) return false
        val store = prefs(ctx)
        val previous = pinnedPub(ctx, uuid)
        val oldSet = approvedSet(ctx)
        val oldPin = store.getString("pin:$uuid", null)
        val oldName = store.getString("name:$uuid", null)
        val retired = store.getBoolean("retired:$uuid", false)
        val approved = access.approve(uuid, revision) {
            // Publish membership, name and key in one file before sending PA.
            // A failed commit still changes SharedPreferences in memory. Restore
            // that snapshot too, or the next unrelated edit could persist it.
            fun write(ids: Set<String>, pin: String?, label: String?, ignoreLegacy: Boolean) =
                store.commitChecked {
                    putStringSet(KEY_APPROVED, ids)
                    putString("pin:$uuid", pin)
                    putString("name:$uuid", label)
                    putBoolean("retired:$uuid", ignoreLegacy)
                    putLong(KEY_REVOCATION, store.getLong(KEY_REVOCATION, 0) + 1)
                }
            val saved = write(oldSet + uuid, Base64.encodeToString(pub, Base64.NO_WRAP), name,
                retired || SessionPolicy.pinRetiresHeloMark(previous, pub))
            if (!saved) write(oldSet, oldPin, oldName, retired)
            saved
        }
        if (!approved) return false
        sessionDenied.remove(uuid)
        if (pending?.uuid == uuid) clearPending()
        return true
    }

    /** Reject a device for the rest of this service run (cleared by [clearSession]). */
    fun deny(uuid: String) {
        sessionDenied.add(uuid)
        if (pending?.uuid == uuid) clearPending()
    }

    /** Session-scoped state (denials, the prompt) dies with the service. */
    fun clearSession() {
        sessionDenied.clear()
        clearPending()
    }

    /** Persisted trusted devices, for the management UI. */
    fun trustedDevices(ctx: Context): List<TrustedDevice> =
        (approvedSet(ctx).map {
            TrustedDevice(it, prefs(ctx).getString("name:$it", null) ?: names(ctx).getString(it, it) ?: it)
        } + access.pending())
            .distinctBy { it.uuid }.sortedBy { it.name.lowercase() }

    /** Forget a trusted device (so it must be approved again next time). */
    @Synchronized
    fun removeApproved(ctx: Context, uuid: String): Boolean {
        val set = approvedSet(ctx)
        set.remove(uuid)
        // A failed commit also updates SharedPreferences in memory. Keep the pending entry so
        // the UI still offers a retry and the live service still blocks this identity.
        val store = prefs(ctx)
        val saved = store.commitChecked {
            putStringSet(KEY_APPROVED, set)
            remove("pin:$uuid")
            remove("name:$uuid")
            // Force a new write even after a failed commit updated the in-memory set.
            putLong(KEY_REVOCATION, store.getLong(KEY_REVOCATION, 0) + 1)
        }
        if (!saved) return false
        pins(ctx).edit { remove(uuid) }
        names(ctx).edit { remove(uuid) }
        access.complete(uuid)
        // The HELO mark is deliberately kept. Deleting a device changes neither identity, so
        // re-pairing the same desktop restores the *identical* HELO-auth key — and a baseline wiped
        // here would let a recorded HELO be tagged a second time during that re-pair. Client
        // counters are seeded from the wall clock, so a retained mark can never lock a genuine
        // device out.
        return true
    }
}
