package com.flaccast.app

/**
 * JNI bridge to the compiled Rust native core (`libflaccast_android.so`).
 * Includes Ed25519 identity/trust, Sender, Receiver (with Volume/Mute), LAN Discovery,
 * and Signed Remote Control.
 */
object NativeStreamer {
    init {
        System.loadLibrary("flaccast_android")
    }

    // --- Ed25519 Identity & Trust Store ---
    /** Returns `"fingerprint|pubkey_hex|device_name"`. */
    external fun nativeInitAuth(filesDir: String, deviceName: String): String
    /** Returns newline-separated `"pubkey|fingerprint|name"`. */
    external fun nativeGetTrustedPeers(): String
    /** Returns newline-separated `"pubkey|fingerprint|name|ip"`. */
    external fun nativeGetPendingRequests(): String
    external fun nativeTrustPeer(pubkeyHex: String, name: String): Boolean
    external fun nativeRejectPending(pubkeyHex: String)
    external fun nativeUntrustPeer(pubkeyHex: String)
    /** Polls any remote mode/service action sent by a trusted PC (e.g. `"mode=send"`). */
    external fun nativePollRemoteAction(): String

    // --- Sender ---
    external fun nativeStart(
        ip: String,
        port: Int,
        useFlac: Boolean,
        sampleRate: Int,
        channels: Int,
        blockSize: Int
    ): Long

    external fun nativeSendSamples(
        handle: Long,
        samples: ShortArray,
        count: Int
    ): Int

    /** Returns `[packetsSent, netKbpsX10, rawKbpsX10, compPctX10, rttUs]`. */
    external fun nativeGetStats(handle: Long): LongArray

    external fun nativeStop(handle: Long)

    // --- Multi-Device LAN Discovery ---
    external fun nativeDiscoverAll(broadcastCsv: String, timeoutMs: Int): String

    // --- Receiver ---
    external fun nativeReceiverStart(
        port: Int,
        deviceName: String,
        targetLatencyMs: Int
    ): Long

    external fun nativeReceiverReadAudio(
        handle: Long,
        outPcm: ShortArray,
        stereoFrames: Int
    ): Int

    external fun nativeReceiverSetLatency(handle: Long, targetLatencyMs: Int)
    external fun nativeReceiverSetVolume(handle: Long, volPct: Int)
    external fun nativeReceiverSetMute(handle: Long, muted: Boolean)
    /** Returns `[volPct, muted(0/1), latencyMs, autoJitter(0/1)]`. */
    external fun nativeReceiverGetControls(handle: Long): LongArray

    /**
     * Returns `[active(0/1), packetsRx, packetsLost, netKbpsX10, rawKbpsX10,
     *            compPctX10, bufferedMsX10, codecId, sampleRate, channels]`.
     */
    external fun nativeReceiverGetStats(handle: Long): LongArray

    external fun nativeReceiverGetSender(handle: Long): String

    external fun nativeReceiverStop(handle: Long)

    // --- Signed Phone -> PC / Peer Remote Control (Ed25519) ---
    external fun nativePcControl(ip: String, port: Int, cmd: String): String
}
