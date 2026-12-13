package ru.metwisom.micro

import android.content.Context
import android.media.AudioDeviceInfo
import android.media.MediaRecorder
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.system.Os
import android.system.OsConstants
import androidx.core.content.edit
import java.util.concurrent.Executors

internal data class InputSelection(val pin: InputPin, val pending: Boolean = false, val failed: Boolean = false)

/** Persisted user settings: capture audio source, pinned input device, FEC and low-latency mode. */
object AppSettings {
    private const val PREFS = "micro_settings"
    private const val KEY_SOURCE = "audio_source"
    private const val KEY_INPUT_DEVICE = "input_device_id"
    private const val KEY_INPUT_TYPE = "input_type"
    private const val KEY_INPUT_ADDRESS = "input_address"
    private const val KEY_INPUT_NAME = "input_name"
    private const val KEY_INPUT_REVISION = "input_revision"
    private const val KEY_FEC = "fec_enabled"
    private const val KEY_LOWLAT = "low_latency"

    const val DEVICE_AUTO = -1   // let the system pick the input device

    // VOICE_RECOGNITION = low processing (no AGC/NS/AEC), good latency. Default.
    const val DEFAULT_SOURCE = MediaRecorder.AudioSource.VOICE_RECOGNITION

    /** Selectable capture sources: label shown in the UI -> AudioSource constant. */
    val SOURCES: List<Pair<String, Int>> = buildList {
        add("DEFAULT" to MediaRecorder.AudioSource.DEFAULT)
        add("MIC" to MediaRecorder.AudioSource.MIC)
        add("CAMCORDER" to MediaRecorder.AudioSource.CAMCORDER)
        add("VOICE_RECOGNITION" to MediaRecorder.AudioSource.VOICE_RECOGNITION)
        add("VOICE_COMMUNICATION" to MediaRecorder.AudioSource.VOICE_COMMUNICATION)
        add("UNPROCESSED" to MediaRecorder.AudioSource.UNPROCESSED) // API 24
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            add("VOICE_PERFORMANCE" to MediaRecorder.AudioSource.VOICE_PERFORMANCE) // API 29
        }
    }

    private fun prefs(ctx: Context) = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    fun audioSource(ctx: Context): Int = prefs(ctx).getInt(KEY_SOURCE, DEFAULT_SOURCE)

    fun setAudioSource(ctx: Context, value: Int) =
        prefs(ctx).edit { putInt(KEY_SOURCE, value) }

    fun indexOfSource(value: Int): Int =
        SOURCES.indexOfFirst { it.second == value }.coerceAtLeast(0)

    internal fun describe(input: AudioDeviceInfo) = InputPin(
        input.id, input.type, if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) input.address else "",
        input.productName.toString(),
    )

    private val inputWorker = Executors.newSingleThreadExecutor { Thread(it, "mic-input-store") }
    private var selection: InputSelection? = null
    internal var onInputChanged: (() -> Unit)? = null

    @Synchronized
    internal fun inputSelection(ctx: Context): InputSelection =
        selection ?: updateInput(ctx.applicationContext, null)

    internal fun setInputDevice(ctx: Context, pin: InputPin) {
        synchronized(this) {
            if (selection?.pending != false) return
            updateInput(ctx.applicationContext, pin)
        }
        MicService.inputChanged()
        onInputChanged?.invoke()
    }

    /** Only the serial worker reads the journal or waits for commit. An unconfirmed pin cannot record. */
    private fun updateInput(ctx: Context, pin: InputPin?): InputSelection {
        val pending = InputSelection(InputPin.UNAVAILABLE, pending = true)
        selection = pending
        inputWorker.execute {
            val result = try {
                val storage = InputPinStorage(ctx.noBackupFilesDir.toPath().resolve("input.revision")) { dir ->
                    val fd = Os.open(dir.toString(), OsConstants.O_RDONLY, 0)
                    try { Os.fsync(fd) } finally { Os.close(fd) }
                }
                val settings = prefs(ctx)
                val values = settings.all
                val previous = values[KEY_INPUT_REVISION]
                if (pin == null) {
                    val restored = storage.read(previous) {
                        if (previous != null && !values.containsKey(KEY_INPUT_DEVICE)) return@read InputPin.UNAVAILABLE
                        InputPin.restore(values[KEY_INPUT_DEVICE], values[KEY_INPUT_TYPE],
                            values[KEY_INPUT_ADDRESS], values[KEY_INPUT_NAME])
                    }
                    InputSelection(restored)
                } else {
                    // Failed commits still change the in-memory map. Force a write on every retry.
                    val revision = (previous as? Long ?: 0L) + 1
                    storage.save(revision) {
                        settings.commitChecked {
                            putInt(KEY_INPUT_DEVICE, pin.id)
                            putInt(KEY_INPUT_TYPE, pin.type)
                            putString(KEY_INPUT_ADDRESS, pin.address)
                            putString(KEY_INPUT_NAME, pin.product)
                            putLong(KEY_INPUT_REVISION, revision)
                        }
                    }
                    InputSelection(pin)
                }
            } catch (_: Exception) {
                InputSelection(InputPin.UNAVAILABLE, failed = true)
            }
            Handler(Looper.getMainLooper()).post {
                synchronized(this) { selection = result }
                MicService.inputChanged()
                onInputChanged?.invoke()
            }
        }
        return pending
    }

    fun fecEnabled(ctx: Context): Boolean = prefs(ctx).getBoolean(KEY_FEC, true)

    fun setFecEnabled(ctx: Context, on: Boolean) =
        prefs(ctx).edit { putBoolean(KEY_FEC, on) }

    fun lowLatency(ctx: Context): Boolean = prefs(ctx).getBoolean(KEY_LOWLAT, false)

    fun setLowLatency(ctx: Context, on: Boolean) =
        prefs(ctx).edit { putBoolean(KEY_LOWLAT, on) }
}

