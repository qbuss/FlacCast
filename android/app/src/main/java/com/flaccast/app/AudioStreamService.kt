package com.flaccast.app

import android.annotation.SuppressLint
import android.app.Activity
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
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaRecorder
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.os.Process
import androidx.core.app.NotificationCompat
import java.util.concurrent.atomic.AtomicBoolean

data class StreamTelemetry(
    val running: Boolean = false,
    val status: String = "Gotowy do streamowania.",
    val packetsSent: Long = 0,
    val netKbps: Double = 0.0,
    val rawKbps: Double = 0.0,
    val compPct: Double = 0.0,
    val rttMs: Double = -1.0,
    val modeLabel: String = ""
)

class AudioStreamService : Service() {

    companion object {
        const val ACTION_START = "com.flaccast.app.ACTION_START"
        const val ACTION_STOP = "com.flaccast.app.ACTION_STOP"

        const val EXTRA_IP = "ip"
        const val EXTRA_PORT = "port"
        const val EXTRA_USE_FLAC = "use_flac"
        const val EXTRA_BLOCK_SIZE = "block_size"
        const val EXTRA_SYSTEM_AUDIO = "system_audio"
        const val EXTRA_PROJ_RESULT_CODE = "proj_result_code"
        const val EXTRA_PROJ_DATA = "proj_data"

        private const val CHANNEL_ID = "flaccast_stream"
        private const val NOTIF_ID = 1001
        private const val SAMPLE_RATE = 48000

        @Volatile
        var telemetry: StreamTelemetry = StreamTelemetry()
            private set
    }

    private val running = AtomicBoolean(false)
    private var workerThread: Thread? = null
    private var mediaProjection: MediaProjection? = null
    private var audioRecord: AudioRecord? = null
    private var nativeHandle: Long = 0L
    private var wifiLock: WifiManager.WifiLock? = null
    private var wakeLock: PowerManager.WakeLock? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopStreaming("Zatrzymano stream.")
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_START -> {
                val ip = intent.getStringExtra(EXTRA_IP)?.trim().orEmpty()
                val port = intent.getIntExtra(EXTRA_PORT, 55100)
                val useFlac = intent.getBooleanExtra(EXTRA_USE_FLAC, true)
                val blockSize = intent.getIntExtra(EXTRA_BLOCK_SIZE, 256)
                val systemAudio = intent.getBooleanExtra(EXTRA_SYSTEM_AUDIO, true)
                val projCode = intent.getIntExtra(EXTRA_PROJ_RESULT_CODE, Activity.RESULT_CANCELED)
                @Suppress("DEPRECATION")
                val projData: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(EXTRA_PROJ_DATA, Intent::class.java)
                } else {
                    intent.getParcelableExtra(EXTRA_PROJ_DATA)
                }

