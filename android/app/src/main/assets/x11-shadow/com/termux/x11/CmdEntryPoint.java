package com.termux.x11;

import static android.system.Os.getuid;

import android.annotation.SuppressLint;
import android.app.IActivityManager;
import android.app.PendingIntent;
import android.content.Context;
import android.content.IIntentReceiver;
import android.content.IIntentSender;
import android.content.Intent;
import android.os.Binder;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;
import android.util.Log;
import android.view.Surface;

import androidx.annotation.Keep;

import dalvik.annotation.optimization.CriticalNative;

import java.io.OutputStream;
import java.io.PrintStream;
import java.lang.reflect.Method;
import java.net.URL;

/**
 * Shadow class for Appine's Termux X11 integration. Identical to termux-x11's CmdEntryPoint
 * except createIntent targets Appine's package so the ACTION_START broadcast reaches Appine.
 */
@Keep @SuppressLint({"StaticFieldLeak", "UnsafeDynamicallyLoadedCode"})
public class CmdEntryPoint extends ICmdEntryInterface.Stub {
    public static final String ACTION_START = "com.termux.x11.CmdEntryPoint.ACTION_START";
    public static final String EXTRA_DOCUMENT_TAG = "document_tag";
    static final Handler handler;
    public static Context ctx;
    private final Intent intent = createIntent(this);
    private boolean broadcastPending;

    public static void main(String[] args) {
        try {
            Method setExitWithoutCleanup = Class.forName("com.android.internal.os.RuntimeInit").getDeclaredMethod("nativeSetExitWithoutCleanup", boolean.class);
            setExitWithoutCleanup.setAccessible(true);
            setExitWithoutCleanup.invoke(null, true);
        } catch (ReflectiveOperationException e) {
            Log.e("CmdEntryPoint", "Failed to disable static destructors at exit", e);
        }

        if (args.length > 0 && "--client-info".equals(args[0]))
            System.exit(printClientInfo(args) ? 0 : 1);

        initEntryPoint();
        Log.i("CmdEntryPoint", "commit appine-x11-shadow");
        handler.post(() -> new CmdEntryPoint(args));
        Looper.loop();
    }

    CmdEntryPoint(String[] args) {
        if (!start(args))
            System.exit(1);
    }

    void setDocumentTag(String tag) {
        if (tag != null)
            intent.putExtra(EXTRA_DOCUMENT_TAG, tag);
    }

    @SuppressLint({"WrongConstant", "PrivateApi"})
    private static Intent createIntent(IBinder binder) {
        Bundle bundle = new Bundle();
        bundle.putBinder(null, binder);

        Intent intent = new Intent(ACTION_START);
        intent.putExtra(null, bundle);
        // Shadowed: target Appine's package so the broadcast reaches Appine, not com.termux.x11.
        intent.setPackage("io.github.mthli.appine");

        if (getuid() == 0 || getuid() == 2000)
            intent.setFlags(0x00400000 /* FLAG_RECEIVER_FROM_SHELL */);

        return intent;
    }

    private void sendBroadcast() {
        synchronized (this) {
            if (broadcastPending)
                return;
            broadcastPending = true;
        }
        handler.postDelayed(() -> {
            synchronized (this) { broadcastPending = false; }
            sendBroadcast(intent);
        }, 250);
    }

    static void sendBroadcast(Intent intent) {
        try {
            ctx.sendBroadcast(intent);
        } catch (Exception e) {
            if (e instanceof NullPointerException && ctx == null)
                Log.i("Broadcast", "Context is null, falling back to manual broadcasting");
            else
                Log.e("Broadcast", "Falling back to manual broadcasting, failed to broadcast intent through Context:", e);
            sendBroadcastManually(intent);
        }
    }

