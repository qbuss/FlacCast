package com.flaccast.app

import android.content.Context
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build

data class MicDeviceOption(
    val id: Int, // -1 = System Default
    val label: String,
    val isBuiltIn: Boolean,
    val isBluetooth: Boolean
) {
    override fun toString(): String = label
}

object AudioDeviceUtils {

    /**
     * Lists all real microphone inputs on this Android device, placing Built-in Microphone(s)
     * first so users listening on Bluetooth/wired headphones can easily avoid the headset mic.
     */
    fun listInputMicrophones(context: Context): List<MicDeviceOption> {
        val am = context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
            ?: return listOf(MicDeviceOption(-1, "System Default Mic", isBuiltIn = false, isBluetooth = false))

        val rawDevices = am.getDevices(AudioManager.GET_DEVICES_INPUTS)
        val builtIns = mutableListOf<MicDeviceOption>()
        val others = mutableListOf<MicDeviceOption>()

        for (dev in rawDevices) {
            if (!dev.isSource) continue
            val type = dev.type
            val isBleHeadset = Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                type == AudioDeviceInfo.TYPE_BLE_HEADSET

            val baseLabel = when {
                type == AudioDeviceInfo.TYPE_BUILTIN_MIC -> "Built-in Microphone"
                type == AudioDeviceInfo.TYPE_WIRED_HEADSET -> "Wired Headset Mic"
                type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "Bluetooth Headset Mic"
                isBleHeadset -> "Bluetooth LE Headset Mic"
                type == AudioDeviceInfo.TYPE_USB_HEADSET -> "USB Headset Mic"
                type == AudioDeviceInfo.TYPE_USB_DEVICE -> "USB Audio Mic"
                type == AudioDeviceInfo.TYPE_LINE_ANALOG -> "Line-In (Analog)"
                type == AudioDeviceInfo.TYPE_LINE_DIGITAL -> "Line-In (Digital)"
                else -> continue // skip telephony, remote_submix, fm_tuner, etc.
            }

            val prod = dev.productName?.toString()?.trim().orEmpty()
            val addr = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                dev.address.trim()
            } else {
                ""
            }

            val label = when {
                type == AudioDeviceInfo.TYPE_BUILTIN_MIC -> {
                    if (addr.isNotEmpty() && addr != "0") "$baseLabel ($addr)" else baseLabel
                }
                prod.isNotEmpty() && !prod.equals(Build.MODEL, ignoreCase = true) -> {
                    "$baseLabel ($prod)"
                }
                else -> baseLabel
            }

            val opt = MicDeviceOption(
                id = dev.id,
                label = label,
                isBuiltIn = type == AudioDeviceInfo.TYPE_BUILTIN_MIC,
                isBluetooth = type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO || isBleHeadset
            )
            if (opt.isBuiltIn) {
                builtIns.add(opt)
            } else {
                others.add(opt)
            }
        }

        // Prioritize primary/bottom built-in mic ahead of rear/top noise-cancelling mics
        builtIns.sortBy { opt ->
            val low = opt.label.lowercase()
            when {
                low.contains("bottom") || low.contains("main") -> 0
                !low.contains("(") -> 1
                low.contains("back") || low.contains("rear") || low.contains("top") -> 3
                else -> 2
            }
        }

        val out = mutableListOf<MicDeviceOption>()
        out.addAll(builtIns)
        out.addAll(others)
        out.add(MicDeviceOption(-1, "System Default (Auto)", isBuiltIn = false, isBluetooth = false))
        return out
    }

    fun findInputDeviceById(context: Context, deviceId: Int): AudioDeviceInfo? {
        if (deviceId <= 0) return null
        val am = context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager ?: return null
        return am.getDevices(AudioManager.GET_DEVICES_INPUTS).firstOrNull { it.id == deviceId }
    }

    fun describeDevice(dev: AudioDeviceInfo?): String {
        if (dev == null) return "Auto"
        return when (dev.type) {
            AudioDeviceInfo.TYPE_BUILTIN_MIC -> {
                val addr = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) dev.address.trim() else ""
                if (addr.isNotEmpty() && addr != "0") "Built-in Mic ($addr)" else "Built-in Mic"
            }
            AudioDeviceInfo.TYPE_WIRED_HEADSET -> "Wired Headset Mic"
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "Bluetooth Mic"
            AudioDeviceInfo.TYPE_USB_HEADSET, AudioDeviceInfo.TYPE_USB_DEVICE -> "USB Mic"
            else -> dev.productName?.toString()?.takeIf { it.isNotBlank() } ?: "Mic #${dev.id}"
        }
    }
}
