package org.barfoo.remote

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import android.os.Handler
import android.os.Looper
import androidx.compose.runtime.mutableStateListOf
import java.net.Inet4Address
import java.net.InetAddress

/** Finds barfoo players on the local network (mDNS / DNS-SD service `_barfoo._tcp`), or the servers of another [service]. */
class Discovery(context: Context, private val service: String = "_barfoo._tcp") {
    val players = mutableStateListOf<Player>()

    private val nsd = context.getSystemService(Context.NSD_SERVICE) as NsdManager
    private val main = Handler(Looper.getMainLooper())
    private val pending = ArrayDeque<NsdServiceInfo>()
    private var resolving = false
    private var listener: NsdManager.DiscoveryListener? = null

    fun start() {
        if (listener != null) return
        players.clear()
        val l = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(type: String) {}
            override fun onDiscoveryStopped(type: String) {}
            override fun onStartDiscoveryFailed(type: String, code: Int) {
                main.post { listener = null }
            }
            override fun onStopDiscoveryFailed(type: String, code: Int) {}
            override fun onServiceFound(info: NsdServiceInfo) {
                main.post {
                    pending.addLast(info)
                    resolveNext()
                }
            }
            override fun onServiceLost(info: NsdServiceInfo) {
                main.post { players.removeAll { it.name == info.serviceName } }
            }
        }
        listener = l
        nsd.discoverServices(service, NsdManager.PROTOCOL_DNS_SD, l)
    }

    fun stop() {
        listener?.let { runCatching { nsd.stopServiceDiscovery(it) } }
        listener = null
        pending.clear()
    }

    // Older Android versions resolve only one service at a time, so they are queued.
    private fun resolveNext() {
        if (resolving) return
        val info = pending.removeFirstOrNull() ?: return
        resolving = true
        val done = object : NsdManager.ResolveListener {
            override fun onResolveFailed(info: NsdServiceInfo, code: Int) {
                main.post {
                    resolving = false
                    resolveNext()
                }
            }
            override fun onServiceResolved(info: NsdServiceInfo) {
                main.post {
                    address(info)?.hostAddress?.let { host ->
                        players.removeAll { it.name == info.serviceName }
                        players.add(Player(info.serviceName, host.substringBefore('%'), info.port))
                    }
                    resolving = false
                    resolveNext()
                }
            }
        }
        @Suppress("DEPRECATION")
        nsd.resolveService(info, done)
    }

    private fun address(info: NsdServiceInfo): InetAddress? {
        if (Build.VERSION.SDK_INT >= 34) {
            val all = info.hostAddresses
            return all.firstOrNull { it is Inet4Address } ?: all.firstOrNull()
        }
        @Suppress("DEPRECATION")
        return info.host
    }
}
