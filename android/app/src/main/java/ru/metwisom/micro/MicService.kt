package ru.metwisom.micro

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioRecordingConfiguration
import android.media.AudioRouting
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.util.Base64
import android.util.Log
import java.net.InetSocketAddress
import java.nio.ByteBuffer
import java.security.MessageDigest
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * Foreground service that captures the mic and streams Opus frames to the desktop client over UDP.
 * Lives independently of the UI so the bridge keeps running with the screen off.
 *
 * Threads and ownership:
 *  - `mic-rx` owns every session/endpoint mutation (HELO, CT, timeouts, re-key, device removal). Other
 *    threads request rekey or removal. Revocation also closes the transmission gate immediately.
 *    The capture thread only reads the target and checks it again immediately before sending.
 *  - `mic-tx` (capture → encode → encrypt → send) owns the recorder and encoder.
 *  - Pairing state is guarded by [pairLock] because the rx thread and the UI (Allow/Deny) both touch it.
 */
class MicService : Service() {

    private val running = AtomicBoolean(false)
    private val mainHandler = Handler(Looper.getMainLooper())
    private val captureSignal = Object()
    private val restartCapture = Runnable { captureStop = true; signalCapture() }
    @Volatile private var activeRecord: AudioRecord? = null
    private val pairLock = Any()           // rx thread + UI thread share the pairing state
    @Volatile private var captureStop = false
    @Volatile private var socket: UdpPort? = null
    private var captureThread: Thread? = null
    private var receiverThread: Thread? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var renewWakeAt = 0L
    private var multicastLock: WifiManager.MulticastLock? = null

    @Volatile private var endpoint: InetSocketAddress? = null
    @Volatile private var lastClientSeen: Long = 0L          // SystemClock.elapsedRealtime()
    // True once the current audio target proved it holds the session key (sent a valid encrypted CT).
    // A confirmed live endpoint can move only on its owner's fresh authenticated handshake.
    @Volatile private var clientConfirmed: Boolean = false
    @Volatile private var crypto: CryptoSession? = null
    @Volatile private var cryptoUuid: String = ""
    @Volatile private var cryptoClientEph: String = ""
    @Volatile private var keysBody: String? = null          // "KEYS|<salt>|<serverEphPub>" of the live session
    private val removals = ConcurrentLinkedQueue<String>()
    private val rekey = AtomicReference<CryptoSession?>()
    // HELO-auth keys (static×static DH → HKDF) cached per uuid, keyed by the pinned identity they were
    // derived from so a re-pair re-derives. rx thread only; wiped on shutdown after both loops joined.
    private val heloKeys = LinkedHashMap<String, Pair<ByteArray, ByteArray>>()
    /**
     * Last `KEYS` datagram sent per uuid, so a repeated HELO is answered with the same bytes rather
     * than a freshly computed tag (see [HeloReplyCache]). rx thread only.
     */
    private val heloReplies = HeloReplyCache()
    @Volatile private var targetLossPct: Int = 0            // reported by the client
    private val muteReporter = MuteReporter()
    private var reportedSession: CryptoSession? = null
    private var muteCommanded = false
    @Volatile private var legacyUnmute = false
    private val pairNotifier = PairingNotifier(PAIR_NOTIF_MIN_MS, SessionPolicy.PAIR_MAX_MS)

    // In-flight SAS pairing (one client at a time). All access under [pairLock].
    private var pairUuid: String? = null
    private var pairRound = Any()
    private var pairCommit: ByteArray? = null
    private var pairClientPub: ByteArray? = null
    private var pairName: String = ""
    private var pairIp: String = ""
    private var pairCode: String = ""
    private var pairProgressAt: Long = 0L
    private var pairConfirmed = false   // PK seen: the desktop verified the SAS matched
    private var pairAllowed = false     // the user tapped Allow on the phone
    private var pairAccessRevision: Any? = null
    private var pairNotifAt: Long = 0L  // when the pairing heads-up was last posted (it auto-expires)
    private var pairOpenedAt: Long = 0L // when the current pairing slot was opened (bounds its life)
    private var pairLastOpenedAt: Long = 0L // when the slot last changed hands (bounds the churn)

