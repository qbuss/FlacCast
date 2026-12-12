package com.flaccast.app

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.View
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.LinearLayout
import android.widget.RadioButton
import android.widget.SeekBar
import android.widget.Spinner
import android.widget.TextView
import android.widget.Toast
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import com.google.android.material.button.MaterialButton
import com.google.android.material.card.MaterialCardView
import com.google.android.material.materialswitch.MaterialSwitch
import com.google.android.material.textfield.TextInputEditText
import java.util.Locale
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

class MainActivity : AppCompatActivity() {

    private enum class Tab { SEND, RECEIVE, TRUST }

    private lateinit var tvLiveBadge: TextView
    private lateinit var llPendingTrust: LinearLayout
    private lateinit var btnModeSend: MaterialButton
    private lateinit var btnModeReceive: MaterialButton
    private lateinit var btnModeTrust: MaterialButton
    private lateinit var panelSend: LinearLayout
    private lateinit var panelReceive: LinearLayout
    private lateinit var panelTrust: LinearLayout
    private lateinit var cardPcRemote: MaterialCardView

    // Send views
    private lateinit var etIp: TextInputEditText
    private lateinit var etPort: TextInputEditText
    private lateinit var btnDiscover: MaterialButton
    private lateinit var tvDiscoverStatus: TextView
    private lateinit var llDiscoveredDevices: LinearLayout
    private lateinit var rbSystemAudio: RadioButton
    private lateinit var btnTestBeep: MaterialButton
    private lateinit var spSendMicDevice: Spinner
    private lateinit var btnRefreshSendMics: MaterialButton
    private lateinit var tvSendMicGainLabel: TextView
    private lateinit var sbSendMicGain: SeekBar
    private lateinit var rbFlac: RadioButton
    private lateinit var rb256: RadioButton
    private lateinit var btnToggleStream: MaterialButton
    private lateinit var tvStats: TextView

    // Receive views
    private lateinit var tvLocalIp: TextView
    private lateinit var etRxPort: TextInputEditText
    private lateinit var tvRxVolLabel: TextView
    private lateinit var btnRxMute: MaterialButton
    private lateinit var sbRxVolume: SeekBar
    private lateinit var tvRxLatencyLabel: TextView
    private lateinit var sbRxLatency: SeekBar
    private lateinit var btnToggleReceive: MaterialButton
    private lateinit var tvRxStats: TextView
    private lateinit var spRxMicDevice: Spinner
    private lateinit var btnRefreshRxMics: MaterialButton
    private lateinit var tvRxMicGainLabel: TextView
    private lateinit var sbRxMicGain: SeekBar
    private lateinit var btnToggleDuplexMic: MaterialButton
    private lateinit var tvDuplexMicStats: TextView

    // Split Remote PC Control views (SEND -> PC Receiver settings, RECEIVE -> PC Sender controls)
    private lateinit var tvPcRemoteTitle: TextView
    private lateinit var btnPcSync: MaterialButton
    private lateinit var tvPcRemoteStatus: TextView
    private lateinit var btnRequestTrust: MaterialButton
    private lateinit var llPcControlsBody: LinearLayout
    private lateinit var llPcRemoteForSend: LinearLayout
    private lateinit var llPcRemoteForReceive: LinearLayout
    private lateinit var btnPcToggleSend: MaterialButton
    private lateinit var btnPcModeReceive: MaterialButton
    private lateinit var btnPcSrcNoApo: MaterialButton
    private lateinit var btnPcSrcLoopback: MaterialButton
    private lateinit var btnPcSrcMic: MaterialButton
    private lateinit var tvPcTxGainLabel: TextView
    private lateinit var sbPcTxGain: SeekBar
    private lateinit var spPcDevice: Spinner
    private lateinit var tvPcLatencyLabel: TextView
    private lateinit var sbPcLatency: SeekBar
    private lateinit var swPcAutoJitter: MaterialSwitch
    private lateinit var tvPcVolLabel: TextView
    private lateinit var sbPcVolume: SeekBar
    private lateinit var btnPcMute: MaterialButton
    private lateinit var btnPcRecord: MaterialButton
    private lateinit var btnPcResetStats: MaterialButton

    // Trust tab views
    private lateinit var tvMyIdentity: TextView
    private lateinit var llTrustedPeers: LinearLayout

    private var currentTab = Tab.SEND
    private val scanning = AtomicBoolean(false)
    private val pcSyncInFlight = AtomicBoolean(false)
    private var lastAutoScanAt = 0L
    private var lastPcPollAt = 0L
    private var discoveredDevices: List<DiscoveredReceiver> = emptyList()
    private var userEditedIp = false

    // Local Receive audio mirror
    private var rxMuted = false
    private var draggingRxVol = false
    private var draggingRxLat = false

    // Microphone input device & gain selection (shared across Send & Receive Full-Duplex)
    private var micDevices: List<MicDeviceOption> = emptyList()
    private var selectedMicId: Int = -1
    private var micGainPct: Int = 100
    private var updatingMicSpinners = false
    private var updatingMicGainSliders = false
    private var pendingForceMicOnly = false
    private var activeStreamIsSystemAudio = false

    // Remote PC mirror state
    private var pcDevices: List<String> = emptyList()
    private var pcMuted = false
    private var pcRecording = false
    private var pcTxRunning = false
    private var pcMode = "receive"
    private var pcPeerPub = ""
    private var pcPeerName = "PC"
    private var pcConnected = false
    private var pcAuthTrusted = false
    private var draggingPcLatency = false
    private var draggingPcVolume = false
    private var draggingPcTxGain = false
    private var updatingPcUiFromRemote = false
    private var lastPendingRendered = ""
    private val pcCtrlSeq = AtomicLong(0L)
    private var lastPcSeekSendAt = 0L

    private val uiHandler = Handler(Looper.getMainLooper())
    private val prefs by lazy { getSharedPreferences("flaccast_prefs", Context.MODE_PRIVATE) }

    private val permissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { granted ->
        val hasAudio = granted[Manifest.permission.RECORD_AUDIO] == true ||
            ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED
        if (hasAudio) {
            proceedStartAfterPermissions()
        } else {
            Toast.makeText(this, "RECORD_AUDIO permission is required", Toast.LENGTH_LONG).show()
        }
    }

