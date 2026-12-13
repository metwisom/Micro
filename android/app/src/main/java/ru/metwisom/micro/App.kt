package ru.metwisom.micro

import android.app.Application
import android.os.Handler
import android.os.Looper
import com.google.android.material.color.DynamicColors
import java.util.concurrent.Executors

class App : Application() {
    private val ui = Handler(Looper.getMainLooper())
    internal var onMuteChanged: (() -> Unit)? = null
    internal val mute by lazy {
        val file by lazy { MuteFile(noBackupFilesDir.toPath().resolve("mute")) }
        PersistentMute(
            Executors.newSingleThreadExecutor { Thread(it, "mic-mute-store") },
            { file.read() }, { file.write(it) }, {
                MicService.muteUpdated()
                ui.post { onMuteChanged?.invoke() }
            },
        )
    }

    override fun onCreate() {
        super.onCreate()
        mute // start restoring before the service or its network worker can transmit
        // Material You: tint the app with the system wallpaper colors (Android 12+).
        DynamicColors.applyToActivitiesIfAvailable(this)
    }
}
