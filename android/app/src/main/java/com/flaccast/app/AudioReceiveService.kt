package com.flaccast.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.os.Process
import androidx.core.app.NotificationCompat
import java.util.concurrent.atomic.AtomicBoolean

data class ReceiveTelemetry(
    val listening: Boolean = false,
    val streamActive: Boolean = false,
    val status: String = "Receiver stopped.",
    val port: Int = 55100,
    val sender: String = "",
    val codecLabel: String = "—",
    val sampleRate: Int = 48000,
    val channels: Int = 2,
    val netKbps: Double = 0.0,
    val rawKbps: Double = 0.0,
    val compPct: Double = 0.0,
    val bufferedMs: Double = 0.0,
    val packetsRx: Long = 0,
    val packetsLost: Long = 0,
    val volumePct: Int = 100,
    val muted: Boolean = false,
    val targetLatencyMs: Int = 25
)

class AudioReceiveService : Service() {

    companion object {
        const val ACTION_START = "com.flaccast.app.ACTION_RX_START"
        const val ACTION_STOP = "com.flaccast.app.ACTION_RX_STOP"
        const val ACTION_SET_LATENCY = "com.flaccast.app.ACTION_RX_LATENCY"
        const val ACTION_SET_VOLUME = "com.flaccast.app.ACTION_RX_VOLUME"
        const val ACTION_SET_MUTE = "com.flaccast.app.ACTION_RX_MUTE"

        const val EXTRA_PORT = "rx_port"
        const val EXTRA_LATENCY_MS = "rx_latency_ms"
        const val EXTRA_VOLUME_PCT = "rx_volume_pct"
        const val EXTRA_MUTED = "rx_muted"

        private const val CHANNEL_ID = "flaccast_receive"
        private const val NOTIF_ID = 1002
        private const val OUTPUT_SAMPLE_RATE = 48000
        private const val FRAMES_PER_WRITE = 256

        @Volatile
        var telemetry: ReceiveTelemetry = ReceiveTelemetry()
            private set
    }

    private val running = AtomicBoolean(false)
    private var playThread: Thread? = null
    private var audioTrack: AudioTrack? = null
    @Volatile
    private var nativeHandle: Long = 0L
    private var wifiLock: WifiManager.WifiLock? = null
    private var multicastLock: WifiManager.MulticastLock? = null
    private var wakeLock: PowerManager.WakeLock? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // Ensure Ed25519 identity is loaded even if service started directly
        val modelName = "${Build.MODEL.ifBlank { "Android" }} (Android)"
        NativeStreamer.nativeInitAuth(filesDir.absolutePath, modelName)

