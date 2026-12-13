package ru.metwisom.micro

import android.Manifest
import android.content.DialogInterface
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.View
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import com.google.android.material.color.MaterialColors
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import ru.metwisom.micro.databinding.ActivityMainBinding
import java.util.concurrent.Executors

class MainActivity : AppCompatActivity() {

    private lateinit var binding: ActivityMainBinding
    private val ui = Handler(Looper.getMainLooper())
    private var authDialog: AlertDialog? = null
    private var authDialogKey: PendingReq? = null
    private var lastUi: UiSnapshot? = null
    private var netCallback: ConnectivityManager.NetworkCallback? = null
    private val addressLookup = Executors.newSingleThreadExecutor { Thread(it, "ip-lookup") }
    private var addressRevision = 0L

    /** Everything the main screen renders; compared per tick so views only change when state does. */
    private data class UiSnapshot(
        val running: Boolean, val connected: Boolean, val name: String, val mute: MuteStatus, val error: Int,
        val input: String, val legacyUnmute: Boolean,
        /** Set when the user denied the microphone permission; owned by the snapshot so the 500 ms
         *  poller re-renders it instead of overwriting it with "Stopped" on its next tick. */
        val micDenied: Boolean = false,
    )

    /** Sticky until the permission is actually granted (see [refreshState]). */
    private var micDenied = false