    @Volatile private var notifKey: String = ""             // last rendered FGS notification variant
    // Keep an old worker's final updates out of a newly started service.
    @Volatile private var isClientConnected = false
    @Volatile private var connectedName = ""
    @Volatile private var activeInput = ""
    private val muteState get() = (application as App).mute
    private val muted get() = muteState.blocked
    @Volatile private var lastError = 0
    @Volatile private var spectrum: MeterFrame? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent == null) {
            // Only reachable if the system revived us after process death. A microphone foreground
            // service may not be (re)started from the background on Android 14+, and MainActivity
            // auto-starts the bridge on launch anyway — bow out instead of crashing in startForeground().
            stopSelf(startId)
            return START_NOT_STICKY
        }
        when (intent.action) {
            ACTION_STOP -> {
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_RESTART_CAPTURE -> {
                // Apply new capture settings (source / input device) without rebinding the socket.
                // Delivering this intent *creates* the service if it was not running, so a stopped
                // service must stop itself again rather than linger at service priority.
                if (running.get()) {
                    mainHandler.removeCallbacks(restartCapture)
                    mainHandler.postDelayed(restartCapture, 150)
                } else stopSelf(startId)
                return START_NOT_STICKY
            }
        }
        if (running.compareAndSet(false, true)) {
            instance = this
            startupError = 0
            lastError = 0
            if (!startForegroundSafely()) { failStart(ERR_FOREGROUND); return START_NOT_STICKY }
            setStreamingLocks(streaming = false) // idle: answer discovery with the screen off, no CPU lock
            if (!start()) { failStart(ERR_PORT); return START_NOT_STICKY }
            isRunning = true
            refreshNotification()
        }
        return START_NOT_STICKY
    }

    /** Startup failed after `running` was claimed: undo it, record why for the UI, and stop. */
    private fun failStart(code: Int) {
        startupError = code
        running.set(false)
        isRunning = false
        instance = null
        releaseLocks()
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    private fun startForegroundSafely(): Boolean = try {
        createChannels()
        val notif = buildNotification()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
        } else {
            startForeground(NOTIF_ID, notif)
        }
        true
    } catch (e: Exception) {
        // ForegroundServiceStartNotAllowedException / SecurityException on 12+ when the app is in the
        // background or lacks the mic permission at this instant.
        Log.e(TAG, "startForeground failed", e)
        false
    }

    private fun start(): Boolean {
        val sock = try {
            UdpPort(InetSocketAddress(AudioProtocol.PORT))
        } catch (e: Exception) {
            Log.e(TAG, "bind ${AudioProtocol.PORT} failed", e)
            return false
        }
        socket = sock
        receiverThread = Thread({ receiveLoop(sock) }, "mic-rx").apply { start() }
        // One owner even across a fast service stop/start. The old route is released first.
        captureThread = Thread({ synchronized(captureOwner) { captureLoop(sock) } }, "mic-tx").apply { start() }
        return true
    }

    // --- Receive loop (owns session state) ---------------------------------------------------------

    private fun receiveLoop(sock: UdpPort) {
        android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_AUDIO)
        val buf = ByteArray(2048)   // ≥ MTU: a HELO with a long UTF-8 device name must not truncate
        val input = ByteBuffer.wrap(buf)
        val ctx = applicationContext
        var lastDiscoveryReply = 0L
        var retryMs = 0L
        while (running.get()) {
            try {
                expireClient()
                reportMute(sock)
                val timeout = synchronized(pairLock) {
                    SessionPolicy.receiveTimeoutMs(
                        nowMs = SystemClock.elapsedRealtime(),
                        lastSeenMs = if (endpoint != null) lastClientSeen else null,
                        reportAtMs = muteReporter.nextReportAtMs,
                        renewWakeAtMs = renewWakeAt,
                        pairOpenedMs = if (pairUuid != null) pairOpenedAt else null,
                        pairProgressMs = pairProgressAt,
                    )
                }
                val peer = sock.receive(input, timeout)
                retryMs = 0L
                if (!running.get()) break
                // A packet arriving at the deadline cannot revive the old session.
                expireClient()
                synchronized(pairLock) { if (running.get()) expirePairing() }
                if (peer == null) continue
                val len = input.position()
                // Authenticated control is binary — handle it from raw bytes before the lossy UTF-8
                // decode below would mangle the counter/ciphertext.
                if (len >= 7 && buf[0] == 'C'.code.toByte() && buf[1] == 'T'.code.toByte() && buf[2] == '|'.code.toByte()) {
                    handleControl(sock, buf, len, peer)
                    continue
                }
                val text = String(buf, 0, len, Charsets.UTF_8)
                when {
                    text.startsWith("PC|") -> synchronized(pairLock) { if (running.get()) handlePairCommit(sock, peer, text, ctx) }
                    text.startsWith("PR|") -> synchronized(pairLock) { if (running.get()) handlePairReveal(sock, peer, text, ctx) }
                    text.startsWith("PK|") -> synchronized(pairLock) { if (running.get()) handlePairConfirm(sock, peer, text, ctx) }
                    text.startsWith("HELO|") -> handleSession(sock, peer, text, ctx)
                    text == AudioProtocol.DISCOVERY_PROBE -> {
                        // Reply at most ~10/s total: caps using the phone as a UDP reflector under a
                        // spoofed-source flood (the reply is larger than the probe). A real client
                        // broadcasts only every 5 s, so discovery is unaffected.
                        val nowMs = SystemClock.elapsedRealtime()
                        if (nowMs - lastDiscoveryReply >= 100) {
                            lastDiscoveryReply = nowMs
                            // Opaque per-install dedup id (NOT the identity key — discovery answers any
                            // unauthenticated prober). Pinning still uses the real key revealed at pairing.
                            val sid = Identity.discoveryId(ctx)
                            val reply = "${AudioProtocol.ANNOUNCE_PREFIX}${AudioProtocol.PORT}|${Build.MODEL.replace('|', ' ')}|$sid"
                                .toByteArray(Charsets.UTF_8)
                            sock.send(reply, peer)
                        }
                    }
                }
            } catch (e: Identity.Unavailable) {
                // Transient Keystore failure. The client retries every second and the identity caches on
                // first success, so this self-heals; just don't spam the log.
                Log.w(TAG, "identity temporarily unavailable, will retry: ${e.message}")
            } catch (e: Exception) {
                if (!running.get()) break
                // A failed selector must not spin on the audio-priority receiver.
                if (retryMs == 0L) Log.w(TAG, "rx error", e)
                retryMs = (retryMs * 2).coerceIn(10L, 250L)
                SystemClock.sleep(retryMs)
            }
        }
    }

    /** Independent of capture and its restart backoff. Called before dispatch and on local changes or deadlines. */
    private fun expireClient() {
        while (true) {
            val uuid = removals.poll() ?: break
            if (cryptoUuid == uuid) resetClient()
            heloKeys.remove(uuid)?.second?.fill(0)
            heloReplies.forget(uuid)
            synchronized(pairLock) { if (pairUuid == uuid) clearPairing() }
        }
        val cs = crypto ?: return
        if (rekey.getAndSet(null) === cs || !AuthStore.access.allowed(cryptoUuid) ||
            !SessionPolicy.clientLive(SystemClock.elapsedRealtime(), lastClientSeen, AudioProtocol.CLIENT_TIMEOUT_MS)
        ) resetClient()
    }

    private fun reportMute(sock: UdpPort) {
        val cs = crypto ?: return
        val ep = endpoint ?: return
        if (SystemClock.elapsedRealtime() >= renewWakeAt) setStreamingLocks(streaming = true)
        val status = muteState.status
        if (muteReporter.due(status, muteCommanded, SystemClock.elapsedRealtime(), reportedSession !== cs)) {
            sendCtl(sock, ep, cs.muteSync.report(status), cs)
            reportedSession = cs
        }
        muteCommanded = false
        if (!status.blocked) legacyUnmute = false
    }

    // --- Pairing (SAS with commitment; the phone authorizes with Allow) ----------------------------
    // All three handlers run under pairLock.

    private fun clearPairing() {
        pairUuid = null; pairCommit = null; pairClientPub = null; pairName = ""; pairIp = ""; pairCode = ""
        pairConfirmed = false; pairAllowed = false; pairOpenedAt = 0L
        pairNotifier.reset()
        AuthStore.clearPending()
        if (pairNotifAt != 0L) cancelPairingNotification()
        pairNotifAt = 0L
    }

    private fun expirePairing() {
        if (pairUuid != null && !SessionPolicy.pairLive(pairProgressAt, pairOpenedAt, SystemClock.elapsedRealtime())) {
            clearPairing()
        }
    }

    // PC|uuid|name|H(clientPub‖nonce) — client commits, server reveals its long-term pub.
    private fun handlePairCommit(sock: UdpPort, peer: InetSocketAddress, text: String, ctx: Context) {
        val p = text.split("|")
        val uuid = p.getOrNull(1)?.trim().orEmpty()
        if (uuid.isEmpty()) return
        val name = p.getOrNull(2)?.trim().takeUnless { it.isNullOrEmpty() } ?: (peer.address.hostAddress ?: "?")
        if (AuthStore.isDenied(uuid)) {
            // Deny refuses a *pairing*. A desktop that is already pinned and approved still needs `PS`
            // to learn which phone it reached before it can send its authenticated HELO; answering
            // AUTH:DENIED here left it knocking forever. That mattered because the uuid travels in
            // plaintext: a LAN host could raise a prompt under a trusted uuid, and the user tapping
            // Deny — the right reaction — locked their own desktop out until the service restarted.
            // `PS` is public and touches no pairing state, so it is safe to send.
            val trusted = AuthStore.pinnedPub(ctx, uuid) != null && AuthStore.isApproved(ctx, uuid)
            if (trusted) reply(sock, "PS|" + Base64.encodeToString(Identity.pub(ctx), Base64.NO_WRAP), peer)
            else reply(sock, AudioProtocol.AUTH_DENIED, peer)
            return
        }
        val commit = try { Base64.decode(p.getOrNull(3)?.trim().orEmpty(), Base64.DEFAULT) } catch (_: Exception) { null }
        if (commit == null || commit.size != 32) return
        // May throw Identity.Unavailable — before any state is touched.
        val ps = "PS|" + Base64.encodeToString(Identity.pub(ctx), Base64.NO_WRAP)

        // `PC` is unauthenticated plaintext. Every sender gets `PS` (the identity is public, and a paired
        // desktop needs it to learn which phone answered), but only one uuid at a time holds the pairing
        // slot: a *different* uuid can't interrupt an in-flight pairing (anti-hijack / anti-dialog-spam);
        // the same uuid restarts its round after a wrong code to rotate to a fresh SAS.
        val now = SystemClock.elapsedRealtime()
        when (SessionPolicy.pairCommit(
            pairUuid, pairProgressAt, pairOpenedAt, now, SessionPolicy.PAIR_IDLE_MS, SessionPolicy.PAIR_MAX_MS, uuid,
        )) {
            SessionPolicy.CommitDecision.REVEAL_ONLY -> { reply(sock, ps, peer); return }
            SessionPolicy.CommitDecision.FRESH -> {
                // Bound how often the slot may change hands. The cool-down this replaces was keyed
                // on the uuid, which the sender picks, so rotating it defeated the bar outright.
                if (!SessionPolicy.mayOpenSlot(now, pairLastOpenedAt, PAIR_SLOT_OPEN_GAP_MS)) {
                    reply(sock, ps, peer); return
                }
                clearPairing(); pairOpenedAt = now; pairLastOpenedAt = now
            }
            SessionPolicy.CommitDecision.RESTART_SAME -> {
                if (pairCommit.contentEquals(commit)) {
                    // A keepalive must not revoke a decision or rotate the dialog token.
                    pairProgressAt = now
                    reply(sock, ps, peer)
                    return
                }
                // Keep the previous key solely for revealAccepted. Await a new PR before any PK.
                AuthStore.clearPending()
                pairNotifier.reset()
                if (pairNotifAt != 0L) cancelPairingNotification()
            }
        }
        pairRound = Any()
        pairAccessRevision = AuthStore.access.revision(uuid)
        pairCode = ""
        pairUuid = uuid
        pairCommit = commit
        pairName = name
        pairIp = peer.address.hostAddress ?: "?"
        pairProgressAt = now
        pairConfirmed = false // the code changes with the nonce → any earlier decision is void
        pairAllowed = false
        reply(sock, ps, peer)
    }

    // PR|uuid|clientPub|nonce — client reveals; verify against the commit, then show the SAS on the phone.
    private fun handlePairReveal(sock: UdpPort, peer: InetSocketAddress, text: String, ctx: Context) {
        val p = text.split("|")
        val uuid = p.getOrNull(1)?.trim().orEmpty()
        if (uuid.isEmpty()) return
        if (AuthStore.isDenied(uuid)) {
            reply(sock, AudioProtocol.AUTH_DENIED, peer)
            if (uuid == pairUuid) { clearPairing(); cancelPairingNotification() }
            return
        }
        if (uuid != pairUuid || pairAllowed) return
        val commit = pairCommit ?: return
        val clientPub = try { Base64.decode(p.getOrNull(2)?.trim().orEmpty(), Base64.DEFAULT) } catch (_: Exception) { null }
        if (clientPub == null || clientPub.size != 32) return
        val clientNonce = try { Base64.decode(p.getOrNull(3)?.trim().orEmpty(), Base64.DEFAULT) } catch (_: Exception) { null }
        if (clientNonce == null || clientNonce.size != 16) return
        if (!CryptoSession.sha256(clientPub + clientNonce).contentEquals(commit)) return  // commitment violation
        if (!SessionPolicy.revealAccepted(pairClientPub, clientPub)) return              // key substitution

        val code = CryptoSession.sas(clientPub, Identity.pub(ctx), clientNonce) // may throw Unavailable
        pairClientPub = clientPub
        pairCode = code
        pairIp = peer.address.hostAddress ?: "?"
        pairProgressAt = SystemClock.elapsedRealtime()
        val req = PendingReq(uuid, pairIp, pairName, code, pairConfirmed, pairRound)
        // A rotation on this slot keeps its original notification rate limit.
        val visible = pairNotifAt != 0L
        val changed = AuthStore.requestPending(req)
        val sinceNotif = SystemClock.elapsedRealtime() - pairNotifAt
        if (!AuthStore.isDismissed(req) && pairNotifier.onReveal(changed, visible, sinceNotif)) showPairingNotification(req)
    }

    // PK|uuid[|commit] — new desktops echo the PC commitment to identify the verified round.
    private fun handlePairConfirm(sock: UdpPort, peer: InetSocketAddress, text: String, ctx: Context) {
        val p = text.split("|")
        val uuid = p.getOrNull(1)?.trim().orEmpty()
        if (uuid.isEmpty()) return
        if (AuthStore.isDenied(uuid)) { reply(sock, AudioProtocol.AUTH_DENIED, peer); return }
        val inFlight = uuid == pairUuid
        if (inFlight) {
            val echoed = p.getOrNull(2)?.let {
                try { Base64.decode(it, Base64.DEFAULT) } catch (_: IllegalArgumentException) { return }
            }
            if (!SessionPolicy.matchesConfirmation(pairCommit, echoed)) return
        }
        // After approval the slot is cleared. A lost PA can still be recovered by the next PK.
        val trusted = AuthStore.pinnedPub(ctx, uuid) != null && AuthStore.isApproved(ctx, uuid)
        val revealed = pairClientPub != null && pairCode.isNotEmpty()
        when (SessionPolicy.pairConfirm(inFlight, revealed, pairAllowed, trusted)) {
            SessionPolicy.ConfirmDecision.IGNORE -> return
            SessionPolicy.ConfirmDecision.ALREADY_PAIRED -> { reply(sock, AudioProtocol.PAIR_APPROVED, peer); return }
            SessionPolicy.ConfirmDecision.PENDING -> {
                pairConfirmed = true
                val now = SystemClock.elapsedRealtime()
                pairProgressAt = now
                val req = PendingReq(uuid, pairIp, pairName, pairCode, true, pairRound)
                // A PC→PR→PK loop with one commit flips `confirmed` on every lap, so posting on the
                // flip alone was an unthrottled heads-up per three packets — see PairingNotifier for
                // how the flip is held to the gap without being dropped.
                val changed = AuthStore.markConfirmed(req)
                if (!AuthStore.isDismissed(req) && pairNotifier.onConfirm(changed, now - pairNotifAt)) {
                    showPairingNotification(req)
                }
                reply(sock, AudioProtocol.AUTH_PENDING, peer)
            }
            SessionPolicy.ConfirmDecision.COMPLETE -> {
                pairConfirmed = true
                if (completePairing(ctx, uuid, pairClientPub!!)) reply(sock, AudioProtocol.PAIR_APPROVED, peer)
            }
        }
    }

    /** Both parties agreed (desktop: code matched; phone: Allow) → pin the key and trust the uuid. */
    private fun completePairing(ctx: Context, uuid: String, clientPub: ByteArray): Boolean {
        if (cryptoUuid == uuid) resetClient()
        val approved = try {
            AuthStore.approve(ctx, uuid, pairName, clientPub, pairAccessRevision)
        } catch (e: Exception) {
            Log.e(TAG, "Failed to commit pairing", e)
            false
        }
        if (!approved) mainHandler.post {
            android.widget.Toast.makeText(this, R.string.pair_failed, android.widget.Toast.LENGTH_LONG).show()
        }
        // Cached replies may belong to a prior key. The durable per-key counter
        // still protects a re-pair with the same identity.
        heloReplies.forget(uuid)
        clearPairing()
        return approved
    }

    /** A stale dialog can never accept, reject or hide a later round for the same computer. */
    private fun decide(req: PendingReq, choice: PairChoice) = synchronized(pairLock) {
        expirePairing()
        val current = AuthStore.pendingFresh()
        if (!running.get() || req != current || req.uuid != pairUuid || req.round !== pairRound) return@synchronized
        when (choice) {
            PairChoice.ALLOW -> {
                if (!SessionPolicy.mayAllow(req, current, pairRound, pairConfirmed)) return@synchronized
                // The next PK commits the decision on the receiver thread while the round is live.
                pairAllowed = true
                AuthStore.clearPending()
                cancelPairingNotification()
            }
            PairChoice.DENY -> {
                AuthStore.deny(req.uuid)
                clearPairing()
            }
            PairChoice.LATER -> {
                AuthStore.dismissPending()
                cancelPairingNotification()
            }
        }
    }

    // --- Session --------------------------------------------------------------------------------

    // HELO|uuid|name|<clientEphPub>|<ctr>|<tag> — a paired device opens/keeps a session.
    private fun handleSession(sock: UdpPort, peer: InetSocketAddress, text: String, ctx: Context) {
        val p = text.split("|")
        val uuid = p.getOrNull(1)?.trim().orEmpty()
        if (uuid.isEmpty()) return
        val name = p.getOrNull(2)?.trim().takeUnless { it.isNullOrEmpty() } ?: (peer.address.hostAddress ?: "?")
        val ephB64 = p.getOrNull(3)?.trim().orEmpty()
        val clientEph = try { Base64.decode(ephB64, Base64.DEFAULT) } catch (_: Exception) { null }
        if (clientEph == null || clientEph.size != 32) return

        // No session-denial check here: a denial answers an unauthenticated *pairing attempt* for a
        // uuid (PC/PR/PK). A HELO that verifies under the pinned identity below is the genuine paired
        // device, which a LAN host spoofing a pairing prompt for its uuid must not be able to lock out;
        // revoking a trusted device is done by deleting it in Settings.
        val pinned = AuthStore.pinnedPub(ctx, uuid)
        if (pinned == null || !AuthStore.isApproved(ctx, uuid)) {
            reply(sock, AudioProtocol.REPAIR, peer)
            return
        }

        // Authenticate the HELO before it can do anything. The tag is keyed by the static×static DH of
        // the two pinned identities, so only the genuine paired client can produce it. AAD = the packet
        // prefix (everything up to the trailing `|<tag>`), re-encoded as UTF-8 exactly as the client
        // signed it (the device name may be non-ASCII).
        val ctrBytes = try { Base64.decode(p.getOrNull(4)?.trim().orEmpty(), Base64.DEFAULT) } catch (_: Exception) { null }
        val mac = try { Base64.decode(p.getOrNull(5)?.trim().orEmpty(), Base64.DEFAULT) } catch (_: Exception) { null }
        if (ctrBytes == null || ctrBytes.size != 8 || mac == null || mac.size != 16) return
        var ctr = 0L
        for (b in ctrBytes) ctr = (ctr shl 8) or (b.toLong() and 0xff)
        val aad = text.substringBeforeLast("|").toByteArray(Charsets.UTF_8)
        val key = heloKeyFor(ctx, uuid, pinned)
        if (!MessageDigest.isEqual(CryptoSession.heloTag(key, ctr, aad), mac)) return  // forged / wrong identity
        // Before anything else: may this counter be tagged at all? HeloReplyCache is the authority,
        // because the question is not "is this counter new" but "have we ever put a Poly1305 tag
        // under this (HELO-auth key, counter)". Those differ whenever the disk mark has regressed.
        val decision = heloReplies.decide(uuid, ctr, SystemClock.elapsedRealtime())
        if (decision is HeloReply.Replay) {
            if (cryptoUuid != uuid || crypto == null) return // no stale KEYS after expiry
            // The genuine client asking again because our KEYS went missing. Answer with the stored
            // bytes and bind nothing: staying silent here let an on-path relay that won the endpoint
            // with its own copy of the same HELO keep it, since the real client could never be
            // answered. No tag is computed, so no nonce can repeat.
            reply(sock, decision.datagram, peer)
            return
        }
        if (decision is HeloReply.Ignore) {
            Log.w(TAG, "HELO for $uuid at $ctr is superseded or rate-limited; not answering")
            return
        }

        // Never answer using a counter whose durable reservation failed. The
        // storage layer checks the prior mark even if the cache was evicted.
        try {
            if (!AuthStore.reserveHelo(ctx, uuid, pinned, ctr)) return
        } catch (e: Exception) {
            Log.e(TAG, "Could not persist HELO counter", e)
            lastError = ERR_STORAGE
            refreshNotification()
            return
        }
        if (lastError == ERR_STORAGE) { lastError = 0; refreshNotification() }
        expireClient()
        if (!AuthStore.access.allowed(uuid)) return
        val nowMs = SystemClock.elapsedRealtime()

        // Never let a HELO move a confirmed, recently-live *other* client off its endpoint — that
        // transition requires the bound client's own authenticated HELO with a fresh ephemeral
        // (restart / new port). Anyone else is
        // told BUSY so it doesn't mistake silence for a forgotten pairing.
        val ep = endpoint
        val sameEndpoint = ep == peer
        val confirmedLive = clientConfirmed && SessionPolicy.clientLive(nowMs, lastClientSeen, AudioProtocol.CLIENT_TIMEOUT_MS)
        val mayBind = SessionPolicy.heloMayBind(ep != null, sameEndpoint, confirmedLive) ||
            SessionPolicy.sameClientRekey(uuid, cryptoUuid, ephB64, cryptoClientEph)
        if (!mayBind) {
            reply(sock, AudioProtocol.BUSY, peer)
            return
        }

        // (Re)derive when there's no session yet, the client changed, or its ephemeral changed. The
        // session owns its seq and control counters, so publishing it is one write — nothing can
        // observe a new key with stale counters, and the capture thread always numbers a frame from
        // the very object it encrypts it with.
        if (crypto == null || cryptoUuid != uuid || cryptoClientEph != ephB64) {
            val setup = try {
                CryptoSession.forServer(Identity.secret(ctx), pinned, clientEph)
            } catch (e: IllegalStateException) {
                if (e is Identity.Unavailable) throw e
                Log.w(TAG, "HELO from $uuid carried a non-contributory ephemeral, dropped")
                return
            }
            // Invalidate the old target before exposing a different owner to the send gate.
            crypto = null
            keysBody = "KEYS|${setup.saltB64}|${setup.serverEphB64}"
            cryptoUuid = uuid
            cryptoClientEph = ephB64
            clientConfirmed = false
            legacyUnmute = false
            targetLossPct = 0
            crypto = setup.session
        }

        if (!sameEndpoint) clientConfirmed = false // a new endpoint must re-prove via CT
        lastClientSeen = nowMs                     // before the endpoint: never publish a stale-looking one
        endpoint = peer
        connectedName = name
        if (!isClientConnected) signalCapture()
        isClientConnected = true
        refreshNotification()
        // KEYS is authenticated per HELO: tag over "KEYS|salt|eph|ctr" under the HELO-auth key, nonce
        // byte0 = NONCE_KEYS with *this* HELO's counter (unique — the counter strictly advances), so a
        // LAN host can neither forge a KEYS to burn client CPU nor displace a genuine re-key.
        sendKeys(sock, peer, key, ctr, ctrBytes, uuid)
    }

    /**
     * Answer one authenticated HELO with the live session's `KEYS`, tagged under the HELO-auth key
     * with *this* HELO's counter. Pure reply: it binds nothing, so it is safe to call for a repeated
     * counter as well as a fresh one.
     */
    private fun sendKeys(
        sock: UdpPort,
        peer: InetSocketAddress,
        key: ByteArray,
        ctr: Long,
        ctrBytes: ByteArray,
        uuid: String,
    ) {
        val body = keysBody ?: return
        val signed = "$body|${Base64.encodeToString(ctrBytes, Base64.NO_WRAP)}"
        val tag = CryptoSession.keysTag(key, ctr, signed.toByteArray(Charsets.UTF_8))
        val datagram = "$signed|${Base64.encodeToString(tag, Base64.NO_WRAP)}"
        // Stored so an exact repeat of this counter replays these bytes instead of tagging again.
        heloReplies.remember(uuid, ctr, datagram, SystemClock.elapsedRealtime())
        reply(sock, datagram, peer)
    }

    /** rx thread only. */
    private fun resetClient() {
        endpoint = null
        clientConfirmed = false
        crypto = null
        cryptoUuid = ""
        cryptoClientEph = ""
        keysBody = null
        reportedSession = null
        muteCommanded = false
        legacyUnmute = false
        if (isClientConnected) {
            isClientConnected = false
            setStreamingLocks(streaming = false)
            refreshNotification()
        }
    }

    /** HELO-auth key for [uuid], cached and re-derived only when the pinned identity actually changes. */
    private fun heloKeyFor(ctx: Context, uuid: String, pinned: ByteArray): ByteArray {
        heloKeys[uuid]?.let { (pub, key) -> if (pinned.contentEquals(pub)) return key }
        val k = CryptoSession.heloKey(Identity.secret(ctx), pinned)
        if (heloKeys.size >= HELO_CACHE_MAX) {
            val eldest = heloKeys.keys.first()
            heloKeys.remove(eldest)?.let { java.util.Arrays.fill(it.second, 0) }
        }
        heloKeys[uuid] = pinned.copyOf() to k
        return k
    }

    private fun reply(sock: UdpPort, text: String, peer: InetSocketAddress) {
        val bytes = text.toByteArray(Charsets.UTF_8)
        try { sock.send(bytes, peer) } catch (_: Exception) {}
    }

    // Authenticated control from the client: "CT|" + counter(4 BE) + sealed [type, payload…]. A valid
    // CT proves the sender holds the session key and confirms an unconfirmed target.
    private fun handleControl(sock: UdpPort, buf: ByteArray, len: Int, peer: InetSocketAddress) {
        val cs = crypto ?: return
        val ctr = ((buf[3].toInt() and 0xff) shl 24) or ((buf[4].toInt() and 0xff) shl 16) or
            ((buf[5].toInt() and 0xff) shl 8) or (buf[6].toInt() and 0xff)
        if (!cs.recvCtrFresh(ctr)) return // replay / out-of-order
        val pt = cs.openControl(AudioProtocol.DIR_C2S, ctr, buf, 7, len - 7) ?: return

        // A live target cannot move on a CT replay. An expired target must perform a new HELO.
        val now = SystemClock.elapsedRealtime()
        val ep = endpoint
        if (!AuthStore.access.allowed(cryptoUuid) ||
            !SessionPolicy.clientLive(now, lastClientSeen, AudioProtocol.CLIENT_TIMEOUT_MS)
        ) {
            resetClient()
            return
        }
        val sameEndpoint = ep == peer
        if (!SessionPolicy.ctMayBind(clientConfirmed, sameEndpoint)) return

        cs.commitRecvCtr(ctr)
        lastClientSeen = now
        endpoint = peer
        clientConfirmed = true
        if (pt.isEmpty()) return
        when (pt[0].toInt()) {
            AudioProtocol.CT_MUTE -> if (cs.muteSync.command(pt, muteState)) {
                muteCommanded = true
                legacyUnmute = pt.size == 2 && pt[1].toInt() == 0 && muted
            }
            AudioProtocol.CT_BYE -> {
                // A verified, deliberate disconnect needs no warm recorder for network recovery.
                resetClient()
                captureStop = true
                signalCapture()
            }
            AudioProtocol.CT_LOSS -> if (pt.size >= 2) targetLossPct = (pt[1].toInt() and 0xff).coerceIn(0, 100)
            AudioProtocol.CT_PING -> if (pt.size >= 9) {
                // Echo the token back, authenticated, as PONG — the client's RTT can't be spoofed, and the
                // PONG doubles as the client's liveness signal while muted / silent.
                val pong = ByteArray(9)
                pong[0] = AudioProtocol.CT_PONG.toByte()
                System.arraycopy(pt, 1, pong, 1, 8)
                sendCtl(sock, peer, pong, cs)
            }
        }
    }

    // Seal a typed control message under the session key and send it (server → client).
    private fun sendCtl(sock: UdpPort, peer: InetSocketAddress, body: ByteArray, cs: CryptoSession) {
        if (!running.get() || cs !== crypto) return
        val ctr = cs.nextSendCtr()
        val sealed = try { cs.sealControl(AudioProtocol.DIR_S2C, ctr, body) } catch (_: Exception) { return }
        val pkt = ByteArray(7 + sealed.size)
        pkt[0] = 'C'.code.toByte(); pkt[1] = 'T'.code.toByte(); pkt[2] = '|'.code.toByte()
        pkt[3] = (ctr ushr 24).toByte(); pkt[4] = (ctr ushr 16).toByte()
        pkt[5] = (ctr ushr 8).toByte(); pkt[6] = ctr.toByte()
        System.arraycopy(sealed, 0, pkt, 7, sealed.size)
        AuthStore.access.send(cryptoUuid) {
            try { sock.send(pkt, peer) } catch (_: Exception) {}
        }
    }

    // --- Capture ---------------------------------------------------------------------------------

    /** Owns the capture thread: runs [runCapture] and rebuilds it with backoff after a hard audio error. */
    private fun captureLoop(sock: UdpPort) {
        // Audio-urgent scheduling → minimal timing jitter on the capture→encode→send loop, so the
        // client can run a smaller jitter buffer (lower end-to-end latency) without underruns.
        android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_AUDIO)
        var backoffMs = 1000L
        while (running.get()) {
            captureStop = false
            if (endpoint == null || muted || AppSettings.inputSelection(applicationContext).pending) {
                if (lastError == ERR_ROUTE || lastError == ERR_CAPTURE) {
                    lastError = 0
                    refreshNotification()
                }
                // No polling while idle. The predicate under the monitor prevents lost wakeups.
                synchronized(captureSignal) {
                    while (running.get() && (endpoint == null || muted ||
                            AppSettings.inputSelection(applicationContext).pending)) captureSignal.wait()
                }
                continue
            }
            val clean = runCapture(sock)
            if (!running.get()) break
            if (clean || captureStop) {
                backoffMs = 1000L
                continue
            }
            if (lastError != ERR_ROUTE) lastError = ERR_CAPTURE
            refreshNotification()
            sleepQuiet(backoffMs)
            backoffMs = (backoffMs * 2).coerceAtMost(8000L)
        }
    }

    private fun signalCapture() {
        synchronized(captureSignal) { captureSignal.notifyAll() }
    }

    /** A settings change or stop can interrupt backoff immediately. */
    private fun sleepQuiet(ms: Long) {
        synchronized(captureSignal) {
            if (running.get() && !captureStop && !muted && endpoint != null) captureSignal.wait(ms)
        }
    }

    /**
     * One capture session: build the recorder + encoder, then loop until stopped. Returns true on a
     * requested stop, false on a hard error (the caller retries with backoff). The recorder runs only
     * while a live client exists (plus a short grace). Muting releases the recorder immediately.
     */
    private fun runCapture(sock: UdpPort): Boolean {
        val ctx = applicationContext
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            mainHandler.post { if (running.get()) failStart(ERR_FOREGROUND) }
            return false
        }
        val minBuf = AudioRecord.getMinBufferSize(
            AudioProtocol.SAMPLE_RATE, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuf <= 0) { Log.e(TAG, "getMinBufferSize failed: $minBuf"); return false }
        // 2× the HAL minimum: one extra buffer of headroom against overruns when the thread is
        // preempted, at no cost to latency (we read 10 ms at a time regardless).
        val recBuf = maxOf(minBuf * 2, AudioProtocol.FRAME_SAMPLES * 2 * 4)

        val record = try {
            AudioRecord.Builder()
                .setAudioSource(AppSettings.audioSource(ctx))
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(AudioProtocol.SAMPLE_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
                        .build()
                )
                .setBufferSizeInBytes(recBuf)
                .build()
        } catch (e: Exception) {
            Log.e(TAG, "AudioRecord build failed", e)
            return false
        }
        if (record.state != AudioRecord.STATE_INITIALIZED) {
            Log.e(TAG, "AudioRecord init failed")
            record.release()
            return false
        }

        val am = getSystemService(Context.AUDIO_SERVICE) as AudioManager
        val pin = AppSettings.inputSelection(ctx).pin
        var wanted = pin.id
        var routeCleanup: (() -> Unit)? = null
        // Since Android 10 a higher-priority capture (a phone call, the assistant) does not fail
        // our AudioRecord — the OS just feeds it zeros. Without this the desktop receives perfectly
        // encoded silence and neither end reports anything wrong.
        val silenceCleanup = watchSilencing(am, record)

        // Low-latency mode forces CELT-only (RESTRICTED_LOWDELAY) — lowest delay, but no FEC.
        val lowLatency = AppSettings.lowLatency(ctx)
        val opusApp = if (lowLatency) OpusNative.APPLICATION_RESTRICTED_LOWDELAY else OpusNative.APPLICATION_VOIP
        val enc = OpusNative.create(
            AudioProtocol.SAMPLE_RATE, AudioProtocol.CHANNELS, opusApp, AudioProtocol.BITRATE, AudioProtocol.OPUS_COMPLEXITY
        )
        if (enc == 0L) {
            Log.e(TAG, "Opus encoder create failed")
            silenceCleanup()
            record.release()
            return false
        }
        val fecEnabled = AppSettings.fecEnabled(ctx) && !lowLatency
        OpusNative.setFec(enc, if (fecEnabled) 1 else 0)
        var appliedLoss = -1
        var encodedSession: CryptoSession? = null
        var encodedRevision = -1L
        var encodedRoute = -1L
        val meter = MeterCadence()

        // Rotate buffers so the meter can sample the published spectrum without blocking audio.
        val analyzer = Spectrum()
        val specBufs = Array(3) { MeterFrame(FloatArray(VU_BANDS)) }
        var specIdx = 0

        val pcm = ShortArray(AudioProtocol.FRAME_SAMPLES)
        val opusBuf = ByteArray(4000)                 // raw Opus payload
        val out = ByteArray(AUDIO_HDR + 4000 + 16)    // type + seq + encrypted payload (+ AEAD tag)
        // Keep one direct buffer for NIO instead of borrowing a temporary one per packet.
        val packet = ByteBuffer.allocateDirect(out.size)

        var recording = false
        var idleSince = -1L
        var routeStarted = 0L
        var routeCheckAt = 0L
        val pinned = if (pin.id == AppSettings.DEVICE_AUTO) null
            else PinnedFrames(maxOf(record.bufferSizeInFrames, recBuf / 2))
        val routeDirty = AtomicBoolean(true)
        val listener = AudioRouting.OnRoutingChangedListener { routeDirty.set(true) }
        var clean = true
        try {
            activeRecord = record
            record.addOnRoutingChangedListener(listener, mainHandler)
            while (running.get() && !captureStop) {
                val now = SystemClock.elapsedRealtime()
                val ep = endpoint
                val cs = crypto
                val status = muteState.status
                if (status.blocked) break
                val active = ep != null && cs != null &&
                    AuthStore.access.allowed(cryptoUuid) &&
                    SessionPolicy.clientLive(now, lastClientSeen, AudioProtocol.CLIENT_TIMEOUT_MS)
                if (!active) {
                    if (lastError == ERR_ROUTE) { lastError = 0; refreshNotification() }
                    spectrum = null
                    if (recording) {
                        if (idleSince < 0) idleSince = now
                        if (wanted != AppSettings.DEVICE_AUTO || now - idleSince >= AudioProtocol.IDLE_CAPTURE_STOP_MS) {
                            break
                        } else if (record.read(pcm, 0, pcm.size) < 0) {
                            // Dead recorder during the grace window → rebuild instead of spinning on it.
                            Log.e(TAG, "AudioRecord.read failed while idle"); clean = false; break
                        }
                    } else {
                        break
                    }
                    continue
                }
                idleSince = -1L
                if (!recording) {
                    val route = routeInput(am, record, pin)
                    routeCleanup = route?.release
                    if (routeCleanup == null) {
                        lastError = ERR_ROUTE
                        refreshNotification()
                        sleepQuiet(500)
                        continue
                    }
                    wanted = route.id
                    try { record.startRecording() } catch (e: Exception) { Log.e(TAG, "startRecording threw", e) }
                    if (record.recordingState != AudioRecord.RECORDSTATE_RECORDING) {
                        Log.e(TAG, "startRecording failed"); clean = false; break
                    }
                    recording = true
                    routeStarted = SystemClock.elapsedRealtime()
                    routeDirty.set(true)
                    if (lastError == ERR_CAPTURE) { lastError = 0; refreshNotification() }
                }

                // Adapt FEC strength + bitrate to the client-reported loss. The floor keeps LBRR coded
                // at 0 % reported loss (libopus disables in-band FEC entirely at loss 0); bitrate shedding
                // follows the raw report regardless of FEC.
                val reported = targetLossPct
                if (reported != appliedLoss) {
                    val want = SessionPolicy.encoderLossPct(reported, fecEnabled)
                    appliedLoss = reported
                    OpusNative.setPacketLoss(enc, want)
                    OpusNative.setBitrate(enc, SessionPolicy.bitrateFor(reported))
                }

                // Fill a full 10 ms frame (AudioRecord may return partial reads). A negative result is
                // a hard error (e.g. the pinned input device was unplugged → ERROR_DEAD_OBJECT).
                val matchedBefore = pinned == null || routedInput(record).matchesPin(pin, wanted)
                var off = 0
                var readErr = false
                while (off < pcm.size && running.get() && !captureStop) {
                    val n = record.read(pcm, off, pcm.size - off)
                    if (n < 0) { readErr = true; break }
                    if (n == 0) break
                    off += n
                }
                if (!running.get() || captureStop) break
                if (readErr) { Log.e(TAG, "AudioRecord.read failed"); clean = false; break }
                if (off < pcm.size) continue
                if (muteState.status !== status || !currentTarget(ep!!, cs!!)) continue

                // A main-thread routing callback can arrive late. For a pinned mic check both
                // sides of every read and discard queued PCM after any ambiguous transition.
                val readAt = SystemClock.elapsedRealtime()
                if (pinned != null) {
                    val matchedAfter = routedInput(record).matchesPin(pin, wanted)
                    if (!pinned.accept(matchedBefore, matchedAfter, routeDirty.getAndSet(false), off)) {
                        activeInput = ""
                        spectrum = null
                        if (readAt - routeStarted >= 3000L) {
                            lastError = ERR_ROUTE
                            refreshNotification()
                            clean = false
                            break
                        }
                        continue
                    }
                    activeInput = pin.product
                    routeStarted = readAt
                    if (lastError == ERR_ROUTE) { lastError = 0; refreshNotification() }
                } else if (routeDirty.getAndSet(false) || readAt >= routeCheckAt) {
                    activeInput = routedInput(record)?.productName?.toString().orEmpty()
                    routeCheckAt = readAt + 1000
                }

                // Near the 32-bit audio-nonce wrap → ask the rx thread for a fresh-key handshake (the
                // next HELO derives a new session whose seq starts at 0). Until it lands, frames
                // are skipped rather than ever reusing a nonce under this key.
                if (cs.seqNearWrap()) {
                    rekey.set(cs)
                    sock.wakeup()
                    continue
                }

                if (uiVisible && meter.due(pcm, readAt)) {
                    val target = specBufs[specIdx]
                    specIdx = (specIdx + 1) % specBufs.size
                    analyzer.compute(pcm, target.bands)
                    target.sampleMs = readAt
                    target.quiet = meter.quiet
                    spectrum = target
                }
                if (muteState.status !== status || routeDirty.get()) continue
                // A new receiver or a changed route must not inherit lookahead or in-band FEC.
                val routeGeneration = pinned?.generation ?: 0L
                if (encodedSession !== cs || encodedRevision != status.revision || encodedRoute != routeGeneration) {
                    if (encodedSession != null && !OpusNative.reset(enc)) { clean = false; break }
                    encodedSession = cs
                    encodedRevision = status.revision
                    encodedRoute = routeGeneration
                }
                sendAudioFrame(sock, cs, enc, pcm, opusBuf, out, packet, ep, status, routeDirty)
            }
        } finally {
            activeRecord = null
            spectrum = null
            activeInput = ""
            record.removeOnRoutingChangedListener(listener)
            try { if (recording) record.stop() } catch (_: Exception) {}
            record.release()
            silenceCleanup()
            routeCleanup?.invoke()
            OpusNative.destroy(enc)
        }
        return clean
    }

    /**
     * Watch for the OS silencing our capture for a higher-priority app (API 29+) and surface it as
     * [ERR_SILENCED] so the notification and the app both say why the line went quiet. Returns the
     * undo; a no-op below API 29, where the platform cannot report it.
     */
    private fun watchSilencing(am: AudioManager, record: AudioRecord): () -> Unit {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return {}
        val sessionId = record.audioSessionId
        val cb = object : AudioManager.AudioRecordingCallback() {
            override fun onRecordingConfigChanged(configs: MutableList<AudioRecordingConfiguration>?) {
                val mine = configs?.firstOrNull { it.clientAudioSessionId == sessionId }
                val silenced = mine?.isClientSilenced == true
                val was = lastError == ERR_SILENCED
                if (silenced && !was) { lastError = ERR_SILENCED; refreshNotification() }
                else if (!silenced && was) { lastError = 0; refreshNotification() }
            }
        }
        val undo: () -> Unit = {
            try { am.unregisterAudioRecordingCallback(cb) } catch (_: Exception) {}
            if (lastError == ERR_SILENCED) lastError = 0
        }
        val noop: () -> Unit = {}
        return try {
            am.registerAudioRecordingCallback(cb, null)
            undo
        } catch (_: Exception) {
            noop
        }
    }

    private data class InputRoute(val id: Int, val release: () -> Unit = {})

    private fun routedInput(record: AudioRecord): AudioDeviceInfo? =
        try { record.routedDevice } catch (_: RuntimeException) { null }

    private fun AudioDeviceInfo?.matchesPin(pin: InputPin, resolvedId: Int): Boolean {
        if (this == null) return false
        val port = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) address else ""
        return pin.matches(resolvedId, id, type, port, productName)
    }

    /** Resolve the physical pin on every attempt. A reconnect can have a new port id. */
    @Suppress("DEPRECATION")
    private fun routeInput(am: AudioManager, record: AudioRecord, pin: InputPin): InputRoute? {
        if (pin.id == AppSettings.DEVICE_AUTO) return InputRoute(pin.id)
        try {
            val inputs = am.getDevices(AudioManager.GET_DEVICES_INPUTS)
            val wantId = pin.resolve(inputs.map(AppSettings::describe)) ?: return null
            val dev = inputs.firstOrNull { it.id == wantId } ?: return null
            if (!record.setPreferredDevice(dev)) return null
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                if (dev.type != AudioDeviceInfo.TYPE_BLUETOOTH_SCO && dev.type != AudioDeviceInfo.TYPE_BLE_HEADSET) return InputRoute(wantId)
                // Android expects the headset's communication output, and selects its paired input.
                val outputs = am.availableCommunicationDevices.filter { it.isSink && it.type == dev.type }
                val address = dev.address
                val sink = outputs.singleOrNull { address.isNotBlank() && it.address == address }
                    ?: outputs.singleOrNull()?.takeIf { address.isBlank() || it.address.isBlank() }
                    ?: return null
                if (!am.setCommunicationDevice(sink)) return null
                return InputRoute(wantId) { try { am.clearCommunicationDevice() } catch (_: Exception) {} }
            }
            if (dev.type != AudioDeviceInfo.TYPE_BLUETOOTH_SCO) return InputRoute(wantId)
            am.startBluetoothSco()
            am.isBluetoothScoOn = true
            return InputRoute(wantId) { try { am.isBluetoothScoOn = false; am.stopBluetoothSco() } catch (_: Exception) {} }
        } catch (e: Exception) {
            Log.w(TAG, "Unable to route selected microphone", e)
            return null
        }
    }

    private fun currentTarget(ep: InetSocketAddress, cs: CryptoSession): Boolean =
        running.get() && !captureStop && cs === crypto && ep == endpoint &&
            SessionPolicy.clientLive(SystemClock.elapsedRealtime(), lastClientSeen, AudioProtocol.CLIENT_TIMEOUT_MS)

    /**
     * Encode one captured 10 ms frame, encrypt it straight into [out] (type byte + seq prefix +
     * ChaCha20-Poly1305 ciphertext, no intermediate copy) and send it to [tgt]. The seq is drawn from
     * the session it is encrypted with, so the audio nonce (key, seq) can never repeat. Silently skips
     * the frame on an encode/encrypt error or a transient socket failure — UDP audio is best-effort
     * and the next frame is ~10 ms away.
     */
    private fun sendAudioFrame(
        sock: UdpPort, cs: CryptoSession, enc: Long,
        pcm: ShortArray, opusBuf: ByteArray, out: ByteArray,
        packet: ByteBuffer, tgt: InetSocketAddress, status: MuteStatus, routeDirty: AtomicBoolean,
    ) {
        val payloadLen = OpusNative.encode(enc, pcm, AudioProtocol.FRAME_SAMPLES, opusBuf, opusBuf.size)
        if (payloadLen <= 0) return

        val seq = cs.nextSeq()
        out[0] = AudioProtocol.PKT_AUDIO.toByte()  // never collides with the ASCII-prefixed control messages
        out[1] = (seq ushr 24).toByte()
        out[2] = (seq ushr 16).toByte()
        out[3] = (seq ushr 8).toByte()
        out[4] = seq.toByte()
        val ctLen = try {
            cs.encryptInto(opusBuf, payloadLen, seq, out, AUDIO_HDR)
        } catch (e: Exception) {
            Log.w(TAG, "encrypt error", e); return
        }

        try {
            packet.clear()
            packet.put(out, 0, AUDIO_HDR + ctLen)
            packet.flip()
            AuthStore.access.send(cryptoUuid) {
                if (!routeDirty.get() && muteState.status === status && currentTarget(tgt, cs)) sock.send(packet, tgt)
            }
        } catch (e: Exception) {
            if (running.get()) Log.w(TAG, "tx error", e)
        }
    }

    // --- Locks / lifecycle plumbing ---------------------------------------------------------------

    /**
     * Streaming: hold a CPU wake lock so the 10 ms capture loop never dozes (a user-started bridge).
     * Idle: release it and instead hold a Wi-Fi multicast lock so `MICRO?` broadcasts still reach us
     * with the screen off (the APF filter drops broadcast frames otherwise); no CPU is kept awake, the
     * radio wakes it per packet.
     */
    @Synchronized
    private fun setStreamingLocks(streaming: Boolean) {
        if (!running.get()) return
        if (streaming) {
            if (wakeLock == null) {
                val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
                wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "Micro:mic").apply {
                    setReferenceCounted(false)
                }
            }
            wakeLock?.acquire(WAKE_TIMEOUT_MS)
            renewWakeAt = SystemClock.elapsedRealtime() + WAKE_TIMEOUT_MS / 2
            multicastLock?.let { try { if (it.isHeld) it.release() } catch (_: Exception) {} }
            multicastLock = null
        } else {
            releaseCpu()
            if (multicastLock == null) {
                try {
                    val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
                    multicastLock = wm?.createMulticastLock("Micro:discovery")?.apply {
                        setReferenceCounted(false)
                        acquire()
                    }
                } catch (e: Exception) { Log.w(TAG, "multicast lock", e) }
            }
        }
    }

    @Synchronized
    private fun releaseLocks() {
        releaseCpu()
        multicastLock?.let { try { if (it.isHeld) it.release() } catch (_: Exception) {} }
        multicastLock = null
    }

    private fun releaseCpu() {
        renewWakeAt = 0L
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
    }

    private fun createChannels() {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, getString(R.string.notif_channel), NotificationManager.IMPORTANCE_LOW)
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_PAIR_ID, getString(R.string.notif_pair_channel), NotificationManager.IMPORTANCE_HIGH)
        )
    }

    private fun openAppIntent(): PendingIntent = PendingIntent.getActivity(
        this, 0,
        Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )

    private fun buildNotification(): Notification {
        val stop = PendingIntent.getService(
            this, 1, Intent(this, MicService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val connected = isClientConnected
        val name = connectedName.ifEmpty { getString(R.string.device_generic) }
        val text = when {
            // Silencing wins over the normal states: the stream looks healthy from both ends, so
            // the notification is the only place the user can find out why it went quiet.
            muteState.status.failed -> getString(R.string.err_mute_storage)
            lastError == ERR_SILENCED -> getString(R.string.err_silenced)
            lastError == ERR_ROUTE -> getString(R.string.err_route)
            lastError == ERR_STORAGE -> getString(R.string.err_storage)
            lastError == ERR_CAPTURE -> getString(R.string.err_capture)
            !connected -> getString(R.string.notif_waiting)
            muted -> getString(R.string.notif_muted_fmt, name)
            else -> getString(R.string.notif_connected_fmt, name)
        }
        val b = Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(text)
            .setSmallIcon(if (connected && muted) R.drawable.ic_mic_off else R.drawable.ic_mic)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setContentIntent(openAppIntent())
            .addAction(Notification.Action.Builder(null as Icon?, getString(R.string.notif_stop), stop).build())
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            b.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
        }
        return b.build()
    }

    /** Re-render the foreground notification when its content actually changed (any thread). */
    private fun refreshNotification() {
        if (!running.get()) return
        // lastError belongs in the key: the silencing detector changes nothing else, so without it
        // the dedup below swallowed the one notification that tells the user why the line is quiet.
        val key = "${isClientConnected}|${muted}|${connectedName}|${lastError}|${muteState.status.failed}"
        if (key == notifKey) return
        notifKey = key
        try { getSystemService(NotificationManager::class.java).notify(NOTIF_ID, buildNotification()) } catch (_: Exception) {}
    }

    /** Heads-up with the pairing code so a locked/backgrounded phone still shows it; tap opens the app. */
    private fun showPairingNotification(req: PendingReq) {
        pairNotifAt = SystemClock.elapsedRealtime()
        val text = if (req.confirmed) getString(R.string.notif_pair_confirmed_fmt, req.name, req.code)
        else getString(R.string.notif_pair_fmt, req.name, req.code)
        val n = Notification.Builder(this, CHANNEL_PAIR_ID)
            .setContentTitle(getString(R.string.new_device))
            .setContentText(text)
            .setSmallIcon(R.drawable.ic_mic)
            .setContentIntent(openAppIntent())
            .setAutoCancel(true)
            .setTimeoutAfter((pairOpenedAt + SessionPolicy.PAIR_MAX_MS - pairNotifAt).coerceAtLeast(1L))
            .setCategory(Notification.CATEGORY_STATUS)
            .build()
        try { getSystemService(NotificationManager::class.java).notify(NOTIF_PAIR_ID, n) } catch (_: Exception) {}
    }

    private fun cancelPairingNotification() {
        try { getSystemService(NotificationManager::class.java).cancel(NOTIF_PAIR_ID) } catch (_: Exception) {}
    }

    override fun onDestroy() {
        running.set(false)
        captureStop = true
        signalCapture()
        mainHandler.removeCallbacks(restartCapture)
        try { socket?.close() } catch (_: Exception) {}
        instance = null
        isRunning = false
        synchronized(pairLock) { clearPairing() }
        AuthStore.clearSession()
        cancelPairingNotification()
        releaseLocks()
        // Closing the socket unblocks the receive loop and the flags above stop both loops. Join them
        // off the main thread so onDestroy() returns immediately, and zeroize the session key only
        // AFTER both loops have stopped touching it.
        val ct = captureThread
        val rt = receiverThread
        Thread({
            ct?.join(300)
            if (ct?.isAlive == true) {
                // Release a driver stuck in a blocking read without blocking the main thread.
                try { activeRecord?.stop() } catch (_: Exception) {}
                ct.join()
            }
            rt?.join()
            crypto?.destroy()
            resetClient()
            for ((_, v) in heloKeys) java.util.Arrays.fill(v.second, 0)
            heloKeys.clear()
        }, "mic-shutdown").start()
        super.onDestroy()
    }

    companion object {
        private const val TAG = "MicService"
        private const val CHANNEL_ID = "mic_bridge"
        private const val CHANNEL_PAIR_ID = "pairing"
        private const val NOTIF_ID = 1
        private const val NOTIF_PAIR_ID = 2
        const val ACTION_STOP = "ru.metwisom.micro.STOP"
        const val ACTION_RESTART_CAPTURE = "ru.metwisom.micro.RESTART_CAPTURE"

        // Startup / runtime error codes surfaced to the UI (0 = none).
        const val ERR_PORT = 1          // UDP port already in use
        const val ERR_FOREGROUND = 2    // startForeground() refused (background start / permission)
        const val ERR_CAPTURE = 3       // AudioRecord failed (retrying with backoff)
        const val ERR_SILENCED = 4      // the OS silenced our mic for a higher-priority app
        const val ERR_ROUTE = 5
        const val ERR_STORAGE = 6
        const val ERR_MUTE_STORAGE = 7

        private const val WAKE_TIMEOUT_MS = 60_000L
        private const val AUDIO_HDR = 5             // type byte + 4-byte seq
        private const val HELO_CACHE_MAX = 16

        // Minimum interval between two slot handovers, whoever asks.
        private const val PAIR_SLOT_OPEN_GAP_MS = 10_000L

        // Minimum gap between two pairing heads-up notifications.
        private const val PAIR_NOTIF_MIN_MS = 3_000L

        @Volatile private var instance: MicService? = null
        @Volatile private var startupError = 0
        private val captureOwner = Any()

        // --- Service status (service-owned; UI reads these) -----------------------------------
        @Volatile var isRunning = false
            private set
        val isClientConnected get() = instance?.isClientConnected == true
        val connectedName get() = instance?.connectedName.orEmpty()
        val activeInput get() = instance?.activeInput.orEmpty()
        val muted get() = instance?.muted == true
        val lastError get() = instance?.let { if (it.muteState.status.failed) ERR_MUTE_STORAGE else it.lastError } ?: startupError
        val legacyUnmute get() = instance?.legacyUnmute == true

        // Log-spaced spectrum bands of the last frame (0..1 each), for the equalizer VU ring.
        const val VU_BANDS = 28
        internal val spectrum get() = instance?.spectrum?.takeIf { it.freshAt(SystemClock.elapsedRealtime()) }

        // True while the app UI is in the foreground — gates the (purely cosmetic) VU-spectrum FFT.
        @Volatile var uiVisible = false
            private set

        // --- UI inputs (the only sanctioned way the UI mutates the service) -------------------
        fun setMuted(mute: Boolean, revision: Long) {
            instance?.let {
                it.muteState.request(mute, revision)
                it.socket?.wakeup() // publish pending or superseding revisions, even before disk completion
            }
        }
        fun foregroundRejected() { startupError = ERR_FOREGROUND }
        internal fun muteUpdated() {
            instance?.let {
                it.socket?.wakeup()
                it.signalCapture()
                it.refreshNotification()
            }
        }
        internal fun inputChanged() {
            instance?.let {
                it.mainHandler.removeCallbacks(it.restartCapture)
                it.restartCapture.run()
            }
        }
        fun setUiVisible(visible: Boolean) { uiVisible = visible }

        private enum class PairChoice { ALLOW, DENY, LATER }
        fun allowPairing(req: PendingReq) { instance?.decide(req, PairChoice.ALLOW) }
        fun denyPairing(req: PendingReq) { instance?.decide(req, PairChoice.DENY) }
        fun dismissPairing(req: PendingReq) { instance?.decide(req, PairChoice.LATER) }

        private val trustWorker = Executors.newSingleThreadExecutor { Thread(it, "mic-trust") }

        fun forgetDevice(ctx: Context, device: TrustedDevice, completed: (Boolean) -> Unit) {
            val app = ctx.applicationContext
            AuthStore.access.block(device)
            instance?.let {
                it.removals.add(device.uuid)
                it.socket?.wakeup()
            }
            trustWorker.execute {
                val saved = try { AuthStore.removeApproved(app, device.uuid) } catch (e: Exception) {
                    Log.e(TAG, "Cannot persist revocation", e)
                    false
                }
                Handler(Looper.getMainLooper()).post { completed(saved) }
            }
        }
    }
}
