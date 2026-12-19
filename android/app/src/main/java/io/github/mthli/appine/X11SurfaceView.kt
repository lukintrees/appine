package io.github.mthli.appine

import android.content.Context
import android.util.AttributeSet
import android.util.Log
import android.view.SurfaceHolder
import android.view.SurfaceView
import io.github.mthli.appine.X11Manager

/**
 * A SurfaceView that hosts the Termux X11 server's rendering. The X server draws directly into
 * this view's Surface via EGL/OpenGL. Input events are forwarded to the X server via the
 * connection fd obtained from the binder.
 */
class X11SurfaceView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
    defStyleAttr: Int = 0
) : SurfaceView(context, attrs, defStyleAttr), SurfaceHolder.Callback {

    companion object {
        private const val TAG = "X11SurfaceView"
    }

    private var x11Manager: X11Manager? = null

    init {
        holder.addCallback(this)
        isFocusable = true
        isFocusableInTouchMode = true
    }

    fun setX11Manager(manager: X11Manager) {
        x11Manager = manager
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        Log.d(TAG, "Surface created")
        sendSurfaceToX11(holder.surface)
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        Log.d(TAG, "Surface changed: ${width}x${height}")
        sendSurfaceToX11(holder.surface)
        // Notify the X11Manager about the new dimensions.
        x11Manager?.onSurfaceDimensionsChanged(width, height)
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        Log.d(TAG, "Surface destroyed")
        sendSurfaceToX11(null)
    }

    private fun sendSurfaceToX11(surface: android.view.Surface?) {
        try {
            // The X11Manager will pass this surface to the X server via the binder's windowChanged method.
            // For now, we just log it. The actual wiring will be done in the MainActivity integration.
            Log.d(TAG, "Surface sent to X11: $surface")
        } catch (e: Exception) {
            Log.e(TAG, "Failed to send surface to X11", e)
        }
    }

    override fun onTouchEvent(event: android.view.MotionEvent): Boolean {
        // Forward touch events to the X11Manager.
        val manager = x11Manager ?: return super.onTouchEvent(event)
        
        when (event.actionMasked) {
            android.view.MotionEvent.ACTION_DOWN -> {
                manager.sendTouchEvent(1, 0, event.x.toInt(), event.y.toInt()) // XI_TouchBegin
            }
            android.view.MotionEvent.ACTION_MOVE -> {
                manager.sendTouchEvent(2, 0, event.x.toInt(), event.y.toInt()) // XI_TouchUpdate
            }
            android.view.MotionEvent.ACTION_UP -> {
                manager.sendTouchEvent(3, 0, event.x.toInt(), event.y.toInt()) // XI_TouchEnd
            }
        }
        
        return true
    }

    override fun onGenericMotionEvent(event: android.view.MotionEvent): Boolean {
        // Forward mouse events to the X11Manager.
        val manager = x11Manager ?: return super.onGenericMotionEvent(event)
        
        if (event.source and android.view.InputDevice.SOURCE_MOUSE != 0) {
            val button = when {
                event.isButtonPressed(android.view.MotionEvent.BUTTON_PRIMARY) -> 1
                event.isButtonPressed(android.view.MotionEvent.BUTTON_SECONDARY) -> 3
                event.isButtonPressed(android.view.MotionEvent.BUTTON_TERTIARY) -> 2
                else -> 0
            }
            val down = event.action == android.view.MotionEvent.ACTION_DOWN || 
                       event.action == android.view.MotionEvent.ACTION_MOVE
            manager.sendMouseEvent(event.x, event.y, button, down, false)
        }
        
        return true
    }

    override fun onKeyDown(keyCode: Int, event: android.view.KeyEvent): Boolean {
        // Forward key events to the X11Manager.
        x11Manager?.sendKeyEvent(0, keyCode, true)
        return super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: android.view.KeyEvent): Boolean {
        // Forward key release to the X11Manager.
        x11Manager?.sendKeyEvent(0, keyCode, false)
        return super.onKeyUp(keyCode, event)
    }

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: android.view.inputmethod.EditorInfo): android.view.inputmethod.InputConnection? {
        // For text input, we'll use the X11Manager's sendUnicode method.
        return object : android.view.inputmethod.BaseInputConnection(this, false) {
            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                // Send each character as a unicode event.
                text?.forEach { char ->
                    x11Manager?.sendUnicode(char.code)
                }
                return true
            }
        }
    }
}