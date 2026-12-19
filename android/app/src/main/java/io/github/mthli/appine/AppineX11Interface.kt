package io.github.mthli.appine

import android.os.Binder
import android.os.IBinder
import android.os.IInterface
import android.os.Parcel
import android.os.ParcelFileDescriptor
import android.os.RemoteException
import android.view.Surface

/**
 * Minimal AIDL-compatible interface for the Termux X11 CmdEntryPoint binder.
 * This is a hand-written stub that matches the AIDL interface from termux-x11.
 */
interface AppineX11Interface : IInterface {
    fun getXConnection(): ParcelFileDescriptor?
    fun getLogcatOutput(): ParcelFileDescriptor?
    fun reportFatalError(message: String)
    fun windowChanged(surface: Surface?)
    fun cursorWindowChanged(surface: Surface?)
    fun isProbing(): Boolean
    fun probeDrawn(pixel: Int)

    abstract class Stub : Binder(), AppineX11Interface {
        companion object {
            const val DESCRIPTOR = "com.termux.x11.ICmdEntryInterface"

            fun asInterface(obj: IBinder?): AppineX11Interface? {
                if (obj == null) return null
                val iin = obj.queryLocalInterface(DESCRIPTOR)
                return if (iin is AppineX11Interface) iin else Proxy(obj)
            }
        }

        override fun asBinder(): IBinder = this

        override fun onTransact(code: Int, data: Parcel, reply: Parcel?, flags: Int): Boolean {
            when (code) {
                1 -> { // TRANSACTION_getXConnection
                    data.enforceInterface(DESCRIPTOR)
                    val result = getXConnection()
                    reply!!.writeNoException()
                    reply.writeTypedObject(result, 0)
                    return true
                }
                2 -> { // TRANSACTION_getLogcatOutput
                    data.enforceInterface(DESCRIPTOR)
                    val result = getLogcatOutput()
                    reply!!.writeNoException()
                    reply.writeTypedObject(result, 0)
                    return true
                }
                3 -> { // TRANSACTION_reportFatalError
                    data.enforceInterface(DESCRIPTOR)
                    val message = data.readString() ?: ""
                    reportFatalError(message)
                    reply!!.writeNoException()
                    return true
                }
                4 -> { // TRANSACTION_windowChanged
                    data.enforceInterface(DESCRIPTOR)
                    val surface = data.readTypedObject(Surface.CREATOR)
                    windowChanged(surface)
                    reply!!.writeNoException()
                    return true
                }
                5 -> { // TRANSACTION_cursorWindowChanged
                    data.enforceInterface(DESCRIPTOR)
                    val surface = data.readTypedObject(Surface.CREATOR)
                    cursorWindowChanged(surface)
                    reply!!.writeNoException()
                    return true
                }
                6 -> { // TRANSACTION_isProbing
                    data.enforceInterface(DESCRIPTOR)
                    val result = isProbing()
                    reply!!.writeNoException()
                    reply.writeInt(if (result) 1 else 0)
                    return true
                }
                7 -> { // TRANSACTION_probeDrawn
                    data.enforceInterface(DESCRIPTOR)
                    val pixel = data.readInt()
                    probeDrawn(pixel)
                    reply!!.writeNoException()
                    return true
                }
            }
            return super.onTransact(code, data, reply, flags)
        }

        private class Proxy(private val remote: IBinder) : AppineX11Interface {
            override fun asBinder(): IBinder = remote

            override fun getXConnection(): ParcelFileDescriptor? {
                val data = Parcel.obtain()
                val reply = Parcel.obtain()
                try {
                    data.writeInterfaceToken(DESCRIPTOR)
                    remote.transact(1, data, reply, 0)
                    reply.readException()
                    return reply.readTypedObject(ParcelFileDescriptor.CREATOR)
                } finally {
                    reply.recycle()
                    data.recycle()
                }
            }

            override fun getLogcatOutput(): ParcelFileDescriptor? {
                val data = Parcel.obtain()
                val reply = Parcel.obtain()
                try {
                    data.writeInterfaceToken(DESCRIPTOR)
                    remote.transact(2, data, reply, 0)
                    reply.readException()
                    return reply.readTypedObject(ParcelFileDescriptor.CREATOR)
                } finally {
                    reply.recycle()
                    data.recycle()
                }
            }

            override fun reportFatalError(message: String) {
                val data = Parcel.obtain()
                val reply = Parcel.obtain()
                try {
                    data.writeInterfaceToken(DESCRIPTOR)
                    data.writeString(message)
                    remote.transact(3, data, reply, 0)
                    reply.readException()
                } finally {
                    reply.recycle()
                    data.recycle()
                }
            }

            override fun windowChanged(surface: Surface?) {
                val data = Parcel.obtain()
                val reply = Parcel.obtain()
                try {
                    data.writeInterfaceToken(DESCRIPTOR)
                    data.writeTypedObject(surface, 0)
                    remote.transact(4, data, reply, 0)
                    reply.readException()
                } finally {
                    reply.recycle()
                    data.recycle()
                }
            }

            override fun cursorWindowChanged(surface: Surface?) {
                val data = Parcel.obtain()
                val reply = Parcel.obtain()
                try {
                    data.writeInterfaceToken(DESCRIPTOR)
                    data.writeTypedObject(surface, 0)
                    remote.transact(5, data, reply, 0)
                    reply.readException()
                } finally {
                    reply.recycle()
                    data.recycle()
                }
            }

            override fun isProbing(): Boolean {
                val data = Parcel.obtain()
                val reply = Parcel.obtain()
                try {
                    data.writeInterfaceToken(DESCRIPTOR)
                    remote.transact(6, data, reply, 0)
                    reply.readException()
                    return reply.readInt() != 0
                } finally {
                    reply.recycle()
                    data.recycle()
                }
            }

            override fun probeDrawn(pixel: Int) {
                val data = Parcel.obtain()
                val reply = Parcel.obtain()
                try {
                    data.writeInterfaceToken(DESCRIPTOR)
                    data.writeInt(pixel)
                    remote.transact(7, data, reply, 0)
                    reply.readException()
                } finally {
                    reply.recycle()
                    data.recycle()
                }
            }
        }
    }
}