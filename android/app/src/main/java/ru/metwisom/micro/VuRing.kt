package ru.metwisom.micro

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.util.AttributeSet
import android.view.Choreographer
import android.view.View
import kotlin.math.cos
import kotlin.math.sin

/**
 * Equalizer-style ring drawn around the mic mute button. Radiating bars whose lengths follow the
 * live audio spectrum (low freq at the bottom, high at the top, mirrored left/right), so the user
 * sees their voice is being heard. Self-animates via [Choreographer] while attached; pull the current
 * spectrum through [spectrumProvider]. Non-clickable — it sits under the button so taps reach it.
 */
class VuRing @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
    defStyle: Int = 0,
) : View(context, attrs, defStyle) {

    /** Returns the current rotating spectrum buffer, or null when idle. */
    internal var spectrumProvider: (() -> MeterFrame?)? = null

    /** Bar / ring color (the host sets it from the theme; defaults to the status-ok resource). */
    var color: Int = androidx.core.content.ContextCompat.getColor(context, R.color.status_ok)

    private val density = resources.displayMetrics.density
    private val bars = 56
    private val levels = MeterLevels(MicService.VU_BANDS)
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeCap = Paint.Cap.ROUND
        strokeWidth = 3f * density
    }

    internal var buttonRadiusPx = 0f
        set(value) {
            if (field == value) return
            field = value
            resize()
        }
    private val cosines = FloatArray(bars) { cos(it * 2.0 * Math.PI / bars).toFloat() }
    private val sines = FloatArray(bars) { sin(it * 2.0 * Math.PI / bars).toFloat() }
    // Both sides of the ring show the same bands, lowest frequencies at the bottom.
    private val bandAt = IntArray(bars) {
        ((1f - sines[it]) * 0.5f * (MicService.VU_BANDS - 1)).toInt()
    }
    private var radii = RingRadii(0f, 0f)

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) = resize()

    private fun resize() {
        radii = RingRadii.measure(minOf(width, height), buttonRadiusPx, density)
        invalidate()
    }

    private var running = false

    private val frameCallback = object : Choreographer.FrameCallback {
        override fun doFrame(frameTimeNanos: Long) {
            if (!running) return
            val frame = spectrumProvider?.invoke()
            if (levels.update(frame, frameTimeNanos)) invalidate()
            // Check for new speech more often than the quiet FFT runs.
            val delay = if (frame == null || frame.quiet) 2 * MeterCadence.FRAME_MS else MeterCadence.FRAME_MS - 5
            Choreographer.getInstance().postFrameCallbackDelayed(this, delay)
        }
    }

    fun start() {
        if (running) return
        running = true
        Choreographer.getInstance().postFrameCallback(frameCallback)
    }

    fun stop() {
        if (!running) return
        running = false
        Choreographer.getInstance().removeFrameCallback(frameCallback)
        levels.reset()
        invalidate()
    }

    override fun onDetachedFromWindow() {
        super.onDetachedFromWindow()
        stop()
    }

    override fun onDraw(canvas: Canvas) {
        val cx = width / 2f
        val cy = height / 2f
        val r0 = radii.start
        if (radii.end <= r0) return
        val base = color and 0x00FFFFFF
        val span = radii.end - r0
        val minLength = minOf(3f * density, span)

        for (i in 0 until bars) {
            val lv = levels.values[bandAt[i]]
            val len = minLength + lv * (span - minLength)
            val alpha = (70 + 185 * lv).toInt().coerceIn(0, 255)
            paint.color = base or (alpha shl 24)
            val c = cosines[i]; val s = sines[i]
            canvas.drawLine(
                cx + c * r0, cy + s * r0,
                cx + c * (r0 + len), cy + s * (r0 + len),
                paint,
            )
        }
    }
}