        when (intent?.action) {
            ACTION_STOP -> {
                stopReceiving("Receiver stopped.")
                stopSelf()
            }
            ACTION_SET_LATENCY -> {
                val ms = intent.getIntExtra(EXTRA_LATENCY_MS, 25)
                val h = nativeHandle
                if (h != 0L) {
                    NativeStreamer.nativeReceiverSetLatency(h, ms)
                }
            }
            ACTION_SET_VOLUME -> {
                val vol = intent.getIntExtra(EXTRA_VOLUME_PCT, 100).coerceIn(0, 200)
                val h = nativeHandle
                if (h != 0L) {
                    NativeStreamer.nativeReceiverSetVolume(h, vol)
                }
                telemetry = telemetry.copy(volumePct = vol)
            }
            ACTION_SET_MUTE -> {
                val muted = intent.getBooleanExtra(EXTRA_MUTED, false)
                val h = nativeHandle
                if (h != 0L) {
                    NativeStreamer.nativeReceiverSetMute(h, muted)
                }
                telemetry = telemetry.copy(muted = muted)
            }
            ACTION_START -> {
                val port = intent.getIntExtra(EXTRA_PORT, 55100)
                val latencyMs = intent.getIntExtra(EXTRA_LATENCY_MS, 25)
                val volPct = intent.getIntExtra(EXTRA_VOLUME_PCT, 100).coerceIn(0, 200)
                val muted = intent.getBooleanExtra(EXTRA_MUTED, false)
                startReceiving(port, latencyMs, volPct, muted)
            }
        }
        return START_NOT_STICKY
    }

    private fun startReceiving(port: Int, latencyMs: Int, volPct: Int, muted: Boolean) {
        stopReceiving(null)

        createNotificationChannel()
        val notif = buildNotification("Listening on UDP :$port (discoverable on LAN)")
        startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)

        val deviceLabel = "${Build.MODEL.ifBlank { "Android" }} (Android)"
        val handle = NativeStreamer.nativeReceiverStart(port, deviceLabel, latencyMs)
        if (handle == 0L) {
            failAndStop("Could not bind UDP port $port")
            return
        }
        NativeStreamer.nativeReceiverSetVolume(handle, volPct)
        NativeStreamer.nativeReceiverSetMute(handle, muted)

        val minBuf = AudioTrack.getMinBufferSize(
            OUTPUT_SAMPLE_RATE,
            AudioFormat.CHANNEL_OUT_STEREO,
            AudioFormat.ENCODING_PCM_16BIT
        ).coerceAtLeast(FRAMES_PER_WRITE * 2 * 2)
        val bufferBytes = maxOf(minBuf, FRAMES_PER_WRITE * 2 * 2 * 2)

        val track = try {
            AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(OUTPUT_SAMPLE_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                        .build()
                )
                .setTransferMode(AudioTrack.MODE_STREAM)
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .setBufferSizeInBytes(bufferBytes)
                .build()
        } catch (e: Exception) {
            NativeStreamer.nativeReceiverStop(handle)
            failAndStop("AudioTrack init failed: ${e.message}")
            return
        }

        if (track.state != AudioTrack.STATE_INITIALIZED) {
            track.release()
            NativeStreamer.nativeReceiverStop(handle)
            failAndStop("AudioTrack failed to initialize")
            return
        }

        nativeHandle = handle
        audioTrack = track
        acquireLocks()

        running.set(true)
        telemetry = ReceiveTelemetry(
            listening = true,
            streamActive = false,
            status = "Listening on UDP :$port — waiting for sender...",
            port = port,
            volumePct = volPct,
            muted = muted,
            targetLatencyMs = latencyMs
        )

        playThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
            val pcmBuf = ShortArray(FRAMES_PER_WRITE * 2)
            var lastStatsAt = System.currentTimeMillis()

            try {
                track.play()
                while (running.get()) {
                    val count = NativeStreamer.nativeReceiverReadAudio(handle, pcmBuf, FRAMES_PER_WRITE)
                    if (count > 0) {
                        track.write(pcmBuf, 0, count, AudioTrack.WRITE_BLOCKING)
                    }

                    val now = System.currentTimeMillis()
                    if (now - lastStatsAt >= 300L) {
                        lastStatsAt = now
                        val s = NativeStreamer.nativeReceiverGetStats(handle)
                        val c = NativeStreamer.nativeReceiverGetControls(handle)
                        if (s.size >= 10 && c.size >= 4) {
                            val active = s[0] == 1L
                            val sender = if (active) NativeStreamer.nativeReceiverGetSender(handle) else ""
                            val codecName = when (s[7].toInt()) {
                                0 -> "FLAC (lossless)"
                                1 -> "PCM 16-bit (raw)"
                                else -> "—"
                            }
                            telemetry = ReceiveTelemetry(
                                listening = true,
                                streamActive = active,
                                status = if (active) "LIVE from $sender" else "Listening on UDP :$port — waiting for sender...",
                                port = port,
                                sender = sender,
                                codecLabel = if (active) codecName else "—",
                                sampleRate = s[8].toInt(),
                                channels = s[9].toInt(),
                                netKbps = s[3] / 10.0,
                                rawKbps = s[4] / 10.0,
                                compPct = s[5] / 10.0,
                                bufferedMs = s[6] / 10.0,
                                packetsRx = s[1],
                                packetsLost = s[2],
                                volumePct = c[0].toInt(),
                                muted = c[1] == 1L,
                                targetLatencyMs = c[2].toInt()
                            )
                        }
                    }
                }
            } catch (e: Exception) {
                telemetry = telemetry.copy(listening = false, streamActive = false, status = "Playback error: ${e.message}")
            }
        }, "flaccast-android-play").also { it.start() }
    }

    private fun acquireLocks() {
        try {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            wifiLock = wm?.createWifiLock(
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY,
                "FlacCast:RxLowLatencyWifi"
            )?.apply {
                setReferenceCounted(false)
                acquire()
            }
            multicastLock = wm?.createMulticastLock("FlacCast:RxDiscovery")?.apply {
                setReferenceCounted(false)
                acquire()
            }
        } catch (_: Exception) {
        }
        try {
            val pm = getSystemService(Context.POWER_SERVICE) as? PowerManager
            wakeLock = pm?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "FlacCast:RxWake")?.apply {
                setReferenceCounted(false)
                acquire(6 * 60 * 60 * 1000L)
            }
        } catch (_: Exception) {
        }
    }

    private fun releaseLocks() {
        try {
            if (multicastLock?.isHeld == true) multicastLock?.release()
        } catch (_: Exception) {
        }
        multicastLock = null
        try {
            if (wifiLock?.isHeld == true) wifiLock?.release()
        } catch (_: Exception) {
        }
        wifiLock = null
        try {
            if (wakeLock?.isHeld == true) wakeLock?.release()
        } catch (_: Exception) {
        }
        wakeLock = null
    }

    private fun failAndStop(reason: String) {
        stopReceiving(reason)
        stopSelf()
    }

    private fun stopReceiving(finalStatus: String?) {
        running.set(false)

        try {
            audioTrack?.pause()
            audioTrack?.flush()
            audioTrack?.stop()
        } catch (_: Exception) {
        }

        try {
            playThread?.join(500)
        } catch (_: Exception) {
        }
        playThread = null

        try {
            audioTrack?.release()
        } catch (_: Exception) {
        }
        audioTrack = null

        val h = nativeHandle
        nativeHandle = 0L
        if (h != 0L) {
            NativeStreamer.nativeReceiverStop(h)
        }

        releaseLocks()
        if (finalStatus != null) {
            telemetry = ReceiveTelemetry(listening = false, streamActive = false, status = finalStatus)
        }
    }

    override fun onDestroy() {
        stopReceiving("Receiver stopped.")
        super.onDestroy()
    }

    private fun createNotificationChannel() {
        val channel = NotificationChannel(
            CHANNEL_ID,
            "FlacCast Audio Receiver",
            NotificationManager.IMPORTANCE_LOW
        )
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(channel)
    }

    private fun buildNotification(text: String): Notification {
        val openIntent = Intent(this, MainActivity::class.java)
        val openPending = PendingIntent.getActivity(
            this,
            10,
            openIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        val stopIntent = Intent(this, AudioReceiveService::class.java).apply {
            action = ACTION_STOP
        }
        val stopPending = PendingIntent.getService(
            this,
            11,
            stopIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("FlacCast Receiver Active")
            .setContentText(text)
            .setSmallIcon(R.drawable.ic_launcher_fg)
            .setOngoing(true)
            .setContentIntent(openPending)
            .addAction(0, "Stop", stopPending)
            .build()
    }
}