    private static void sendBroadcastManually(Intent intent) {
        String packageName;
        try {
            packageName = android.app.ActivityThread.getPackageManager().getPackagesForUid(getuid())[0];
        } catch (RemoteException ex) {
            throw new RuntimeException(ex);
        }
        IActivityManager am;
        try {
            am = (IActivityManager) android.app.ActivityManager.class
                    .getMethod("getService")
                    .invoke(null);
        } catch (Exception e2) {
            try {
                am = (IActivityManager) Class.forName("android.app.ActivityManagerNative")
                        .getMethod("getDefault")
                        .invoke(null);
            } catch (Exception e3) {
                throw new RuntimeException(e3);
            }
        }

        assert am != null;
        IIntentSender sender = am.getIntentSender(1, packageName, null, null, 0, new Intent[] { intent },
                null, PendingIntent.FLAG_CANCEL_CURRENT | PendingIntent.FLAG_ONE_SHOT, null, 0);
        IIntentReceiver receiver = new IIntentReceiver.Stub() {
            @Override public void performReceive(Intent i, int r, String d, Bundle e, boolean o, boolean s, int a) {}
        };
        try {
            for (java.lang.reflect.Method send : IIntentSender.class.getMethods()) {
                if (!"send".equals(send.getName()))
                    continue;
                Class<?>[] types = send.getParameterTypes();
                Object[] args = new Object[types.length];
                for (int i = 0; i < types.length; i++)
                    args[i] = types[i].isPrimitive() ? java.lang.reflect.Array.get(java.lang.reflect.Array.newInstance(types[i], 1), 0)
                            : types[i] == Intent.class ? intent : types[i] == IIntentReceiver.class ? receiver : null;
                send.invoke(sender, args);
                return;
            }
            throw new NoSuchMethodException("IIntentSender.send");
        } catch (Exception ex) {
            throw new RuntimeException(ex);
        }
    }

    private void sendBroadcastDelayed() {
        if (!connected())
            sendBroadcast(intent);

        handler.postDelayed(this::sendBroadcastDelayed, 1000);
    }

    @SuppressLint("DiscouragedPrivateApi")
    public static Context createContext() {
        Context context;
        PrintStream err = System.err;
        try {
            java.lang.reflect.Field f = Class.forName("sun.misc.Unsafe").getDeclaredField("theUnsafe");
            f.setAccessible(true);
            Object unsafe = f.get(null);
            System.setErr(new PrintStream(new OutputStream() { public void write(int arg0) {} }));
            if (System.getenv("OLD_CONTEXT") != null) {
                context = android.app.ActivityThread.systemMain().getSystemContext();
            } else {
                context = ((android.app.ActivityThread) Class.
                        forName("sun.misc.Unsafe").
                        getMethod("allocateInstance", Class.class).
                        invoke(unsafe, android.app.ActivityThread.class))
                        .getSystemContext();
            }
        } catch (Exception e) {
            Log.e("Context", "Failed to instantiate context:", e);
            context = null;
        } finally {
            System.setErr(err);
        }
        return context;
    }

    public native boolean start(String[] args);
    public native void windowChanged(Surface surface);
    public native void cursorWindowChanged(Surface surface);
    public native ParcelFileDescriptor getXConnection();
    public native ParcelFileDescriptor getLogcatOutput();
    public native void reportFatalError(String message);
    public boolean isProbing() { return false; }
    public void probeDrawn(int pixel) {}
    @CriticalNative private static native boolean connected();

    static {
        try {
            if (Looper.getMainLooper() == null)
                Looper.prepareMainLooper();
        } catch (Exception e) {
            Log.e("CmdEntryPoint", "Something went wrong when preparing MainLooper", e);
        }
        handler = new Handler();
    }

    private static void initEntryPoint() {
        ctx = createContext();

        String path = "lib/" + (android.os.Process.is64Bit() ? Build.SUPPORTED_64_BIT_ABIS[0] : Build.SUPPORTED_32_BIT_ABIS[0]) + "/libXlorie.so";
        ClassLoader loader = CmdEntryPoint.class.getClassLoader();
        URL res = loader != null ? loader.getResource(path) : null;
        String libPath = res != null ? res.getFile().replace("file:", "") : null;
        if (libPath != null) {
            try {
                System.load(libPath);
            } catch (Exception e) {
                Log.e("CmdEntryPoint", "Failed to dlopen " + libPath, e);
                System.err.println("Failed to load native library.");
                System.exit(134);
            }
        }
    }
}