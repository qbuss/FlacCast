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
import android.media.AudioManager
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaRecorder
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.Process
import androidx.core.app.NotificationCompat
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs
import kotlin.math.roundToInt
import kotlin.math.tanh

data class StreamTelemetry(
    val running: Boolean = false,
    val status: String = "Ready to stream.",
    val packetsSent: Long = 0,
    val netKbps: Double = 0.0,
    val rawKbps: Double = 0.0,
    val compPct: Double = 0.0,
    val rttMs: Double = -1.0,
    val modeLabel: String = "",
    val inputPeakPct: Int = 0,
    val silenceHint: String = ""
)

class AudioStreamService : Service() {

    companion object {
        const val ACTION_START = "com.flaccast.app.ACTION_START"
        const val ACTION_STOP = "com.flaccast.app.ACTION_STOP"
        const val ACTION_SET_MIC_GAIN = "com.flaccast.app.ACTION_SET_MIC_GAIN"

        const val EXTRA_IP = "ip"
        const val EXTRA_PORT = "port"
        const val EXTRA_USE_FLAC = "use_flac"
        const val EXTRA_BLOCK_SIZE = "block_size"
        const val EXTRA_SYSTEM_AUDIO = "system_audio"
        const val EXTRA_MIC_DEVICE_ID = "mic_device_id"
        const val EXTRA_MIC_GAIN_PCT = "mic_gain_pct"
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
    private var mediaProjectionCallback: MediaProjection.Callback? = null
    private var audioRecord: AudioRecord? = null
    private var nativeHandle: Long = 0L
    private var wifiLock: WifiManager.WifiLock? = null
    private var wakeLock: PowerManager.WakeLock? = null
    @Volatile
    private var micGainPct: Int = 100

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopStreaming("Stream stopped.")
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_SET_MIC_GAIN -> {
                micGainPct = intent.getIntExtra(EXTRA_MIC_GAIN_PCT, 100).coerceIn(50, 400)
                return START_NOT_STICKY
            }
            ACTION_START -> {
                val ip = intent.getStringExtra(EXTRA_IP)?.trim().orEmpty()
                val port = intent.getIntExtra(EXTRA_PORT, 55100)
                val useFlac = intent.getBooleanExtra(EXTRA_USE_FLAC, true)
                val blockSize = intent.getIntExtra(EXTRA_BLOCK_SIZE, 256)
                val systemAudio = intent.getBooleanExtra(EXTRA_SYSTEM_AUDIO, true)
                val micDeviceId = intent.getIntExtra(EXTRA_MIC_DEVICE_ID, -1)
                micGainPct = intent.getIntExtra(EXTRA_MIC_GAIN_PCT, 100).coerceIn(50, 400)
                val projCode = intent.getIntExtra(EXTRA_PROJ_RESULT_CODE, Activity.RESULT_CANCELED)
                @Suppress("DEPRECATION")
                val projData: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(EXTRA_PROJ_DATA, Intent::class.java)
                } else {
                    intent.getParcelableExtra(EXTRA_PROJ_DATA)
                }

                startStreaming(ip, port, useFlac, blockSize, systemAudio, micDeviceId, projCode, projData)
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
        micDeviceId: Int,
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
            if (systemAudio) "Streaming system audio -> $ip:$port" else "Streaming microphone -> $ip:$port"
        )
        startForeground(NOTIF_ID, notif, fgsType)

        val sampleRate = if (systemAudio) {
            val am = getSystemService(Context.AUDIO_SERVICE) as? AudioManager
            val nativeSr = am?.getProperty(AudioManager.PROPERTY_OUTPUT_SAMPLE_RATE)?.toIntOrNull()
            if (nativeSr == 44100 || nativeSr == 48000) nativeSr else SAMPLE_RATE
        } else {
            SAMPLE_RATE
        }

        val channels = if (systemAudio) 2 else 1
        val channelMask = if (systemAudio) {
            AudioFormat.CHANNEL_IN_STEREO
        } else {
            AudioFormat.CHANNEL_IN_MONO
        }
        val audioFormat = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(sampleRate)
            .setChannelMask(channelMask)
            .build()

        val minBuf = AudioRecord.getMinBufferSize(
            sampleRate,
            channelMask,
            AudioFormat.ENCODING_PCM_16BIT
        ).coerceAtLeast(blockSize * channels * 2)
        val bufferBytes = maxOf(minBuf, blockSize * channels * 2 * 4)

