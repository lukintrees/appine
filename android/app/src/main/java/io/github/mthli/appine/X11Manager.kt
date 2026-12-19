package io.github.mthli.appine

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.Bundle
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.util.Log
import java.io.File
import java.io.FileOutputStream
import java.net.ServerSocket
import java.net.Socket
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.Executors
import kotlin.concurrent.thread

/**
 * Manages the Termux X11 integration: launches the X server via app_process with a shadow dex
 * (broadcast package changed to Appine's), receives the binder broadcast, hosts the SurfaceView,
 * runs the TCP proxy, and forwards input events via the connection fd.
 */
internal class X11Manager(private val context: Context) {
    companion object {
        private const val TAG = "X11Manager"
        private const val TERMUX_X11_PACKAGE = "com.termux.x11"
        private const val APPINE_PACKAGE = "io.github.mthli.appine"
        private const val DISPLAY = ":1"
        private const val TAG_NAME = "apppine-x11"
        private const val X_PROXY_PORT = 6001

        // lorieEvent struct size (from lorie.h, on 64-bit)
        private const val LORIE_EVENT_SIZE = 24

        // Event types from lorie.h
        private const val EVENT_TOUCH = 5
        private const val EVENT_MOUSE = 6
        private const val EVENT_KEY = 7
        private const val EVENT_UNICODE = 10

        // X11 touch types from XIproto.h
        private const val XI_TOUCH_BEGIN = 1
        private const val XI_TOUCH_UPDATE = 2
        private const val XI_TOUCH_END = 3
    }

    private var xServerProcess: Process? = null
    private var binder: AppineX11Interface? = null
    private var connFd: ParcelFileDescriptor? = null
    private var tcpProxy: Thread? = null
    private var surfaceView: X11SurfaceView? = null
    private val executor = Executors.newSingleThreadExecutor()
    private var broadcastReceiver: BroadcastReceiver? = null

    interface Listener {
        fun onX11Ready(binder: AppineX11Interface, connFd: ParcelFileDescriptor)
        fun onX11Error(error: String)
        fun onSurfaceReady(surface: android.view.Surface)
    }

    private var listener: Listener? = null

    fun setListener(listener: Listener?) {
        this.listener = listener
    }

    fun setSurfaceView(view: X11SurfaceView) {
        surfaceView = view
    }

    fun onSurfaceDimensionsChanged(width: Int, height: Int) {
        Log.d(TAG, "Surface dimensions changed: ${width}x${height}")
    }

    /**
     * Starts the Termux X11 server. Returns true if the server was started successfully.
     */
    fun start(): Boolean {
        try {
            // Step 1: Find the termux-x11 APK path.
            val apkPath = findTermuxX11Apk() ?: run {
                listener?.onX11Error("termux-x11 app not found. Please install it from the Play Store or F-Droid.")
                return false
            }

            // Step 2: Extract the shadow dex from assets to a temporary directory.
            val shadowDexDir = File(context.cacheDir, "x11-shadow")
            shadowDexDir.mkdirs()
            val shadowDex = File(shadowDexDir, "shadow-classes.dex")
            context.assets.open("x11-shadow-classes.dex").use { input ->
                FileOutputStream(shadowDex).use { output ->
                    input.copyTo(output)
                }
            }

            // Step 3: Launch app_process with the shadow dex first, then the termux-x11 APK.
            val env = System.getenv().toMutableMap()
            env["TMPDIR"] = "/tmp"
            env["XKB_CONFIG_ROOT"] = "/usr/share/X11/xkb"
            // Also try Alpine's XKB path if the default doesn't exist.
            val alpineXkb = "/usr/share/xkeyboard-config-2"
            if (!File(alpineXkb).exists()) {
                val termuxXkb = "/data/data/com.termux/files/usr/share/X11/xkb"
                if (File(termuxXkb).exists()) {
                    env["XKB_CONFIG_ROOT"] = termuxXkb
                }
            }

            val classpath = "${shadowDex.path}:${apkPath}"
            val command = "app_process /system/bin -Djava.class.path=$classpath com.termux.x11.CmdEntryPoint -display $DISPLAY -nolisten tcp -tag $TAG_NAME"

            // Use Runtime.exec with the command as a single string, and set the environment.
            val pb = Runtime.getRuntime().exec(command)
            xServerProcess = pb

            // Step 4: Register a BroadcastReceiver to receive the ACTION_START broadcast.
            broadcastReceiver = object : BroadcastReceiver() {
                override fun onReceive(context: Context, intent: Intent) {
                    if (intent.action == "com.termux.x11.CmdEntryPoint.ACTION_START") {
                        val bundle = intent.getBundleExtra(null)
                        val binder = bundle?.getBinder(null)
                        if (binder != null) {
                            handleBinder(binder as IBinder)
                        }
                    }
                }
            }

            val filter = IntentFilter("com.termux.x11.CmdEntryPoint.ACTION_START")
            context.registerReceiver(broadcastReceiver, filter)

            return true
        } catch (e: Exception) {
            Log.e(TAG, "Failed to start X11 server", e)
            listener?.onX11Error("Failed to start X11 server: ${e.message}")
            return false
        }
    }

