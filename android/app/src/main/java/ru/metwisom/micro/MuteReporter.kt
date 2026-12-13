package ru.metwisom.micro

/**
 * Decides whether the phone's mute state has to be reported to the client.
 *
 * The receive loop checks this between packets, on local changes and at [nextReportAtMs]:
 *
 *  - a **change** is reported [repeats] times, [repeatMs] apart, so one lost datagram cannot leave
 *    the ends disagreeing until the next toggle;
 *  - every new session starts with a report, even if the state is unchanged. Both states are
 *    repeated every [keepaliveMs] so losing the entire change burst cannot leave the PC muted;
 *  - a **command** that changes nothing is answered anyway, at most one such answer per [repeatMs].
 *    this lets the desktop clear a pending command before the next keepalive.
 *
 * Independent of AudioRecord, including capture failure and standby.
 */
class MuteReporter(
    private val repeats: Int = DEFAULT_REPEATS,
    private val repeatMs: Long = DEFAULT_REPEAT_MS,
    private val keepaliveMs: Long = DEFAULT_KEEPALIVE_MS,
) {
    private var lastSent: MuteStatus? = null
    private var lastAtMs = 0L
    private var left = 0

    /** Read after due() has processed the current session, command and status. */
    internal val nextReportAtMs: Long
        get() = lastAtMs + if (left > 0) minOf(repeatMs, keepaliveMs) else keepaliveMs

    /**
     * True when a report of [muted] has to be sent on this pass. [commanded] says the client has sent
     * a mute command since the previous pass.
     */
    internal fun due(muted: MuteStatus, commanded: Boolean, nowMs: Long, newSession: Boolean = false): Boolean {
        if (newSession || muted != lastSent) {
            lastSent = muted
            left = repeats
            lastAtMs = nowMs - repeatMs // due on this pass
        }
        if (commanded && left == 0) left = 1
        if (nowMs < nextReportAtMs) return false
        if (left > 0) left--
        lastAtMs = nowMs
        return true
    }

    companion object {
        const val DEFAULT_REPEATS = 4
        const val DEFAULT_REPEAT_MS = 250L
        const val DEFAULT_KEEPALIVE_MS = 500L
    }
}