        val record = try {
            if (systemAudio) {
                if (projCode != Activity.RESULT_OK || projData == null) {
                    failAndStop("MediaProjection permission denied for system audio capture.")
                    return
                }
                val mgr = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
                val proj = mgr.getMediaProjection(projCode, projData)
                if (proj == null) {
                    failAndStop("Failed to start MediaProjection.")
                    return
                }
                // Required on Android 14+ (API 34+) so the OS never silently terminates capture
                val cb = object : MediaProjection.Callback() {
                    override fun onStop() {
                        if (running.get()) {
                            stopStreaming("Screen/audio capture stopped by system.")
                            stopSelf()
                        }
                    }
                }
                proj.registerCallback(cb, Handler(Looper.getMainLooper()))
                mediaProjectionCallback = cb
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
                createLowLatencyMicRecord(audioFormat, bufferBytes, micDeviceId)
            }
        } catch (e: Exception) {
            failAndStop("Audio initialization error: ${e.message}")
            return
        }

        if (record.state != AudioRecord.STATE_INITIALIZED) {
            record.release()
            failAndStop("AudioRecord failed to initialize (check audio permissions).")
            return
        }

        val preferredMic = if (!systemAudio) AudioDeviceUtils.findInputDeviceById(this, micDeviceId) else null
        if (preferredMic != null) {
            record.setPreferredDevice(preferredMic)
        }

        val handle = NativeStreamer.nativeStart(ip, port, useFlac, sampleRate, channels, blockSize)
        if (handle == 0L) {
            record.release()
            failAndStop("Invalid target address: $ip:$port")
            return
        }

        audioRecord = record
        nativeHandle = handle
        acquireLowLatencyLocks()

        val micLabel = if (systemAudio) {
            "System Audio (Stereo)"
        } else {
            val chosen = AudioDeviceUtils.describeDevice(preferredMic)
            "Mic: $chosen (Mono)"
        }
        val modeLabel = buildString {
            append(micLabel)
            append(" • ")
            append(if (useFlac) "FLAC" else "PCM")
            append(" • $blockSize samples")
        }

        running.set(true)
        telemetry = StreamTelemetry(
            running = true,
            status = "Streaming to $ip:$port",
            modeLabel = modeLabel
        )

        workerThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
            val chunkShorts = blockSize * channels
            val pcmBuf = ShortArray(chunkShorts)
            var lastStatsTime = System.currentTimeMillis()
            var windowPeak = 0