    private fun handleBinder(binder: IBinder) {
        try {
            val service = AppineX11Interface.Stub.asInterface(binder)
            this.binder = service

            // Get the connection fd.
            val pfd = service?.getXConnection()
            if (pfd != null) {
                connFd = pfd
                // Start the TCP proxy.
                startTcpProxy()
                // Notify the listener.
                service?.let { listener?.onX11Ready(it, pfd) }
            }
        } catch (e: Exception) {
            Log.e(TAG, "Failed to handle binder", e)
            listener?.onX11Error("Failed to establish X11 connection: ${e.message}")
        }
    }

    private fun startTcpProxy() {
        val unixSocketPath = "/tmp/.X11-unix/X1"

        tcpProxy = thread(name = "X11-TCP-Proxy") {
            try {
                val serverSocket = ServerSocket(X_PROXY_PORT, 50)
                while (!Thread.currentThread().isInterrupted) {
                    val clientSocket = serverSocket.accept()
                    executor.execute {
                        try {
                            // Connect to the Unix socket using android.system.Os.
                            val unixSocketFd = android.system.Os.socket(android.system.OsConstants.AF_UNIX, android.system.OsConstants.SOCK_STREAM, 0)

                            // Construct sockaddr_un: sun_family (uint16, AF_UNIX=1) + sun_path (108 bytes, null-terminated)
                            val addrBuffer = ByteBuffer.allocate(110)
                            addrBuffer.putShort(1) // AF_UNIX
                            val pathBytes = unixSocketPath.toByteArray()
                            addrBuffer.put(pathBytes, 0, minOf(pathBytes.size, 107))
                            addrBuffer.put(0) // null terminator
                            addrBuffer.flip()

                            // Use Os.connect with the raw sockaddr_un buffer.
                            // android.system.Os.connect expects a StructUnsockaddr, but we can pass the raw buffer.
                            // Let's try using Os.connect with a manually constructed StructUnsockaddr.
                            val sockaddr = android.system.Os.structUnsockaddr(addrBuffer)
                            android.system.Os.connect(unixSocketFd, sockaddr)

                            val tcpInput = clientSocket.getInputStream()
                            val tcpOutput = clientSocket.getOutputStream()

                            // Bridge TCP -> Unix
                            thread {
                                try {
                                    val buffer = ByteArray(8192)
                                    var n: Int
                                    while (tcpInput.read(buffer).also { n = it } != -1) {
                                        val bb = ByteBuffer.wrap(buffer, 0, n)
                                        android.system.Os.write(unixSocketFd, bb, 0, n)
                                    }
                                } catch (e: Exception) {} finally {
                                    try { clientSocket.close() } catch (e: Exception) {}
                                    try { android.system.Os.close(unixSocketFd) } catch (e: Exception) {}
                                }
                            }

                            // Bridge Unix -> TCP
                            thread {
                                try {
                                    val buffer = ByteArray(8192)
                                    val bb = ByteBuffer.wrap(buffer)
                                    var n: Int
                                    while (true) {
                                        n = android.system.Os.read(unixSocketFd, bb)
                                        if (n <= 0) break
                                        tcpOutput.write(buffer, 0, n)
                                        tcpOutput.flush()
                                    }
                                } catch (e: Exception) {} finally {
                                    try { clientSocket.close() } catch (e: Exception) {}
                                    try { android.system.Os.close(unixSocketFd) } catch (e: Exception) {}
                                }
                            }
                        } catch (e: Exception) {
                            Log.e(TAG, "Failed to bridge connection", e)
                            try { clientSocket.close() } catch (e: Exception) {}
                        }
                    }
                }
            } catch (e: Exception) {
                Log.e(TAG, "TCP proxy failed", e)
            }
        }
    }