                startStreaming(ip, port, useFlac, blockSize, systemAudio, projCode, projData)
            }
        }
        return START_NOT_STICKY
    }

    @SuppressLint("MissingPermission")
    private fun startStreaming(
        ip: String,
        port: Int,
        useFlac: Boolean,
        blockSize: Int,
        systemAudio: Boolean,
        projCode: Int,
        projData: Intent?
    ) {
        stopStreaming(null)

        createNotificationChannel()
        val fgsType = if (systemAudio) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
        } else {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        }

        val notif = buildNotification(
            if (systemAudio) "Stream audio systemu -> $ip:$port" else "Stream mikrofonu -> $ip:$port"
        )
        startForeground(NOTIF_ID, notif, fgsType)

        val channels = if (systemAudio) 2 else 1
        val channelMask = if (systemAudio) {
            AudioFormat.CHANNEL_IN_STEREO
        } else {
            AudioFormat.CHANNEL_IN_MONO
        }
        val audioFormat = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(SAMPLE_RATE)
            .setChannelMask(channelMask)
            .build()

        val minBuf = AudioRecord.getMinBufferSize(
            SAMPLE_RATE,
            channelMask,
            AudioFormat.ENCODING_PCM_16BIT
        ).coerceAtLeast(blockSize * channels * 2)
        val bufferBytes = maxOf(minBuf, blockSize * channels * 2 * 4)

        val record = try {
            if (systemAudio) {
                if (projCode != Activity.RESULT_OK || projData == null) {
                    failAndStop("Brak zgody MediaProjection na przechwytywanie audio systemu.")
                    return
                }
                val mgr = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
                val proj = mgr.getMediaProjection(projCode, projData)
                if (proj == null) {
                    failAndStop("Nie udało się uruchomić MediaProjection.")
                    return
                }
                mediaProjection = proj

                val captureCfg = AudioPlaybackCaptureConfiguration.Builder(proj)
                    .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                    .addMatchingUsage(AudioAttributes.USAGE_GAME)
                    .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                    .build()

                AudioRecord.Builder()
                    .setAudioPlaybackCaptureConfig(captureCfg)
                    .setAudioFormat(audioFormat)
                    .setBufferSizeInBytes(bufferBytes)
                    .build()
            } else {
                createLowLatencyMicRecord(audioFormat, bufferBytes)
            }
        } catch (e: Exception) {
            failAndStop("Błąd inicjalizacji audio: ${e.message}")
            return
        }

        if (record.state != AudioRecord.STATE_INITIALIZED) {
            record.release()
            failAndStop("AudioRecord nie został zainicjalizowany (sprawdź uprawnienia).")
            return
        }

        val handle = NativeStreamer.nativeStart(ip, port, useFlac, SAMPLE_RATE, channels, blockSize)
        if (handle == 0L) {
            record.release()
            failAndStop("Nieprawidłowy adres docelowy: $ip:$port")
            return
        }

        audioRecord = record
        nativeHandle = handle
        acquireLowLatencyLocks()

        val modeLabel = buildString {
            append(if (systemAudio) "System Audio (Stereo)" else "Mikrofon (Mono)")
            append(" • ")
            append(if (useFlac) "FLAC" else "PCM")
            append(" • $blockSize próbek")
        }

        running.set(true)
        telemetry = StreamTelemetry(
            running = true,
            status = "Nadawanie do $ip:$port",
            modeLabel = modeLabel
        )

        workerThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
            val chunkShorts = blockSize * channels
            val pcmBuf = ShortArray(chunkShorts)
            var lastStatsTime = System.currentTimeMillis()

            try {
                record.startRecording()
                while (running.get()) {
                    var filled = 0
                    while (filled < chunkShorts && running.get()) {
                        val read = record.read(
                            pcmBuf,
                            filled,
                            chunkShorts - filled,
                            AudioRecord.READ_BLOCKING
                        )
                        if (read <= 0) {
                            break
                        }
                        filled += read
                    }
                    if (!running.get()) break
                    if (filled == chunkShorts) {
                        NativeStreamer.nativeSendSamples(handle, pcmBuf, chunkShorts)
                    }

                    val now = System.currentTimeMillis()
                    if (now - lastStatsTime >= 350L) {
                        lastStatsTime = now
                        val s = NativeStreamer.nativeGetStats(handle)
                        if (s.size >= 5) {
                            telemetry = StreamTelemetry(
                                running = true,
                                status = "LIVE -> $ip:$port",
                                packetsSent = s[0],
                                netKbps = s[1] / 10.0,
                                rawKbps = s[2] / 10.0,
                                compPct = s[3] / 10.0,
                                rttMs = if (s[4] >= 0) s[4] / 1000.0 else -1.0,
                                modeLabel = modeLabel
                            )
                        }
                    }
                }
            } catch (e: Exception) {
                telemetry = telemetry.copy(running = false, status = "Błąd strumienia: ${e.message}")
            }
        }, "flaccast-audio-capture").also { it.start() }
    }

    @SuppressLint("MissingPermission")
    private fun createLowLatencyMicRecord(format: AudioFormat, bufferBytes: Int): AudioRecord {
        val sources = intArrayOf(
            MediaRecorder.AudioSource.UNPROCESSED,
            MediaRecorder.AudioSource.VOICE_COMMUNICATION,
            MediaRecorder.AudioSource.MIC
        )
        for (src in sources) {
            try {
                val rec = AudioRecord.Builder()
                    .setAudioSource(src)
                    .setAudioFormat(format)
                    .setBufferSizeInBytes(bufferBytes)
                    .build()
                if (rec.state == AudioRecord.STATE_INITIALIZED) {
                    return rec
                }
                rec.release()
            } catch (_: Exception) {
            }
        }
        throw IllegalStateException("Nie udało się otworzyć mikrofonu")
    }

    private fun acquireLowLatencyLocks() {
        try {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            wifiLock = wm?.createWifiLock(
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY,
                "FlacCast:LowLatencyWifi"
            )?.apply {
                setReferenceCounted(false)
                acquire()
            }
        } catch (_: Exception) {
        }
        try {
            val pm = getSystemService(Context.POWER_SERVICE) as? PowerManager
            wakeLock = pm?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "FlacCast:StreamWake")?.apply {
                setReferenceCounted(false)
                acquire(6 * 60 * 60 * 1000L) // max 6h safety cap
            }
        } catch (_: Exception) {
        }
    }

    private fun releaseLocks() {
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
        stopStreaming(reason)
        stopSelf()
    }

    private fun stopStreaming(finalStatus: String?) {
        running.set(false)

        try {
            audioRecord?.stop()
        } catch (_: Exception) {
        }

        try {
            workerThread?.join(500)
        } catch (_: Exception) {
        }
        workerThread = null

        try {
            audioRecord?.release()
        } catch (_: Exception) {
        }
        audioRecord = null

        try {
            mediaProjection?.stop()
        } catch (_: Exception) {
        }
        mediaProjection = null

        if (nativeHandle != 0L) {
            NativeStreamer.nativeStop(nativeHandle)
            nativeHandle = 0L
        }

        releaseLocks()
        if (finalStatus != null) {
            telemetry = StreamTelemetry(running = false, status = finalStatus)
        }
    }

    override fun onDestroy() {
        stopStreaming("Zatrzymano stream.")
        super.onDestroy()
    }

    private fun createNotificationChannel() {
        val channel = NotificationChannel(
            CHANNEL_ID,
            "FlacCast Live Audio Stream",
            NotificationManager.IMPORTANCE_LOW
        )
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(channel)
    }

    private fun buildNotification(text: String): Notification {
        val openIntent = Intent(this, MainActivity::class.java)
        val openPending = PendingIntent.getActivity(
            this,
            0,
            openIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        val stopIntent = Intent(this, AudioStreamService::class.java).apply {
            action = ACTION_STOP
        }
        val stopPending = PendingIntent.getService(
            this,
            1,
            stopIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("FlacCast aktywny")
            .setContentText(text)
            .setSmallIcon(R.drawable.ic_launcher_fg)
            .setOngoing(true)
            .setContentIntent(openPending)
            .addAction(0, "Zatrzymaj", stopPending)
            .build()
    }
}