    private val permissions = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) {
        // Decide on the actual grant state, not on the result map: only the *missing* permissions are
        // requested, so RECORD_AUDIO is absent from the map whenever it was already granted.
        if (hasMicPermission()) {
            micDenied = false
            startBridge()
        } else {
            micDenied = true
            lastUi = null // force the next tick to render it rather than diff it away
            refreshState()
        }
    }

    private val poller = object : Runnable {
        override fun run() {
            refreshState()
            maybeShowAuthDialog()
            ui.postDelayed(this, 500)
        }
    }

    private val colorIdle by lazy { MaterialColors.getColor(binding.root, com.google.android.material.R.attr.colorOnSurfaceVariant) }
    private val colorPrimary by lazy { MaterialColors.getColor(binding.root, androidx.appcompat.R.attr.colorPrimary) }
    private val colorOk by lazy { ContextCompat.getColor(this, R.color.status_ok) }
    private val colorWarn by lazy { ContextCompat.getColor(this, R.color.status_warn) }
    private val colorErr by lazy { ContextCompat.getColor(this, R.color.status_err) }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        binding = ActivityMainBinding.inflate(layoutInflater)
        setContentView(binding.root)

        binding.address.text = getString(R.string.address_fmt, "—", AudioProtocol.PORT)

        binding.settingsBtn.setOnClickListener {
            startActivity(Intent(this, SettingsActivity::class.java))
        }
        binding.pairingBtn.setOnClickListener {
            AuthStore.reopenPending()
            maybeShowAuthDialog()
        }
        binding.toggle.setOnClickListener {
            if (MicService.isRunning) stopBridge() else requestAndStart()
        }
        binding.mute.setOnClickListener {
            val shown = lastUi?.mute ?: return@setOnClickListener
            MicService.setMuted(!shown.blocked, shown.revision)
            refreshState()
        }

        // VU ring reads the live capture spectrum; it collapses to a thin ring while muted/idle.
        binding.vuRing.color = colorOk
        binding.mute.addOnLayoutChangeListener { _, left, top, right, bottom, _, _, _, _ ->
            binding.vuRing.buttonRadiusPx = minOf(right - left, bottom - top) / 2f
        }
        binding.vuRing.spectrumProvider = {
            if (MicService.isRunning && MicService.isClientConnected && !MicService.muted)
                MicService.spectrum else null
        }

        // Auto-start the server on a *fresh* launch only. A non-null savedInstanceState means the
        // Activity is being recreated (rotation, theme or locale change, process death), and the
        // user may well have pressed Stop before that — turning the microphone back on behind their
        // back is the one thing this app must never do.
        if (savedInstanceState == null && !MicService.isRunning) requestAndStart()
    }

    private fun hasMicPermission() =
        ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

    private fun requestAndStart() {
        val needed = mutableListOf(Manifest.permission.RECORD_AUDIO)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            needed += Manifest.permission.POST_NOTIFICATIONS
        }
        val missing = needed.filter {
            ContextCompat.checkSelfPermission(this, it) != PackageManager.PERMISSION_GRANTED
        }
        if (missing.isEmpty()) startBridge() else permissions.launch(missing.toTypedArray())
    }

    private fun startBridge() {
        try {
            ContextCompat.startForegroundService(this, Intent(this, MicService::class.java))
        } catch (_: IllegalStateException) {
            MicService.foregroundRejected()
        } catch (_: SecurityException) {
            MicService.foregroundRejected()
        }
    }

    private fun stopBridge() {
        startService(Intent(this, MicService::class.java).setAction(MicService.ACTION_STOP))
    }

    /** Coalesce Wi-Fi handovers. Only publish the last query for this visible activity. */
    private val lookup = Runnable {
        val revision = addressRevision
        addressLookup.execute {
            val ip = AudioProtocol.localIpv4() ?: "—"
            ui.post {
                if (revision == addressRevision && !isFinishing && !isDestroyed) {
                    binding.address.text = getString(R.string.address_fmt, ip, AudioProtocol.PORT)
                }
            }
        }
    }

    private fun refreshAddress() {
        ++addressRevision
        ui.removeCallbacks(lookup)
        ui.postDelayed(lookup, 100)
    }

    private fun maybeShowAuthDialog() {
        val req = AuthStore.pendingFresh(includeDismissed = true)
        val dismissed = req != null && AuthStore.isDismissed(req)
        binding.pairingBtn.visibility = if (dismissed) View.VISIBLE else View.GONE
        if (req == null || dismissed) {
            // Decided, stale or dismissed → close the prompt.
            authDialog?.dismiss()
            authDialog = null
            authDialogKey = null
            return
        }
        // Rebuild only when the code rotated (client retried after a wrong entry) or the desktop just
        // confirmed the code (Allow becomes available).
        if (authDialog?.isShowing == true) {
            if (authDialogKey == req) return
            authDialog?.dismiss()
            authDialog = null
        }

        val message = getString(R.string.code_prompt_fmt, req.name, req.ip, req.code) + "\n\n" +
            getString(if (req.confirmed) R.string.pair_confirmed else R.string.pair_wait_confirm)
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.new_device)
            .setMessage(message)
            .setCancelable(false)
            .setNegativeButton(R.string.deny) { _, _ -> MicService.denyPairing(req) }
            .setNeutralButton(R.string.dismiss) { _, _ -> MicService.dismissPairing(req) }
            .setPositiveButton(R.string.allow) { _, _ -> MicService.allowPairing(req) }
            .create()
        // Allow only after the computer verified the code: the human compares first, then authorizes.
        dialog.setOnShowListener { dialog.getButton(DialogInterface.BUTTON_POSITIVE).isEnabled = req.confirmed }
        authDialog = dialog
        authDialogKey = req
        dialog.show()
    }

    private fun refreshState() {
        // A remote change between finger-down and finger-up cannot reverse the control's action.
        // A stale request to open the mic is rejected against its displayed revision.
        if (binding.mute.isPressed) return
        val snap = UiSnapshot(
            running = MicService.isRunning,
            connected = MicService.isRunning && MicService.isClientConnected,
            name = MicService.connectedName,
            mute = (application as App).mute.status,
            error = MicService.lastError,
            input = MicService.activeInput,
            legacyUnmute = MicService.legacyUnmute,
            micDenied = micDenied && !hasMicPermission(),
        )
        if (snap == lastUi) return
        lastUi = snap

        binding.toggle.setText(if (snap.running) R.string.stop else R.string.start)
        binding.toggle.backgroundTintList = ColorStateList.valueOf(if (snap.running) colorErr else colorPrimary)

        val errorText = when (snap.error) {
            MicService.ERR_PORT -> getString(R.string.err_port_busy)
            MicService.ERR_FOREGROUND -> getString(R.string.err_foreground)
            MicService.ERR_CAPTURE -> getString(R.string.err_capture)
            MicService.ERR_SILENCED -> getString(R.string.err_silenced)
            MicService.ERR_ROUTE -> getString(R.string.err_route)
            MicService.ERR_STORAGE -> getString(R.string.err_storage)
            MicService.ERR_MUTE_STORAGE -> getString(R.string.err_mute_storage)
            else -> null
        }
        val showError = errorText != null
        binding.status.text = when {
            snap.micDenied -> getString(R.string.need_mic_permission)
            showError -> errorText
            !snap.running -> getString(R.string.stopped)
            snap.mute.blocked && snap.legacyUnmute -> getString(R.string.legacy_unmute)
            snap.connected -> getString(R.string.connected_fmt, snap.name.ifEmpty { getString(R.string.device_generic) }) +
                if (snap.input.isEmpty()) "" else " · ${snap.input}"
            else -> getString(R.string.waiting)
        }
        binding.status.setTextColor(
            when {
                snap.micDenied -> colorErr
                showError -> colorErr
                !snap.running -> colorIdle
                snap.connected -> colorOk
                else -> colorWarn
            }
        )

        binding.mute.visibility = if (snap.connected) View.VISIBLE else View.GONE
        binding.vuRing.visibility = if (snap.connected) View.VISIBLE else View.GONE
        if (snap.connected && !snap.mute.blocked && !showError) binding.vuRing.start() else binding.vuRing.stop()
        if (snap.connected) {
            val blocked = snap.mute.blocked
            binding.mute.isEnabled = !snap.mute.pending
            binding.mute.setText(if (blocked) R.string.btn_unmute else R.string.btn_mute)
            binding.mute.setIconResource(if (blocked) R.drawable.ic_mic_off else R.drawable.ic_mic)
            binding.mute.backgroundTintList = ColorStateList.valueOf(if (blocked) colorErr else colorOk)
        }
    }

    override fun onStart() {
        super.onStart()
        refreshAddress()
        // Keep the shown address current across Wi-Fi changes (needs ACCESS_NETWORK_STATE).
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val cb = object : ConnectivityManager.NetworkCallback() {
            private fun update() {
                if (netCallback === this) refreshAddress()
            }
            override fun onAvailable(network: Network) = update()
            override fun onLost(network: Network) = update()
            override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) = update()
        }
        try { cm.registerDefaultNetworkCallback(cb, ui); netCallback = cb } catch (_: Exception) {}
    }

    override fun onStop() {
        super.onStop()
        netCallback?.let { cb ->
            try { getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(cb) } catch (_: Exception) {}
        }
        netCallback = null
        addressRevision++
        ui.removeCallbacks(lookup)
    }

    override fun onResume() {
        super.onResume()
        (application as App).onMuteChanged = ::refreshState
        MicService.setUiVisible(true) // let the service compute the VU spectrum (the ring is visible)
        lastUi = null                 // force a full render on return
        ui.post(poller)
    }

    override fun onPause() {
        super.onPause()
        (application as App).onMuteChanged = null
        MicService.setUiVisible(false) // ring hidden → service can skip the per-frame FFT
        ui.removeCallbacks(poller)
        binding.vuRing.stop()
        authDialog?.dismiss()
        authDialog = null
        authDialogKey = null
    }

    override fun onDestroy() {
        super.onDestroy()
        addressLookup.shutdownNow()
        ui.removeCallbacks(poller)
        authDialog?.dismiss()
        authDialog = null
        authDialogKey = null
    }
}
