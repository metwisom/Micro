package ru.metwisom.micro

import android.content.SharedPreferences
import androidx.annotation.WorkerThread

/** Like the KTX edit block, but the caller must know whether storage acknowledged this write. */
@WorkerThread
internal inline fun SharedPreferences.commitChecked(change: SharedPreferences.Editor.() -> Unit): Boolean {
    val editor = edit()
    editor.change()
    return editor.commit()
}
