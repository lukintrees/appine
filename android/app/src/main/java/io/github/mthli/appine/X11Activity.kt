package io.github.mthli.appine

import android.os.Bundle
import android.util.Log
import androidx.appcompat.app.AppCompatActivity
import io.github.mthli.appine.X11Manager

/**
 * Activity that hosts the Termux X11 server's SurfaceView. When the user enables X11 from
 * MainActivity's menu, this activity is launched. It receives the binder from the X server process
 * and passes the SurfaceView's Surface to the X server for rendering.
 */
class X11Activity : AppCompatActivity(), X11Manager.Listener {
    companion object {
        private const val TAG = "X11Activity"
    }

    private lateinit var x11Manager: X11Manager
    private lateinit var x11View: X11SurfaceView

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        
        x11View = X11SurfaceView(this)
        setContentView(x11View)
        
        x11Manager = X11Manager(this)
        x11Manager.setListener(this)
        x11Manager.setSurfaceView(x11View)
        
        if (!x11Manager.start()) {
            Log.e(TAG, "Failed to start X11 server")
            finish()
        }
    }

    override fun onX11Ready(binder: AppineX11Interface, connFd: android.os.ParcelFileDescriptor) {
        Log.d(TAG, "X11 server ready")
        // Pass the Surface to the X server.
        val surface = x11View.holder.surface
        try {
            binder.windowChanged(surface)
        } catch (e: Exception) {
            Log.e(TAG, "Failed to pass surface to X server", e)
        }
    }

    override fun onX11Error(error: String) {
        Log.e(TAG, "X11 error: $error")
        // Show the error and finish.
        android.widget.Toast.makeText(this, error, android.widget.Toast.LENGTH_LONG).show()
        finish()
    }

    override fun onSurfaceReady(surface: android.view.Surface) {
        // Already handled in onX11Ready.
    }

    override fun onDestroy() {
        super.onDestroy()
        x11Manager.stop()
    }
}