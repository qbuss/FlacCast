package com.flaccast.app

import java.net.Inet4Address
import java.net.NetworkInterface

data class DiscoveredReceiver(
    val ip: String,
    val port: Int,
    val name: String
)

object NetworkUtils {

    fun getLocalIpv4Addresses(): List<String> {
        val result = mutableListOf<String>()
        try {
            val interfaces = NetworkInterface.getNetworkInterfaces() ?: return result
            while (interfaces.hasMoreElements()) {
                val iface = interfaces.nextElement()
                if (!iface.isUp || iface.isLoopback) continue
                for (ia in iface.interfaceAddresses) {
                    val addr = ia.address
                    if (addr is Inet4Address && !addr.isLoopbackAddress && !addr.isLinkLocalAddress) {
                        val ip = addr.hostAddress ?: continue
                        if (!result.contains(ip)) {
                            result.add(ip)
                        }
                    }
                }
            }
        } catch (_: Exception) {
        }
        return result
    }

    fun getSubnetBroadcastCsv(): String {
        val broadcasts = mutableListOf<String>()
        try {
            val interfaces = NetworkInterface.getNetworkInterfaces() ?: return ""
            while (interfaces.hasMoreElements()) {
                val iface = interfaces.nextElement()
                if (!iface.isUp || iface.isLoopback) continue
                for (ia in iface.interfaceAddresses) {
                    val bcast = ia.broadcast
                    if (bcast is Inet4Address) {
                        val ip = bcast.hostAddress ?: continue
                        if (!broadcasts.contains(ip)) {
                            broadcasts.add(ip)
                        }
                    }
                }
            }
        } catch (_: Exception) {
        }
        return broadcasts.joinToString(",")
    }

    fun parseDiscoveryOutput(raw: String, excludeLocalIps: Set<String> = emptySet()): List<DiscoveredReceiver> {
        if (raw.isBlank()) return emptyList()
        val list = mutableListOf<DiscoveredReceiver>()
        for (line in raw.lineSequence()) {
            val parts = line.trim().split("|")
            if (parts.size >= 3) {
                val ip = parts[0].trim()
                val port = parts[1].trim().toIntOrNull() ?: continue
                val name = parts[2].trim()
                if (ip.isNotEmpty() && ip !in excludeLocalIps) {
                    list.add(DiscoveredReceiver(ip, port, name))
                }
            }
        }
        return list
    }
}