    private val notifPermissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) {
        launchReceiveService()
    }

    private val projectionLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { res ->
        if (res.resultCode == Activity.RESULT_OK && res.data != null) {
            launchSendService(systemAudio = true, projCode = res.resultCode, projData = res.data)
        } else {
            Toast.makeText(this, "Screen/audio capture permission cancelled", Toast.LENGTH_SHORT).show()
        }
    }

    private val uiTicker = object : Runnable {
        override fun run() {
            pollRemoteActionsFromTrustedPeer()
            refreshPendingTrustBanner()
            refreshUi()
            val now = System.currentTimeMillis()
            if (currentTab != Tab.TRUST && !AudioStreamService.telemetry.running && (now - lastAutoScanAt >= 5000L)) {
                runDiscovery(silent = true)
            }
            if (currentTab != Tab.TRUST && (now - lastPcPollAt >= 1500L)) {
                var ip = etIp.text?.toString()?.trim().orEmpty()
                if (ip.isBlank()) {
                    val activeSenderIp = AudioReceiveService.telemetry.sender.substringBefore(':').trim()
                    if (activeSenderIp.isNotBlank()) {
                        etIp.setText(activeSenderIp)
                        ip = activeSenderIp
                    }
                }
                if (ip.isNotBlank()) {
                    sendPcControlCommand("", userInitiated = false)
                }
            }
            uiHandler.postDelayed(this, 300L)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        // Initialize persistent Ed25519 identity keypair in private app filesDir
        val modelName = "${Build.MODEL.ifBlank { "Android" }} (Android)"
        val idRaw = NativeStreamer.nativeInitAuth(filesDir.absolutePath, modelName)

        bindViews()
        renderMyIdentity(idRaw)
        restorePrefs()
        setupListeners()

        switchTab(if (AudioReceiveService.telemetry.listening) Tab.RECEIVE else Tab.SEND)
        if (!AudioStreamService.telemetry.running) {
            runDiscovery(silent = false)
        }
    }

    private fun bindViews() {
        tvLiveBadge = findViewById(R.id.tvLiveBadge)
        llPendingTrust = findViewById(R.id.llPendingTrust)
        btnModeSend = findViewById(R.id.btnModeSend)
        btnModeReceive = findViewById(R.id.btnModeReceive)
        btnModeTrust = findViewById(R.id.btnModeTrust)
        panelSend = findViewById(R.id.panelSend)
        panelReceive = findViewById(R.id.panelReceive)
        panelTrust = findViewById(R.id.panelTrust)
        cardPcRemote = findViewById(R.id.cardPcRemote)

        etIp = findViewById(R.id.etIp)
        etPort = findViewById(R.id.etPort)
        btnDiscover = findViewById(R.id.btnDiscover)
        tvDiscoverStatus = findViewById(R.id.tvDiscoverStatus)
        llDiscoveredDevices = findViewById(R.id.llDiscoveredDevices)
        rbSystemAudio = findViewById(R.id.rbSystemAudio)
        btnTestBeep = findViewById(R.id.btnTestBeep)
        spSendMicDevice = findViewById(R.id.spSendMicDevice)
        btnRefreshSendMics = findViewById(R.id.btnRefreshSendMics)
        tvSendMicGainLabel = findViewById(R.id.tvSendMicGainLabel)
        sbSendMicGain = findViewById(R.id.sbSendMicGain)
        rbFlac = findViewById(R.id.rbFlac)
        rb256 = findViewById(R.id.rb256)
        btnToggleStream = findViewById(R.id.btnToggleStream)
        tvStats = findViewById(R.id.tvStats)

        tvLocalIp = findViewById(R.id.tvLocalIp)
        etRxPort = findViewById(R.id.etRxPort)
        tvRxVolLabel = findViewById(R.id.tvRxVolLabel)
        btnRxMute = findViewById(R.id.btnRxMute)
        sbRxVolume = findViewById(R.id.sbRxVolume)
        tvRxLatencyLabel = findViewById(R.id.tvRxLatencyLabel)
        sbRxLatency = findViewById(R.id.sbRxLatency)
        btnToggleReceive = findViewById(R.id.btnToggleReceive)
        tvRxStats = findViewById(R.id.tvRxStats)
        spRxMicDevice = findViewById(R.id.spRxMicDevice)
        btnRefreshRxMics = findViewById(R.id.btnRefreshRxMics)
        tvRxMicGainLabel = findViewById(R.id.tvRxMicGainLabel)
        sbRxMicGain = findViewById(R.id.sbRxMicGain)
        btnToggleDuplexMic = findViewById(R.id.btnToggleDuplexMic)
        tvDuplexMicStats = findViewById(R.id.tvDuplexMicStats)

        tvPcRemoteTitle = findViewById(R.id.tvPcRemoteTitle)
        btnPcSync = findViewById(R.id.btnPcSync)
        tvPcRemoteStatus = findViewById(R.id.tvPcRemoteStatus)
        btnRequestTrust = findViewById(R.id.btnRequestTrust)
        llPcControlsBody = findViewById(R.id.llPcControlsBody)
        llPcRemoteForSend = findViewById(R.id.llPcRemoteForSend)
        llPcRemoteForReceive = findViewById(R.id.llPcRemoteForReceive)
        btnPcToggleSend = findViewById(R.id.btnPcToggleSend)
        btnPcModeReceive = findViewById(R.id.btnPcModeReceive)
        btnPcSrcNoApo = findViewById(R.id.btnPcSrcNoApo)
        btnPcSrcLoopback = findViewById(R.id.btnPcSrcLoopback)
        btnPcSrcMic = findViewById(R.id.btnPcSrcMic)
        tvPcTxGainLabel = findViewById(R.id.tvPcTxGainLabel)
        sbPcTxGain = findViewById(R.id.sbPcTxGain)
        spPcDevice = findViewById(R.id.spPcDevice)
        tvPcLatencyLabel = findViewById(R.id.tvPcLatencyLabel)
        sbPcLatency = findViewById(R.id.sbPcLatency)
        swPcAutoJitter = findViewById(R.id.swPcAutoJitter)
        tvPcVolLabel = findViewById(R.id.tvPcVolLabel)
        sbPcVolume = findViewById(R.id.sbPcVolume)
        btnPcMute = findViewById(R.id.btnPcMute)
        btnPcRecord = findViewById(R.id.btnPcRecord)
        btnPcResetStats = findViewById(R.id.btnPcResetStats)

        tvMyIdentity = findViewById(R.id.tvMyIdentity)
        llTrustedPeers = findViewById(R.id.llTrustedPeers)
    }

    private fun renderMyIdentity(idRaw: String) {
        val parts = idRaw.split("|")
        val fp = parts.getOrElse(0) { "—" }
        val pub = parts.getOrElse(1) { "" }
        val name = parts.getOrElse(2) { Build.MODEL }
        val pubShort = if (pub.length >= 32) pub.substring(0, 32) + "..." else pub
        tvMyIdentity.text = "Name:        $name\nFingerprint: $fp\nPublic Key:  $pubShort"
    }

    private fun restorePrefs() {
        etIp.setText(prefs.getString("pc_ip", "") ?: "")
        etPort.setText(prefs.getInt("pc_port", 55100).toString())
        etRxPort.setText(prefs.getInt("rx_port", 55100).toString())

        val savedLatency = prefs.getInt("rx_latency_ms", 25).coerceIn(5, 120)
        sbRxLatency.progress = savedLatency - 5
        tvRxLatencyLabel.text = "Target Jitter Buffer: $savedLatency ms"

        val savedRxVol = prefs.getInt("rx_vol_pct", 100).coerceIn(0, 200)
        sbRxVolume.progress = savedRxVol
        tvRxVolLabel.text = "Receive Volume: $savedRxVol %"
        rxMuted = prefs.getBoolean("rx_muted", false)
        btnRxMute.text = if (rxMuted) "Unmute" else "Mute"

        selectedMicId = prefs.getInt("selected_mic_id", -1)
        micGainPct = prefs.getInt("mic_gain_pct", 100).coerceIn(50, 400)
        syncMicGainUi(micGainPct)
        refreshMicDevices()
    }

    private fun syncMicGainUi(pct: Int) {
        val clamped = pct.coerceIn(50, 400)
        micGainPct = clamped
        updatingMicGainSliders = true
        try {
            val prog = clamped - 50
            if (sbSendMicGain.progress != prog) sbSendMicGain.progress = prog
            if (sbRxMicGain.progress != prog) sbRxMicGain.progress = prog
            tvSendMicGainLabel.text = "Mic Input Boost: $clamped %"
            tvRxMicGainLabel.text = "Mic Input Boost: $clamped %"
        } finally {
            updatingMicGainSliders = false
        }
    }

    private fun refreshMicDevices() {
        micDevices = AudioDeviceUtils.listInputMicrophones(this)
        // Prefer Built-in Microphone by default if user has never picked one or saved ID disappeared
        val savedIdx = micDevices.indexOfFirst { it.id == selectedMicId }
        val chosenIdx = if (savedIdx >= 0) {
            savedIdx
        } else {
            val builtInIdx = micDevices.indexOfFirst { it.isBuiltIn }
            if (builtInIdx >= 0) builtInIdx else 0
        }
        selectedMicId = micDevices.getOrNull(chosenIdx)?.id ?: -1

        updatingMicSpinners = true
        try {
            val labels = micDevices.map { it.label }
            val sendAdapter = ArrayAdapter(this, android.R.layout.simple_spinner_item, labels).apply {
                setDropDownViewResource(android.R.layout.simple_spinner_dropdown_item)
            }
            val rxAdapter = ArrayAdapter(this, android.R.layout.simple_spinner_item, labels).apply {
                setDropDownViewResource(android.R.layout.simple_spinner_dropdown_item)
            }
            spSendMicDevice.adapter = sendAdapter
            spRxMicDevice.adapter = rxAdapter
            spSendMicDevice.setSelection(chosenIdx, false)
            spRxMicDevice.setSelection(chosenIdx, false)
        } finally {
            updatingMicSpinners = false
        }
    }

    private fun onMicSelected(pos: Int) {
        if (updatingMicSpinners) return
        val dev = micDevices.getOrNull(pos) ?: return
        selectedMicId = dev.id
        prefs.edit().putInt("selected_mic_id", selectedMicId).apply()
        updatingMicSpinners = true
        try {
            if (spSendMicDevice.selectedItemPosition != pos) spSendMicDevice.setSelection(pos, false)
            if (spRxMicDevice.selectedItemPosition != pos) spRxMicDevice.setSelection(pos, false)
        } finally {
            updatingMicSpinners = false
        }
    }

    private fun setupListeners() {
        btnModeSend.setOnClickListener { switchTab(Tab.SEND) }
        btnModeReceive.setOnClickListener { switchTab(Tab.RECEIVE) }
        btnModeTrust.setOnClickListener { switchTab(Tab.TRUST) }

        btnDiscover.setOnClickListener { runDiscovery(silent = false) }
        btnTestBeep.setOnClickListener { playMediaTestBeep() }
        btnRefreshSendMics.setOnClickListener { refreshMicDevices() }
        btnRefreshRxMics.setOnClickListener { refreshMicDevices() }

        val micListener = object : AdapterView.OnItemSelectedListener {
            override fun onItemSelected(parent: AdapterView<*>?, view: View?, pos: Int, id: Long) {
                onMicSelected(pos)
            }
            override fun onNothingSelected(parent: AdapterView<*>?) {}
        }
        spSendMicDevice.onItemSelectedListener = micListener
        spRxMicDevice.onItemSelectedListener = micListener

        val micGainListener = object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(seekBar: SeekBar?, progress: Int, fromUser: Boolean) {
                if (updatingMicGainSliders) return
                val pct = (progress + 50).coerceIn(50, 400)
                syncMicGainUi(pct)
                if (fromUser) {
                    prefs.edit().putInt("mic_gain_pct", pct).apply()
                    if (AudioStreamService.telemetry.running) {
                        startService(Intent(this@MainActivity, AudioStreamService::class.java).apply {
                            action = AudioStreamService.ACTION_SET_MIC_GAIN
                            putExtra(AudioStreamService.EXTRA_MIC_GAIN_PCT, pct)
                        })
                    }
                }
            }
            override fun onStartTrackingTouch(seekBar: SeekBar?) {}
            override fun onStopTrackingTouch(seekBar: SeekBar?) {}
        }
        sbSendMicGain.setOnSeekBarChangeListener(micGainListener)
        sbRxMicGain.setOnSeekBarChangeListener(micGainListener)

        btnToggleStream.setOnClickListener {
            if (AudioStreamService.telemetry.running) {
                stopSendService()
            } else {
                // Only stop Receive if capturing internal System Audio (avoid echo loop).
                // Microphone mode runs in Full-Duplex simultaneously with Receive!
                if (rbSystemAudio.isChecked && AudioReceiveService.telemetry.listening) {
                    stopReceiveService()
                }
                pendingForceMicOnly = false
                requestPermissionsAndStartSend()
            }
        }

        btnToggleDuplexMic.setOnClickListener {
            if (AudioStreamService.telemetry.running) {
                stopSendService()
            } else {
                // Auto-fill target IP from active PC stream sender if etIp is empty
                if (etIp.text?.toString()?.trim().isNullOrBlank()) {
                    val activeSenderIp = AudioReceiveService.telemetry.sender.substringBefore(':').trim()
                    if (activeSenderIp.isNotBlank()) {
                        etIp.setText(activeSenderIp)
                    }
                }
                pendingForceMicOnly = true
                requestPermissionsAndStartSend()
            }
        }

        btnToggleReceive.setOnClickListener {
            if (AudioReceiveService.telemetry.listening) {
                stopReceiveService()
            } else {
                // Only stop Send if it's streaming System Audio; keep Mic running for Full-Duplex!
                if (AudioStreamService.telemetry.running && activeStreamIsSystemAudio) {
                    stopSendService()
                }
                requestNotifAndStartReceive()
            }
        }

        // Local Android Receive Volume (PC -> Phone volume!)
        sbRxVolume.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(seekBar: SeekBar?, progress: Int, fromUser: Boolean) {
                tvRxVolLabel.text = "Receive Volume: $progress %"
                if (fromUser) {
                    prefs.edit().putInt("rx_vol_pct", progress).apply()
                    if (AudioReceiveService.telemetry.listening) {
                        startService(Intent(this@MainActivity, AudioReceiveService::class.java).apply {
                            action = AudioReceiveService.ACTION_SET_VOLUME
                            putExtra(AudioReceiveService.EXTRA_VOLUME_PCT, progress)
                        })
                    }
                }
            }
            override fun onStartTrackingTouch(seekBar: SeekBar?) { draggingRxVol = true }
            override fun onStopTrackingTouch(seekBar: SeekBar?) { draggingRxVol = false }
        })

        btnRxMute.setOnClickListener {
            rxMuted = !rxMuted
            prefs.edit().putBoolean("rx_muted", rxMuted).apply()
            btnRxMute.text = if (rxMuted) "Unmute" else "Mute"
            if (AudioReceiveService.telemetry.listening) {
                startService(Intent(this@MainActivity, AudioReceiveService::class.java).apply {
                    action = AudioReceiveService.ACTION_SET_MUTE
                    putExtra(AudioReceiveService.EXTRA_MUTED, rxMuted)
                })
            }
        }

        sbRxLatency.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(seekBar: SeekBar?, progress: Int, fromUser: Boolean) {
                val ms = progress + 5
                tvRxLatencyLabel.text = "Target Jitter Buffer: $ms ms"
                if (fromUser) {
                    prefs.edit().putInt("rx_latency_ms", ms).apply()
                    if (AudioReceiveService.telemetry.listening) {
                        startService(Intent(this@MainActivity, AudioReceiveService::class.java).apply {
                            action = AudioReceiveService.ACTION_SET_LATENCY
                            putExtra(AudioReceiveService.EXTRA_LATENCY_MS, ms)
                        })
                    }
                }
            }
            override fun onStartTrackingTouch(seekBar: SeekBar?) { draggingRxLat = true }
            override fun onStopTrackingTouch(seekBar: SeekBar?) { draggingRxLat = false }
        })

        setupPcRemoteListeners()
    }

    private fun setupPcRemoteListeners() {
        btnPcSync.setOnClickListener {
            val cmd = if (pcAuthTrusted) "refresh_devices=1" else ""
            sendPcControlCommand(cmd, userInitiated = true, showSyncToast = true)
        }

        btnRequestTrust.setOnClickListener {
            // Also trust the PC locally when user explicitly pairs with it!
            if (pcPeerPub.isNotBlank()) {
                NativeStreamer.nativeTrustPeer(pcPeerPub, pcPeerName)
            }
            sendPcControlCommand("pair_request=1", userInitiated = true)
            Toast.makeText(
                this,
                "Trust request sent — click 'TRUST' on your PC!",
                Toast.LENGTH_LONG
            ).show()
        }

        // Dedicated RECEIVE-tab toggle: Start or Stop PC -> This Phone streaming (works in background!)
        // Keeps tablet Microphone stream alive if already running in Full-Duplex!
        btnPcToggleSend.setOnClickListener {
            if (pcTxRunning) {
                sendPcControlCommand("tx_start=0", userInitiated = true)
            } else {
                val rxPort = etRxPort.text?.toString()?.trim()?.toIntOrNull()?.coerceIn(1024, 65535) ?: 55100
                if (AudioStreamService.telemetry.running && activeStreamIsSystemAudio) {
                    stopSendService()
                }
                if (!AudioReceiveService.telemetry.listening) {
                    requestNotifAndStartReceive()
                }
                sendPcControlCommand("mode=send\ntx_target=self:$rxPort\ntx_start=1", userInitiated = true)
            }
        }

        // Dedicated SEND-tab button: Switch PC into RECEIVE mode (stops any PC -> Phone send)
        btnPcModeReceive.setOnClickListener {
            sendPcControlCommand("mode=receive", userInitiated = true)
        }

        btnPcSrcNoApo.setOnClickListener { sendPcControlCommand("tx_source=process_loopback", userInitiated = true) }
        btnPcSrcLoopback.setOnClickListener { sendPcControlCommand("tx_source=endpoint_loopback", userInitiated = true) }
        btnPcSrcMic.setOnClickListener { sendPcControlCommand("tx_source=mic", userInitiated = true) }

        sbPcTxGain.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(seekBar: SeekBar?, progress: Int, fromUser: Boolean) {
                tvPcTxGainLabel.text = "PC Send Gain (PC -> Phone): $progress %"
                if (fromUser) sendPcControlThrottled("tx_gain=$progress")
            }
            override fun onStartTrackingTouch(seekBar: SeekBar?) { draggingPcTxGain = true }
            override fun onStopTrackingTouch(seekBar: SeekBar?) {
                draggingPcTxGain = false
                sendPcControlCommand("tx_gain=${seekBar?.progress ?: 100}", userInitiated = true)
            }
        })

        spPcDevice.onItemSelectedListener = object : AdapterView.OnItemSelectedListener {
            override fun onItemSelected(parent: AdapterView<*>?, view: View?, pos: Int, id: Long) {
                if (updatingPcUiFromRemote) return
                val dev = pcDevices.getOrNull(pos) ?: return
                sendPcControlCommand("device=$dev", userInitiated = true)
            }
            override fun onNothingSelected(parent: AdapterView<*>?) {}
        }

        sbPcLatency.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(seekBar: SeekBar?, progress: Int, fromUser: Boolean) {
                val ms = progress + 5
                tvPcLatencyLabel.text = "PC Buffer (lag): $ms ms"
                if (fromUser) sendPcControlThrottled("latency=$ms")
            }
            override fun onStartTrackingTouch(seekBar: SeekBar?) { draggingPcLatency = true }
            override fun onStopTrackingTouch(seekBar: SeekBar?) {
                draggingPcLatency = false
                sendPcControlCommand("latency=${(seekBar?.progress ?: 20) + 5}", userInitiated = true)
            }
        })

        swPcAutoJitter.setOnCheckedChangeListener { _, isChecked ->
            if (updatingPcUiFromRemote) return@setOnCheckedChangeListener
            sendPcControlCommand("auto_jitter=${if (isChecked) 1 else 0}", userInitiated = true)
        }

        sbPcVolume.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(seekBar: SeekBar?, progress: Int, fromUser: Boolean) {
                tvPcVolLabel.text = "PC Output Volume (Phone -> PC): $progress %"
                if (fromUser) sendPcControlThrottled("vol=$progress")
            }
            override fun onStartTrackingTouch(seekBar: SeekBar?) { draggingPcVolume = true }
            override fun onStopTrackingTouch(seekBar: SeekBar?) {
                draggingPcVolume = false
                sendPcControlCommand("vol=${seekBar?.progress ?: 100}", userInitiated = true)
            }
        })

        btnPcMute.setOnClickListener {
            sendPcControlCommand("mute=${if (!pcMuted) 1 else 0}", userInitiated = true)
        }

        btnPcRecord.setOnClickListener {
            sendPcControlCommand("record=${if (!pcRecording) 1 else 0}", userInitiated = true)
        }

        btnPcResetStats.setOnClickListener {
            sendPcControlCommand("reset_stats=1", userInitiated = true)
        }
    }

    private fun sendPcControlThrottled(cmd: String) {
        val now = System.currentTimeMillis()
        if (now - lastPcSeekSendAt >= 80L) {
            lastPcSeekSendAt = now
            sendPcControlCommand(cmd, userInitiated = false)
        }
    }

    private fun pollRemoteActionsFromTrustedPeer() {
        while (true) {
            val action = NativeStreamer.nativePollRemoteAction()
            if (action.isBlank()) break
            when (action) {
                "mode=receive" -> switchTab(Tab.RECEIVE)
                "mode=send" -> {
                    stopReceiveService()
                    switchTab(Tab.SEND)
                }
                "rx_start=1" -> {
                    if (!AudioReceiveService.telemetry.listening) {
                        requestNotifAndStartReceive()
                    }
                }
                "rx_start=0" -> stopReceiveService()
            }
        }
    }

    private fun refreshPendingTrustBanner() {
        val raw = NativeStreamer.nativeGetPendingRequests()
        if (raw == lastPendingRendered) return
        lastPendingRendered = raw
        llPendingTrust.removeAllViews()
        if (raw.isBlank()) {
            btnModeTrust.text = "TRUST"
            return
        }
        val lines = raw.lines().filter { it.isNotBlank() }
        btnModeTrust.text = "TRUST (${lines.size}!)"

        for (line in lines) {
            val p = line.split("|")
            if (p.size < 4) continue
            val pub = p[0]
            val fp = p[1]
            val name = p[2]
            val ip = p[3]

            val card = MaterialCardView(this).apply {
                setCardBackgroundColor(Color.parseColor("#422006"))
                strokeColor = Color.parseColor("#F59E0B")
                strokeWidth = 2
                radius = 24f
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = 8 }
            }
            val box = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(28, 22, 28, 22)
            }
            box.addView(TextView(this).apply {
                text = "[Ed25519] Trust request from $name\nFingerprint: $fp  ($ip)"
                setTextColor(Color.parseColor("#FEF08A"))
                textSize = 12f
            })
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                setPadding(0, 12, 0, 0)
            }
            row.addView(MaterialButton(this).apply {
                text = "TRUST"
                setBackgroundColor(Color.parseColor("#16A34A"))
                setTextColor(Color.WHITE)
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = 8
                }
                setOnClickListener {
                    NativeStreamer.nativeTrustPeer(pub, name)
                    lastPendingRendered = ""
                    refreshPendingTrustBanner()
                    renderTrustedPeersList()
                    Toast.makeText(this@MainActivity, "Trusted $name [$fp]", Toast.LENGTH_SHORT).show()
                }
            })
            row.addView(MaterialButton(this).apply {
                text = "DENY"
                setBackgroundColor(Color.parseColor("#7F1D1D"))
                setTextColor(Color.WHITE)
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
                setOnClickListener {
                    NativeStreamer.nativeRejectPending(pub)
                    lastPendingRendered = ""
                    refreshPendingTrustBanner()
                }
            })
            box.addView(row)
            card.addView(box)
            llPendingTrust.addView(card)
        }
    }

    private fun renderTrustedPeersList() {
        llTrustedPeers.removeAllViews()
        val raw = NativeStreamer.nativeGetTrustedPeers()
        if (raw.isBlank()) {
            llTrustedPeers.addView(TextView(this).apply {
                text = "No trusted devices yet.\nWhen your PC requests trust, tap TRUST on the amber banner above."
                setTextColor(Color.parseColor("#94A3B8"))
                textSize = 12f
            })
            return
        }
        for (line in raw.lines().filter { it.isNotBlank() }) {
            val p = line.split("|")
            if (p.size < 3) continue
            val pub = p[0]
            val fp = p[1]
            val name = p[2]
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                setPadding(0, 6, 0, 6)
            }
            row.addView(TextView(this).apply {
                text = "$name\n[$fp]"
                setTextColor(Color.WHITE)
                textSize = 12f
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            })
            row.addView(MaterialButton(this, null, com.google.android.material.R.attr.materialButtonOutlinedStyle).apply {
                text = "Remove"
                textSize = 11f
                setOnClickListener {
                    NativeStreamer.nativeUntrustPeer(pub)
                    renderTrustedPeersList()
                }
            })
            llTrustedPeers.addView(row)
        }
    }

    private fun sendPcControlCommand(
        cmd: String,
        userInitiated: Boolean = false,
        showSyncToast: Boolean = false
    ) {
        var ip = etIp.text?.toString()?.trim().orEmpty()
        if (ip.isBlank()) {
            val activeSenderIp = AudioReceiveService.telemetry.sender.substringBefore(':').trim()
            if (activeSenderIp.isNotBlank()) {
                etIp.setText(activeSenderIp)
                ip = activeSenderIp
            }
        }
        val port = etPort.text?.toString()?.trim()?.toIntOrNull() ?: 55100
        if (ip.isBlank()) {
            if (userInitiated) {
                tvPcRemoteStatus.text = "No target PC IP — scan or enter PC IP on the SEND tab first."
                tvPcRemoteStatus.setTextColor(Color.parseColor("#FCA5A5"))
                Toast.makeText(this, "Select or enter your PC IP on the SEND tab first", Toast.LENGTH_SHORT).show()
            }
            return
        }

        if (userInitiated && cmd.isNotEmpty() && cmd != "pair_request=1" && pcConnected && !pcAuthTrusted) {
            Toast.makeText(
                this,
                "PC has not trusted this device yet — tap 'Request Trust on PC' and click TRUST on PC!",
                Toast.LENGTH_LONG
            ).show()
        }

        if (!userInitiated && cmd.isEmpty() && !pcSyncInFlight.compareAndSet(false, true)) return
        if (userInitiated || cmd.isNotEmpty()) pcSyncInFlight.set(true)
        lastPcPollAt = System.currentTimeMillis()

        val reqSeq = pcCtrlSeq.incrementAndGet()
        if (showSyncToast) {
            tvPcRemoteStatus.text = "Syncing with $ip:$port..."
            tvPcRemoteStatus.setTextColor(Color.parseColor("#38BDF8"))
        }

        Thread {
            val reply = try {
                NativeStreamer.nativePcControl(ip, port, cmd)
            } catch (_: Exception) {
                ""
            } finally {
                pcSyncInFlight.set(false)
            }
            runOnUiThread {
                // Ignore stale background polls if a newer command already went out
                if (!userInitiated && reqSeq < pcCtrlSeq.get()) return@runOnUiThread
                applyPcRemoteState(reply, ip, port)
                if (showSyncToast) {
                    val msg = when {
                        reply.isBlank() -> "No reply from $ip:$port — check PC app & Windows Firewall"
                        pcAuthTrusted -> "Synced with $pcPeerName (Trusted)"
                        else -> "Connected to $pcPeerName — tap 'Request Trust on PC' to enable control"
                    }
                    Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
                }
            }
        }.start()
    }

    private fun applyPcRemoteState(raw: String, ip: String, port: Int) {
        if (raw.isBlank()) {
            pcConnected = false
            pcAuthTrusted = false
            tvPcRemoteStatus.text = "No reply from $ip:$port (keep flaccast-pc running & allow UDP $port in Firewall)"
            tvPcRemoteStatus.setTextColor(Color.parseColor("#FCA5A5"))
            btnRequestTrust.visibility = View.GONE
            llPcControlsBody.alpha = 0.55f
            return
        }

        val map = mutableMapOf<String, String>()
        for (line in raw.lineSequence()) {
            val idx = line.indexOf('=')
            if (idx > 0) map[line.substring(0, idx).trim()] = line.substring(idx + 1).trim()
        }

        pcConnected = true
        pcPeerPub = map["peer_pub"].orEmpty()
        val fp = map["peer_fp"].orEmpty()
        pcPeerName = map["peer_name"] ?: "PC"
        pcAuthTrusted = map["auth"] == "trusted"
        val authErr = map["auth_err"].orEmpty()
        val mode = map["mode"] ?: "receive"
        val txRunning = map["tx_running"] == "1"
        val txSrc = map["tx_source"] ?: "process_loopback"
        val txGain = map["tx_gain"]?.toIntOrNull()?.coerceIn(0, 200) ?: 100

        val vol = map["vol"]?.toIntOrNull()?.coerceIn(0, 200) ?: 100
        val mute = map["mute"] == "1"
        val lat = map["latency"]?.toIntOrNull()?.coerceIn(5, 120) ?: 25
        val effLat = map["eff_latency"]?.toIntOrNull() ?: lat
        val autoJ = map["auto_jitter"] != "0"
        val rec = map["recording"] == "1"
        val recSecs = map["rec_secs"] ?: "0.0"
        val underruns = map["underruns"] ?: "0"
        val lost = map["lost"] ?: "0"
        val bufMs = map["buf_ms"] ?: "0.0"
        val dacSr = map["dac_sr"] ?: "48000"
        val selected = map["selected"].orEmpty()
        val devs = map["devices"]?.split("||")?.map { it.trim() }?.filter { it.isNotEmpty() } ?: emptyList()

        pcMuted = mute
        pcRecording = rec
        pcTxRunning = txRunning
        pcMode = mode

        updatingPcUiFromRemote = true
        try {
            val authBadge = when {
                pcAuthTrusted -> "TRUSTED"
                authErr.isNotBlank() -> "UNTRUSTED ($authErr)"
                else -> "UNTRUSTED — tap Request Trust"
            }
            val modeBadge = if (txRunning) "SENDING" else mode.uppercase(Locale.US)
            tvPcRemoteStatus.text =
                "$pcPeerName [$fp] • $authBadge • Mode: $modeBadge\nDAC ${dacSr}Hz • Buf ${bufMs}ms • Underruns: $underruns • Lost: $lost"
            tvPcRemoteStatus.setTextColor(
                if (pcAuthTrusted) Color.parseColor("#86EFAC") else Color.parseColor("#FDE047")
            )

            btnRequestTrust.visibility = if (pcAuthTrusted) View.GONE else View.VISIBLE
            llPcControlsBody.alpha = if (pcAuthTrusted) 1.0f else 0.55f

            // Live-reflect PC Sender state on RECEIVE tab (never gets stuck on one color!)
            if (pcTxRunning) {
                btnPcToggleSend.text = "STOP PC -> PHONE STREAM"
                btnPcToggleSend.setBackgroundColor(Color.parseColor("#DC2626"))
                btnPcToggleSend.setTextColor(Color.WHITE)
            } else {
                btnPcToggleSend.text = "START PC -> PHONE STREAM"
                btnPcToggleSend.setBackgroundColor(Color.parseColor("#16A34A"))
                btnPcToggleSend.setTextColor(Color.WHITE)
            }

            // Live-reflect PC Receiver readiness on SEND tab
            if (!pcTxRunning && pcMode == "receive") {
                btnPcModeReceive.text = "PC Ready (RECEIVE Mode)"
                btnPcModeReceive.setBackgroundColor(Color.parseColor("#1E3A5F"))
                btnPcModeReceive.setTextColor(Color.parseColor("#7DD3FC"))
            } else {
                btnPcModeReceive.text = "Switch PC to RECEIVE Mode"
                btnPcModeReceive.setBackgroundColor(Color.parseColor("#0284C7"))
                btnPcModeReceive.setTextColor(Color.WHITE)
            }

            highlightSourceButton(btnPcSrcNoApo, txSrc == "process_loopback")
            highlightSourceButton(btnPcSrcLoopback, txSrc == "endpoint_loopback")
            highlightSourceButton(btnPcSrcMic, txSrc == "mic")

            if (!draggingPcTxGain) {
                sbPcTxGain.progress = txGain
                tvPcTxGainLabel.text = "PC Send Gain (PC -> Phone): $txGain %"
            }
            if (!draggingPcLatency) {
                sbPcLatency.progress = (lat - 5).coerceIn(0, 115)
                tvPcLatencyLabel.text = if (effLat != lat) {
                    "PC Buffer (lag): $lat ms (auto: $effLat ms)"
                } else {
                    "PC Buffer (lag): $lat ms"
                }
            }
            if (swPcAutoJitter.isChecked != autoJ) swPcAutoJitter.isChecked = autoJ
            if (!draggingPcVolume) {
                sbPcVolume.progress = vol
                tvPcVolLabel.text = "PC Output Volume (Phone -> PC): $vol %"
            }
            btnPcMute.text = if (mute) "Unmute PC" else "Mute PC"
            btnPcRecord.text = if (rec) "STOP (${recSecs}s)" else "REC .flac"

            if (devs.isNotEmpty() && devs != pcDevices) {
                pcDevices = devs
                val adapter = ArrayAdapter(this, android.R.layout.simple_spinner_item, pcDevices).apply {
                    setDropDownViewResource(android.R.layout.simple_spinner_dropdown_item)
                }
                spPcDevice.adapter = adapter
            }
            if (selected.isNotEmpty()) {
                val idx = pcDevices.indexOf(selected)
                if (idx >= 0 && spPcDevice.selectedItemPosition != idx) {
                    spPcDevice.setSelection(idx, false)
                }
            }
        } finally {
            updatingPcUiFromRemote = false
        }
    }

    private fun highlightSourceButton(btn: MaterialButton, active: Boolean) {
        btn.setBackgroundColor(
            if (active) Color.parseColor("#0369A1") else Color.parseColor("#1E293B")
        )
        btn.setTextColor(if (active) Color.WHITE else Color.parseColor("#CBD5E1"))
    }

    override fun onResume() {
        super.onResume()
        updateLocalIpDisplay()
        refreshMicDevices()
        renderTrustedPeersList()
        uiHandler.post(uiTicker)
    }

    override fun onPause() {
        super.onPause()
        uiHandler.removeCallbacks(uiTicker)
    }

    private fun switchTab(tab: Tab) {
        currentTab = tab
        panelSend.visibility = if (tab == Tab.SEND) View.VISIBLE else View.GONE
        panelReceive.visibility = if (tab == Tab.RECEIVE) View.VISIBLE else View.GONE
        panelTrust.visibility = if (tab == Tab.TRUST) View.VISIBLE else View.GONE
        cardPcRemote.visibility = if (tab == Tab.TRUST) View.GONE else View.VISIBLE

        if (tab == Tab.SEND) {
            tvPcRemoteTitle.text = "Remote PC Receiver (Phone -> PC)"
            llPcRemoteForSend.visibility = View.VISIBLE
            llPcRemoteForReceive.visibility = View.GONE
        } else if (tab == Tab.RECEIVE) {
            tvPcRemoteTitle.text = "Remote PC Sender (PC -> Phone)"
            llPcRemoteForSend.visibility = View.GONE
            llPcRemoteForReceive.visibility = View.VISIBLE
        }

        styleTabBtn(btnModeSend, tab == Tab.SEND)
        styleTabBtn(btnModeReceive, tab == Tab.RECEIVE)
        styleTabBtn(btnModeTrust, tab == Tab.TRUST)

        if (tab == Tab.RECEIVE) updateLocalIpDisplay()
        if (tab == Tab.TRUST) renderTrustedPeersList()
        refreshUi()
    }

    private fun styleTabBtn(btn: MaterialButton, active: Boolean) {
        btn.setBackgroundColor(if (active) Color.parseColor("#0284C7") else Color.parseColor("#1E293B"))
        btn.setTextColor(if (active) Color.WHITE else Color.parseColor("#94A3B8"))
    }

    private fun updateLocalIpDisplay() {
        val ips = NetworkUtils.getLocalIpv4Addresses()
        tvLocalIp.text = if (ips.isEmpty()) "IP: not connected to Wi-Fi" else "IP: ${ips.joinToString("  |  ")}"
    }

    private fun runDiscovery(silent: Boolean) {
        if (!scanning.compareAndSet(false, true)) return
        lastAutoScanAt = System.currentTimeMillis()
        if (!silent) {
            btnDiscover.isEnabled = false
            tvDiscoverStatus.text = "Scanning network for PC & Android receivers..."
        }
        Thread {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            val mLock = try {
                wm?.createMulticastLock("FlacCast:Scan")?.apply {
                    setReferenceCounted(false)
                    acquire()
                }
            } catch (_: Exception) {
                null
            }
            val found = try {
                val bcastCsv = NetworkUtils.getSubnetBroadcastCsv()
                val raw = NativeStreamer.nativeDiscoverAll(bcastCsv, 1200)
                val localIps = NetworkUtils.getLocalIpv4Addresses().toSet()
                NetworkUtils.parseDiscoveryOutput(raw, excludeLocalIps = localIps)
            } catch (_: Exception) {
                emptyList()
            } finally {
                try {
                    if (mLock?.isHeld == true) mLock.release()
                } catch (_: Exception) {
                }
                scanning.set(false)
            }

            runOnUiThread {
                btnDiscover.isEnabled = true
                discoveredDevices = found
                renderDiscoveredDevices()
                if (found.isNotEmpty()) {
                    tvDiscoverStatus.text = "Found ${found.size} device(s) — tap to select:"
                    val currentIp = etIp.text?.toString()?.trim().orEmpty()
                    val currentMatches = found.any { it.ip == currentIp }
                    if (currentIp.isBlank() || (!userEditedIp && !currentMatches)) {
                        selectReceiver(found.first())
                    }
                } else if (!silent || discoveredDevices.isEmpty()) {
                    tvDiscoverStatus.text = "No receivers found yet (auto-scanning every 5s) — or type IP."
                }
            }
        }.start()
    }

    private fun renderDiscoveredDevices() {
        llDiscoveredDevices.removeAllViews()
        val selectedIp = etIp.text?.toString()?.trim().orEmpty()
        val selectedPort = etPort.text?.toString()?.trim()?.toIntOrNull() ?: 55100
        for (dev in discoveredDevices) {
            val isSelected = dev.ip == selectedIp && dev.port == selectedPort
            val btn = MaterialButton(this, null, com.google.android.material.R.attr.materialButtonOutlinedStyle).apply {
                text = "${dev.name}   •   ${dev.ip}:${dev.port}"
                textSize = 12f
                isAllCaps = false
                setTextColor(if (isSelected) Color.WHITE else Color.parseColor("#CBD5E1"))
                setBackgroundColor(if (isSelected) Color.parseColor("#0369A1") else Color.parseColor("#1E293B"))
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = 6 }
                setOnClickListener {
                    userEditedIp = true
                    selectReceiver(dev)
                    renderDiscoveredDevices()
                }
            }
            llDiscoveredDevices.addView(btn)
        }
    }

    private fun selectReceiver(dev: DiscoveredReceiver) {
        etIp.setText(dev.ip)
        etPort.setText(dev.port.toString())
        saveTarget(dev.ip, dev.port)
        sendPcControlCommand("")
    }

    private fun requestPermissionsAndStartSend() {
        val needed = mutableListOf<String>()
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            needed.add(Manifest.permission.RECORD_AUDIO)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            needed.add(Manifest.permission.POST_NOTIFICATIONS)
        }
        if (needed.isNotEmpty()) permissionLauncher.launch(needed.toTypedArray()) else proceedStartAfterPermissions()
    }

    private fun proceedStartAfterPermissions() {
        val ip = etIp.text?.toString()?.trim().orEmpty()
        val port = etPort.text?.toString()?.trim()?.toIntOrNull() ?: 55100
        if (ip.isBlank()) {
            Toast.makeText(this, "Select or enter a target PC IP first", Toast.LENGTH_SHORT).show()
            return
        }
        saveTarget(ip, port)
        val wantSystemAudio = !pendingForceMicOnly && rbSystemAudio.isChecked
        pendingForceMicOnly = false
        if (wantSystemAudio) {
            val mgr = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
            val captureIntent = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                mgr.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
            } else {
                mgr.createScreenCaptureIntent()
            }
            projectionLauncher.launch(captureIntent)
        } else {
            launchSendService(systemAudio = false, projCode = Activity.RESULT_CANCELED, projData = null)
        }
    }

    private fun launchSendService(systemAudio: Boolean, projCode: Int, projData: Intent?) {
        val ip = etIp.text?.toString()?.trim().orEmpty()
        val port = etPort.text?.toString()?.trim()?.toIntOrNull() ?: 55100
        val useFlac = rbFlac.isChecked
        val blockSize = if (rb256.isChecked) 256 else 192
        activeStreamIsSystemAudio = systemAudio
        val intent = Intent(this, AudioStreamService::class.java).apply {
            action = AudioStreamService.ACTION_START
            putExtra(AudioStreamService.EXTRA_IP, ip)
            putExtra(AudioStreamService.EXTRA_PORT, port)
            putExtra(AudioStreamService.EXTRA_USE_FLAC, useFlac)
            putExtra(AudioStreamService.EXTRA_BLOCK_SIZE, blockSize)
            putExtra(AudioStreamService.EXTRA_SYSTEM_AUDIO, systemAudio)
            putExtra(AudioStreamService.EXTRA_MIC_DEVICE_ID, selectedMicId)
            putExtra(AudioStreamService.EXTRA_MIC_GAIN_PCT, micGainPct)
            putExtra(AudioStreamService.EXTRA_PROJ_RESULT_CODE, projCode)
            if (projData != null) putExtra(AudioStreamService.EXTRA_PROJ_DATA, projData)
        }
        ContextCompat.startForegroundService(this, intent)
        refreshUi()
    }

    private fun stopSendService() {
        startService(Intent(this, AudioStreamService::class.java).apply { action = AudioStreamService.ACTION_STOP })
        refreshUi()
    }

    private fun requestNotifAndStartReceive() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            notifPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else {
            launchReceiveService()
        }
    }

    private fun launchReceiveService() {
        val port = etRxPort.text?.toString()?.trim()?.toIntOrNull()?.coerceIn(1024, 65535) ?: 55100
        val latencyMs = sbRxLatency.progress + 5
        val volPct = sbRxVolume.progress
        prefs.edit().putInt("rx_port", port).putInt("rx_latency_ms", latencyMs).putInt("rx_vol_pct", volPct).apply()

        val intent = Intent(this, AudioReceiveService::class.java).apply {
            action = AudioReceiveService.ACTION_START
            putExtra(AudioReceiveService.EXTRA_PORT, port)
            putExtra(AudioReceiveService.EXTRA_LATENCY_MS, latencyMs)
            putExtra(AudioReceiveService.EXTRA_VOLUME_PCT, volPct)
            putExtra(AudioReceiveService.EXTRA_MUTED, rxMuted)
        }
        ContextCompat.startForegroundService(this, intent)
        refreshUi()
    }

    private fun stopReceiveService() {
        startService(Intent(this, AudioReceiveService::class.java).apply { action = AudioReceiveService.ACTION_STOP })
        refreshUi()
    }

    private fun playMediaTestBeep() {
        Thread {
            try {
                val sr = 48000
                val frames = (sr * 0.45).toInt()
                val buf = ShortArray(frames * 2)
                for (i in 0 until frames) {
                    val env = when {
                        i < 480 -> i / 480.0
                        i > frames - 960 -> (frames - i) / 960.0
                        else -> 1.0
                    }
                    val sample = (kotlin.math.sin(2.0 * Math.PI * 440.0 * i / sr) * 14000.0 * env).toInt().toShort()
                    buf[i * 2] = sample
                    buf[i * 2 + 1] = sample
                }
                val track = AudioTrack.Builder()
                    .setAudioAttributes(
                        AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_MEDIA)
                            .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                            .setAllowedCapturePolicy(AudioAttributes.ALLOW_CAPTURE_BY_ALL)
                            .build()
                    )
                    .setAudioFormat(
                        AudioFormat.Builder()
                            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                            .setSampleRate(sr)
                            .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                            .build()
                    )
                    .setTransferMode(AudioTrack.MODE_STATIC)
                    .setBufferSizeInBytes(buf.size * 2)
                    .build()
                track.write(buf, 0, buf.size)
                track.play()
                Thread.sleep(520)
                track.stop()
                track.release()
            } catch (_: Exception) {
            }
        }.start()
    }

    private fun saveTarget(ip: String, port: Int) {
        prefs.edit().putString("pc_ip", ip).putInt("pc_port", port).apply()
    }

    private fun refreshUi() {
        val sendT = AudioStreamService.telemetry
        val rxT = AudioReceiveService.telemetry

        when {
            sendT.running && rxT.listening -> {
                tvLiveBadge.text = "● FULL DUPLEX"
                tvLiveBadge.setTextColor(Color.parseColor("#38BDF8"))
            }
            sendT.running -> {
                tvLiveBadge.text = "● SENDING"
                tvLiveBadge.setTextColor(Color.parseColor("#22C55E"))
            }
            rxT.listening && rxT.streamActive -> {
                tvLiveBadge.text = "● RECEIVING"
                tvLiveBadge.setTextColor(Color.parseColor("#22C55E"))
            }
            rxT.listening -> {
                tvLiveBadge.text = "● LISTENING"
                tvLiveBadge.setTextColor(Color.parseColor("#38BDF8"))
            }
            else -> {
                tvLiveBadge.text = "OFFLINE"
                tvLiveBadge.setTextColor(Color.parseColor("#94A3B8"))
            }
        }

        if (sendT.running) {
            btnToggleStream.text = "STOP STREAM"
            btnToggleStream.setBackgroundColor(Color.parseColor("#DC2626"))
            btnToggleDuplexMic.text = "STOP MIC -> PC"
            btnToggleDuplexMic.setBackgroundColor(Color.parseColor("#DC2626"))
            val rttStr = if (sendT.rttMs >= 0) String.format(Locale.US, "%.1f ms", sendT.rttMs) else "—"
            val peakNote = if (sendT.silenceHint.isNotBlank()) {
                "0% (${sendT.silenceHint})"
            } else {
                "${sendT.inputPeakPct}%"
            }
            val summary = buildString {
                appendLine("Status:   ${sendT.status}")
                appendLine("Mode:     ${sendT.modeLabel}")
                appendLine(String.format(Locale.US, "Bitrate:  %.0f kbps (-%.0f%%)  •  Input: %s", sendT.netKbps, sendT.compPct, peakNote))
                append("Ping: $rttStr  •  Packets: ${sendT.packetsSent}")
            }
            tvStats.text = summary
            tvDuplexMicStats.text = summary
        } else {
            btnToggleStream.text = "START STREAM"
            btnToggleStream.setBackgroundColor(Color.parseColor("#0284C7"))
            btnToggleDuplexMic.text = "START MIC -> PC (Full-Duplex)"
            btnToggleDuplexMic.setBackgroundColor(Color.parseColor("#16A34A"))
            tvStats.text = sendT.status
            tvDuplexMicStats.text = "Mic inactive. Tap START to talk to PC while listening."
        }

        if (rxT.listening) {
            btnToggleReceive.text = "STOP RECEIVING"
            btnToggleReceive.setBackgroundColor(Color.parseColor("#DC2626"))

            // Sync local Receive controls if a trusted PC remotely changed our volume/mute/buffer!
            if (!draggingRxVol && sbRxVolume.progress != rxT.volumePct) {
                sbRxVolume.progress = rxT.volumePct.coerceIn(0, 200)
                tvRxVolLabel.text = "Receive Volume: ${rxT.volumePct} %"
            }
            if (rxMuted != rxT.muted) {
                rxMuted = rxT.muted
                btnRxMute.text = if (rxMuted) "Unmute" else "Mute"
            }
            if (!draggingRxLat && (sbRxLatency.progress + 5) != rxT.targetLatencyMs) {
                sbRxLatency.progress = (rxT.targetLatencyMs - 5).coerceIn(0, 115)
                tvRxLatencyLabel.text = "Target Jitter Buffer: ${rxT.targetLatencyMs} ms"
            }

            tvRxStats.text = if (rxT.streamActive) {
                buildString {
                    appendLine("Status:  LIVE from ${rxT.sender}")
                    appendLine("Codec:   ${rxT.codecLabel} (${rxT.sampleRate} Hz, ${rxT.channels} ch)")
                    appendLine(String.format(Locale.US, "Bitrate: %.0f kbps (-%.0f%%)  •  Buf: %.1f ms", rxT.netKbps, rxT.compPct, rxT.bufferedMs))
                    append("Packets: ${rxT.packetsRx} rx / ${rxT.packetsLost} lost")
                }
            } else {
                "${rxT.status}\nDiscoverable on LAN as '${Build.MODEL} (Android)'."
            }
        } else {
            btnToggleReceive.text = "START RECEIVING"
            btnToggleReceive.setBackgroundColor(Color.parseColor("#16A34A"))
            tvRxStats.text = rxT.status
        }
    }
}