            try {
                record.startRecording()
                while (running.get()) {
                    var filled = 0
                    var readError = 0
                    while (filled < chunkShorts && running.get()) {
                        val read = record.read(
                            pcmBuf,
                            filled,
                            chunkShorts - filled,
                            AudioRecord.READ_BLOCKING
                        )
                        if (read < 0) {
                            readError = read
                            break
                        }
                        if (read == 0) {
                            break
                        }
                        filled += read
                    }
                    if (!running.get()) break
                    if (readError < 0) {
                        telemetry = telemetry.copy(
                            running = false,
                            status = "AudioRecord read error ($readError) — restart stream."
                        )
                        break
                    }
                    if (filled == chunkShorts) {
                        // Apply optional live Mic Input Boost (with gentle soft-limiter) and track peak level
                        val gain = if (!systemAudio) micGainPct / 100.0f else 1.0f
                        var chunkPeak = 0
                        if (gain != 1.0f) {
                            for (i in 0 until chunkShorts) {
                                val scaled = (pcmBuf[i] / 32768.0f) * gain
                                val limited = if (abs(scaled) > 0.90f) {
                                    (tanh(scaled.toDouble()) * 0.98).toFloat()
                                } else {
                                    scaled
                                }
                                val out = (limited * 32767.0f).roundToInt().coerceIn(-32768, 32767)
                                pcmBuf[i] = out.toShort()
                                val a = abs(out)
                                if (a > chunkPeak) chunkPeak = a
                            }
                        } else {
                            for (i in 0 until chunkShorts) {
                                val a = abs(pcmBuf[i].toInt())
                                if (a > chunkPeak) chunkPeak = a
                            }
                        }
                        if (chunkPeak > windowPeak) windowPeak = chunkPeak
                        NativeStreamer.nativeSendSamples(handle, pcmBuf, chunkShorts)
                    }

                    val now = System.currentTimeMillis()
                    if (now - lastStatsTime >= 350L) {
                        lastStatsTime = now
                        val s = NativeStreamer.nativeGetStats(handle)
                        val peakPct = ((windowPeak * 100.0) / 32767.0).roundToInt().coerceIn(0, 100)
                        windowPeak = (windowPeak * 0.35).roundToInt()
                        val activeLabel = if (!systemAudio && record.routedDevice != null) {
                            "Mic: ${AudioDeviceUtils.describeDevice(record.routedDevice)} (Mono) • " +
                                "${if (useFlac) "FLAC" else "PCM"} • $blockSize samples"
                        } else {
                            modeLabel
                        }
                        if (s.size >= 5) {
                            val hint = if (peakPct == 0 && s[0] > 150) {
                                diagnoseSilence(systemAudio)
                            } else {
                                ""
                            }
                            telemetry = StreamTelemetry(
                                running = true,
                                status = "LIVE -> $ip:$port",
                                packetsSent = s[0],
                                netKbps = s[1] / 10.0,
                                rawKbps = s[2] / 10.0,
                                compPct = s[3] / 10.0,
                                rttMs = if (s[4] >= 0) s[4] / 1000.0 else -1.0,
                                modeLabel = activeLabel,
                                inputPeakPct = peakPct,
                                silenceHint = hint
                            )
                        }
                    }
                }
            } catch (e: Exception) {
                telemetry = telemetry.copy(running = false, status = "Stream error: ${e.message}")
            }
        }, "flaccast-audio-capture").also { it.start() }
    }

    private fun diagnoseSilence(systemAudio: Boolean): String {
        if (!systemAudio) {
            return "SILENCE — pick another microphone or raise Mic Input Boost"
        }
        val am = getSystemService(Context.AUDIO_SERVICE) as? AudioManager
        val mediaVol = am?.getStreamVolume(AudioManager.STREAM_MUSIC) ?: 1
        if (mediaVol == 0) {
            return "SILENCE — Media Volume is 0! Turn up tablet/phone volume."
        }
        val hasExternalOut = am?.getDevices(AudioManager.GET_DEVICES_OUTPUTS)?.any { dev ->
            dev.type == android.media.AudioDeviceInfo.TYPE_BLUETOOTH_A2DP ||
                dev.type == android.media.AudioDeviceInfo.TYPE_USB_DEVICE ||
                dev.type == android.media.AudioDeviceInfo.TYPE_USB_HEADSET ||
                (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                    dev.type == android.media.AudioDeviceInfo.TYPE_BLE_HEADSET)
        } == true
        return if (hasExternalOut) {
            "SILENCE — pause/resume playback, disable Dolby Atmos, or disconnect BT/USB audio (Samsung offload blocks capture)"
        } else {
            "SILENCE — tap Test Beep, pause/resume media, disable Dolby Atmos, or test YouTube (Spotify/DRM apps block capture)"
        }
    }

    @SuppressLint("MissingPermission")
    private fun createLowLatencyMicRecord(
        format: AudioFormat,
        bufferBytes: Int,
        micDeviceId: Int
    ): AudioRecord {
        // IMPORTANT: Use MIC first (never UNPROCESSED first — raw MEMS ADC is -30 dB too quiet,
        // and never VOICE_COMMUNICATION for built-in mic — that forces Bluetooth headphones into
        // low-quality mono SCO!). MIC gives proper vocal preamp gain AND keeps BT A2DP stereo!
        val preferred = AudioDeviceUtils.findInputDeviceById(this, micDeviceId)
        val wantBtSco = preferred?.type == android.media.AudioDeviceInfo.TYPE_BLUETOOTH_SCO
        val sources = if (wantBtSco) {
            intArrayOf(
                MediaRecorder.AudioSource.VOICE_COMMUNICATION,
                MediaRecorder.AudioSource.MIC
            )
        } else {
            intArrayOf(
                MediaRecorder.AudioSource.MIC,
                MediaRecorder.AudioSource.CAMCORDER,
                MediaRecorder.AudioSource.UNPROCESSED,
                MediaRecorder.AudioSource.VOICE_COMMUNICATION
            )
        }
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
        throw IllegalStateException("Failed to open microphone")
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
                acquire(6 * 60 * 60 * 1000L)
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
            mediaProjectionCallback?.let { mediaProjection?.unregisterCallback(it) }
            mediaProjection?.stop()
        } catch (_: Exception) {
        }
        mediaProjectionCallback = null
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
        stopStreaming("Stream stopped.")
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
            .setContentTitle("FlacCast Active")
            .setContentText(text)
            .setSmallIcon(R.drawable.ic_launcher_fg)
            .setOngoing(true)
            .setContentIntent(openPending)
            .addAction(0, "Stop", stopPending)
            .build()
    }
}
