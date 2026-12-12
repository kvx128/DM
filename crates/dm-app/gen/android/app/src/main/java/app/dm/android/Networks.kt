package app.dm.android

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import java.net.Inet4Address
import org.json.JSONArray
import org.json.JSONObject

/**
 * dm: the phone's networks, for the Rust side (crates/dm-app/src/android.rs), which
 * calls [json] through JNI.
 *
 * Android turns mobile data off while Wi-Fi is connected unless an app asks for it,
 * so the first call also asks Android to keep a mobile-data network up. Nothing is
 * sent over it until dm downloads over it.
 */
object Networks {
    private var cellular: ConnectivityManager.NetworkCallback? = null

    @JvmStatic
    fun json(context: Context): String {
        val cm = context.getSystemService(ConnectivityManager::class.java)
        keepCellular(cm)
        val out = JSONArray()
        @Suppress("DEPRECATION")
        for (n in cm.allNetworks) {
            val caps = cm.getNetworkCapabilities(n) ?: continue
            val lp = cm.getLinkProperties(n) ?: continue
            if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)) continue
            val ipv4 = lp.linkAddresses.map { it.address }.firstOrNull { it is Inet4Address }?.hostAddress
            val transport = when {
                caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> "vpn"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
                else -> "other"
            }
            out.put(JSONObject().apply {
                put("handle", n.networkHandle)
                put("device", lp.interfaceName ?: "")
                put("transport", transport)
                put("ipv4", ipv4 ?: JSONObject.NULL)
                put("validated", caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED))
                put("down_kbps", caps.linkDownstreamBandwidthKbps)
                put("metered", !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED))
            })
        }
        return out.toString()
    }

    @Synchronized
    private fun keepCellular(cm: ConnectivityManager) {
        if (cellular != null) return
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        val callback = object : ConnectivityManager.NetworkCallback() {}
        try {
            cm.requestNetwork(request, callback)
            cellular = callback
        } catch (e: SecurityException) {
            // Without CHANGE_NETWORK_STATE: only the networks Android keeps up anyway.
        } catch (e: RuntimeException) {
            // Too many requests, say: same.
        }
    }
}