    private fun findTermuxX11Apk(): String? {
        try {
            val process = Runtime.getRuntime().exec("pm path $TERMUX_X11_PACKAGE")
            val output = process.inputStream.bufferedReader().readText()
            process.waitFor()

            val match = Regex("package:(.+)").find(output)
            return match?.groupValues?.get(1)?.trim()
        } catch (e: Exception) {
            Log.e(TAG, "Failed to find termux-x11 APK", e)
            return null
        }
    }

    /**
     * Forwards a touch event to the X server via the connection fd.
     */
    fun sendTouchEvent(action: Int, id: Int, x: Int, y: Int) {
        val fd = connFd?.fd ?: return
        try {
            val event = ByteArray(LORIE_EVENT_SIZE)
            event[0] = EVENT_TOUCH.toByte()
            // Touch struct: type (uint16 at offset 1), id (uint16 at offset 3), x (uint16 at offset 5), y (uint16 at offset 7)
            ByteBuffer.wrap(event).order(ByteOrder.LITTLE_ENDIAN).apply {
                putShort(1, action.toShort())
                putShort(3, id.toShort())
                putShort(5, x.toShort())
                putShort(7, y.toShort())
            }
            val bb = ByteBuffer.wrap(event)
            android.system.Os.write(fd, bb, 0, LORIE_EVENT_SIZE)
        } catch (e: Exception) {
            Log.e(TAG, "Failed to send touch event", e)
        }
    }

    /**
     * Forwards a mouse event to the X server via the connection fd.
     */
    fun sendMouseEvent(x: Float, y: Float, button: Int, down: Boolean, relative: Boolean) {
        val fd = connFd?.fd ?: return
        try {
            val event = ByteArray(LORIE_EVENT_SIZE)
            event[0] = EVENT_MOUSE.toByte()
            // Mouse struct: x (float at offset 1), y (float at offset 5), detail (uint8 at offset 9), down (uint8 at offset 10), relative (uint8 at offset 11)
            ByteBuffer.wrap(event).order(ByteOrder.LITTLE_ENDIAN).apply {
                putFloat(1, x)
                putFloat(5, y)
                put(9, button.toByte())
                put(10, if (down) 1 else 0)
                put(11, if (relative) 1 else 0)
            }
            val bb = ByteBuffer.wrap(event)
            android.system.Os.write(fd, bb, 0, LORIE_EVENT_SIZE)
        } catch (e: Exception) {
            Log.e(TAG, "Failed to send mouse event", e)
        }
    }

    /**
     * Forwards a key event to the X server via the connection fd.
     */
    fun sendKeyEvent(scanCode: Int, keyCode: Int, down: Boolean) {
        val fd = connFd?.fd ?: return
        try {
            val event = ByteArray(LORIE_EVENT_SIZE)
            event[0] = EVENT_KEY.toByte()
            // Key struct: key (uint16 at offset 1), state (uint8 at offset 3)
            ByteBuffer.wrap(event).order(ByteOrder.LITTLE_ENDIAN).apply {
                putShort(1, (scanCode + 8).toShort())
                put(3, if (down) 1 else 0)
            }
            val bb = ByteBuffer.wrap(event)
            android.system.Os.write(fd, bb, 0, LORIE_EVENT_SIZE)
        } catch (e: Exception) {
            Log.e(TAG, "Failed to send key event", e)
        }
    }

    /**
     * Forwards a unicode event to the X server via the connection fd.
     */
    fun sendUnicode(codePoint: Int) {
        val fd = connFd?.fd ?: return
        try {
            val event = ByteArray(LORIE_EVENT_SIZE)
            event[0] = EVENT_UNICODE.toByte()
            // Unicode struct: code (uint32 at offset 1)
            ByteBuffer.wrap(event).order(ByteOrder.LITTLE_ENDIAN).apply {
                putInt(1, codePoint)
            }
            val bb = ByteBuffer.wrap(event)
            android.system.Os.write(fd, bb, 0, LORIE_EVENT_SIZE)
        } catch (e: Exception) {
            Log.e(TAG, "Failed to send unicode event", e)
        }
    }

    fun stop() {
        try {
            xServerProcess?.destroy()
            tcpProxy?.interrupt()
            broadcastReceiver?.let { context.unregisterReceiver(it) }
            binder = null
            connFd = null
        } catch (e: Exception) {
            Log.e(TAG, "Failed to stop X11 server", e)
        }
    }
}