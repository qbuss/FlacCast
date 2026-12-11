//! Native Rust JNI library (`libflaccast_android.so`) for Android.
//!
//! Provides:
//! 1. **Ed25519 Identity & Trust Store** (persistent private/public keypair + trusted peers)
//! 2. **Sender** — zero-lookahead RFC 9639 FLAC / PCM UDP streamer with WMM AC_VO QoS
//! 3. **Receiver** — UDP FLAC/PCM decoder + Hermite drift-sync jitter buffer + Volume/Mute + Ed25519 remote control
//! 4. **LAN Scanner** — multi-device subnet broadcast discovery
//! 5. **Signed Remote Control Client** — controls trusted PCs or Android peers over UDP

use flaccast_core::auth::{now_unix_ms, DeviceTrustStore, PendingTrustRequest, VerifyOutcome};
use flaccast_core::flac::{FlacFrameDecoder, FlacFrameEncoder};
use flaccast_core::jitter::AudioJitterBuffer;
use flaccast_core::protocol::{
    decode_ping_pong_timestamp, encode_control, encode_packet, encode_ping_pong,
    format_discovery_reply, parse_discovery_reply, Codec, PacketHeader, PacketType,
    DEFAULT_DISCOVERY_PORT, DISCOVERY_QUERY, HEADER_SIZE, MAX_UDP_PACKET_SIZE,
};
use jni::objects::{JClass, JShortArray, JString};
use jni::sys::{jboolean, jint, jlong, jlongArray, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;
use parking_lot::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// ===========================================================================
// 0. GLOBAL ED25519 TRUST STORE & PENDING REQUESTS
// ===========================================================================

struct GlobalAuth {
    store: Mutex<Option<DeviceTrustStore>>,
    pending: Mutex<Vec<PendingTrustRequest>>,
    remote_actions: Mutex<VecDeque<String>>,
    clock_offsets: Mutex<BTreeMap<String, i64>>,
}

static AUTH: OnceLock<GlobalAuth> = OnceLock::new();

fn auth() -> &'static GlobalAuth {
    AUTH.get_or_init(|| GlobalAuth {
        store: Mutex::new(None),
        pending: Mutex::new(Vec::new()),
        remote_actions: Mutex::new(VecDeque::new()),
        clock_offsets: Mutex::new(BTreeMap::new()),
    })
}

fn record_pending(req: PendingTrustRequest) {
    let mut list = auth().pending.lock();
    if let Some(ex) = list.iter_mut().find(|r| r.pubkey_hex == req.pubkey_hex) {
        ex.name = req.name;
        ex.source_ip = req.source_ip;
    } else {
        list.push(req);
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeInitAuth<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    files_dir: JString<'local>,
    device_name: JString<'local>,
) -> jstring {
    let dir: String = env
        .get_string(&files_dir)
        .map(|s| s.into())
        .unwrap_or_else(|_| "/data/local/tmp".to_string());
    let name: String = env
        .get_string(&device_name)
        .map(|s| s.into())
        .unwrap_or_else(|_| "Android".to_string());

    let store = DeviceTrustStore::load_or_create(Path::new(&dir), name);
    let info = format!(
        "{}|{}|{}",
        store.fingerprint(),
        store.pubkey_hex(),
        store.device_name
    );
    *auth().store.lock() = Some(store);

    match env.new_string(info) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeGetTrustedPeers<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    let out = {
        let guard = auth().store.lock();
        if let Some(ref store) = *guard {
            store
                .list_trusted()
                .into_iter()
                .map(|p| format!("{}|{}|{}", p.pubkey_hex, p.fingerprint, p.name))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            String::new()
        }
    };
    match env.new_string(out) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeGetPendingRequests<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    let out = auth()
        .pending
        .lock()
        .iter()
        .map(|r| format!("{}|{}|{}|{}", r.pubkey_hex, r.fingerprint, r.name, r.source_ip))
        .collect::<Vec<_>>()
        .join("\n");
    match env.new_string(out) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeTrustPeer<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    pubkey_hex: JString<'local>,
    name: JString<'local>,
) -> jboolean {
    let pk: String = env.get_string(&pubkey_hex).map(|s| s.into()).unwrap_or_default();
    let nm: String = env.get_string(&name).map(|s| s.into()).unwrap_or_default();
    let ok = {
        let mut guard = auth().store.lock();
        guard
            .as_mut()
            .map(|s| s.trust_peer(&pk, &nm))
            .unwrap_or(false)
    };
    if ok {
        let pk_l = pk.trim().to_ascii_lowercase();
        auth().pending.lock().retain(|r| r.pubkey_hex != pk_l);
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeRejectPending<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    pubkey_hex: JString<'local>,
) {
    let pk: String = env.get_string(&pubkey_hex).map(|s| s.into()).unwrap_or_default();
    let pk_l = pk.trim().to_ascii_lowercase();
    auth().pending.lock().retain(|r| r.pubkey_hex != pk_l);
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeUntrustPeer<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    pubkey_hex: JString<'local>,
) {
    let pk: String = env.get_string(&pubkey_hex).map(|s| s.into()).unwrap_or_default();
    if let Some(ref mut store) = *auth().store.lock() {
        store.untrust_peer(&pk);
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativePollRemoteAction<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    let act = auth().remote_actions.lock().pop_front().unwrap_or_default();
    match env.new_string(act) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[cfg(unix)]
fn apply_low_latency_qos(socket: &UdpSocket) {
    use std::os::unix::io::AsRawFd;
    let fd = socket.as_raw_fd();
    // DSCP EF (0xB8) -> Wi-Fi WMM AC_VO (Voice priority) for minimum Wi-Fi jitter
    let tos: libc::c_int = 0xB8;
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_TOS,
            &tos as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(not(unix))]
fn apply_low_latency_qos(_socket: &UdpSocket) {}

// ===========================================================================
// 1. SENDER (Android -> PC or Android -> Android)
// ===========================================================================

struct NativeStreamer {
    socket: UdpSocket,
    target: SocketAddr,
    codec: Codec,
    sample_rate: u32,
    channels: u8,
    seq: u32,
    frame_num: u32,

    encoder: FlacFrameEncoder,
    pcm_buf: Vec<i16>,
    payload_buf: Vec<u8>,
    packet_buf: Vec<u8>,
    ping_buf: Vec<u8>,
    pong_rx_buf: [u8; 64],

    start_time: Instant,
    last_ping_at: Instant,
    window_start: Instant,
    window_net_bytes: u64,
    window_raw_bytes: u64,

    packets_sent: u64,
    net_kbps_x10: i64,
    raw_kbps_x10: i64,
    comp_pct_x10: i64,
    rtt_us: i64,
}

impl NativeStreamer {
    fn new(
        ip: &str,
        port: u16,
        codec: Codec,
        sample_rate: u32,
        channels: u8,
        block_size: u16,
    ) -> Result<Self, String> {
        let target: SocketAddr = format!("{ip}:{port}")
            .parse()
            .map_err(|e| format!("Invalid target address {ip}:{port}: {e}"))?;

        let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("UDP bind failed: {e}"))?;
        apply_low_latency_qos(&socket);
        let _ = socket.set_nonblocking(true);

        let now = Instant::now();
        Ok(Self {
            socket,
            target,
            codec,
            sample_rate,
            channels,
            seq: 0,
            frame_num: 0,
            encoder: FlacFrameEncoder::new(),
            pcm_buf: Vec::with_capacity(block_size as usize * channels as usize),
            payload_buf: Vec::with_capacity(1400),
            packet_buf: Vec::with_capacity(1450),
            ping_buf: Vec::with_capacity(32),
            pong_rx_buf: [0u8; 64],
            start_time: now,
            last_ping_at: now - Duration::from_secs(2),
            window_start: now,
            window_net_bytes: 0,
            window_raw_bytes: 0,
            packets_sent: 0,
            net_kbps_x10: 0,
            raw_kbps_x10: 0,
            comp_pct_x10: 0,
            rtt_us: -1,
        })
    }

    fn send_pcm_chunk(&mut self) -> i32 {
        let ch = self.channels.max(1) as usize;
        if self.pcm_buf.is_empty() || self.pcm_buf.len() % ch != 0 {
            return 0;
        }
        let actual_block = (self.pcm_buf.len() / ch) as u16;
        self.payload_buf.clear();

        match self.codec {
            Codec::Flac => {
                if self
                    .encoder
                    .encode_frame(
                        &self.pcm_buf,
                        self.channels,
                        self.sample_rate,
                        self.frame_num,
                        &mut self.payload_buf,
                    )
                    .is_err()
                {
                    return -1;
                }
                self.frame_num = self.frame_num.wrapping_add(1);
            }
            Codec::Pcm16Le => {
                self.payload_buf.reserve(self.pcm_buf.len() * 2);
                for &s in &self.pcm_buf {
                    self.payload_buf.extend_from_slice(&s.to_le_bytes());
                }
            }
        }

        let hdr = PacketHeader {
            packet_type: PacketType::Audio,
            codec: self.codec,
            channels: self.channels,
            seq: self.seq,
            sample_rate: self.sample_rate,
            block_size: actual_block,
            payload_len: self.payload_buf.len() as u16,
        };
        self.seq = self.seq.wrapping_add(1);

        encode_packet(&hdr, &self.payload_buf, &mut self.packet_buf);
        let sent = match self.socket.send_to(&self.packet_buf, self.target) {
            Ok(n) => n as i32,
            Err(_) => return -2,
        };

        self.packets_sent += 1;
        self.window_net_bytes += sent as u64;
        self.window_raw_bytes += (self.pcm_buf.len() * 2) as u64;

        let now = Instant::now();
        if now.duration_since(self.last_ping_at) >= Duration::from_secs(1) {
            self.last_ping_at = now;
            let ts_us = now.duration_since(self.start_time).as_micros() as u64;
            encode_ping_pong(PacketType::Ping, self.seq, ts_us, &mut self.ping_buf);
            let _ = self.socket.send_to(&self.ping_buf, self.target);
        }
        while let Ok((len, _)) = self.socket.recv_from(&mut self.pong_rx_buf) {
            if let Some(ph) = PacketHeader::decode(&self.pong_rx_buf[..len]) {
                if ph.packet_type == PacketType::Pong {
                    let payload =
                        &self.pong_rx_buf[HEADER_SIZE..HEADER_SIZE + ph.payload_len as usize];
                    if let Some(orig_ts) = decode_ping_pong_timestamp(payload) {
                        let now_us = now.duration_since(self.start_time).as_micros() as u64;
                        if now_us >= orig_ts {
                            self.rtt_us = (now_us - orig_ts) as i64;
                        }
                    }
                }
            }
        }

        let elapsed = now.duration_since(self.window_start).as_secs_f64();
        if elapsed >= 0.5 {
            let net_kbps = (self.window_net_bytes as f64 * 8.0) / (elapsed * 1000.0);
            let raw_kbps = (self.window_raw_bytes as f64 * 8.0) / (elapsed * 1000.0);
            let comp_pct = if raw_kbps > 0.1 {
                ((1.0 - net_kbps / raw_kbps) * 100.0).clamp(0.0, 99.9)
            } else {
                0.0
            };
            self.net_kbps_x10 = (net_kbps * 10.0).round() as i64;
            self.raw_kbps_x10 = (raw_kbps * 10.0).round() as i64;
            self.comp_pct_x10 = (comp_pct * 10.0).round() as i64;
            self.window_start = now;
            self.window_net_bytes = 0;
            self.window_raw_bytes = 0;
        }

        sent
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeStart<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    ip: JString<'local>,
    port: jint,
    use_flac: jboolean,
    sample_rate: jint,
    channels: jint,
    block_size: jint,
) -> jlong {
    let ip_str: String = match env.get_string(&ip) {
        Ok(s) => s.into(),
        Err(_) => return 0,
    };
    let codec = if use_flac == JNI_TRUE {
        Codec::Flac
    } else {
        Codec::Pcm16Le
    };
    match NativeStreamer::new(
        ip_str.trim(),
        port as u16,
        codec,
        sample_rate as u32,
        channels.clamp(1, 2) as u8,
        block_size.clamp(64, 1024) as u16,
    ) {
        Ok(streamer) => Box::into_raw(Box::new(streamer)) as jlong,
        Err(_) => 0,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeSendSamples<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    samples: JShortArray<'local>,
    count: jint,
) -> jint {
    if handle == 0 || count <= 0 {
        return 0;
    }
    let streamer = unsafe { &mut *(handle as *mut NativeStreamer) };
    let n = count as usize;
    streamer.pcm_buf.resize(n, 0);
    if env
        .get_short_array_region(&samples, 0, &mut streamer.pcm_buf)
        .is_err()
    {
        return -3;
    }
    streamer.send_pcm_chunk()
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeGetStats<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jlongArray {
    let vals: [jlong; 5] = if handle == 0 {
        [0, 0, 0, 0, -1]
    } else {
        let s = unsafe { &*(handle as *const NativeStreamer) };
        [
            s.packets_sent as jlong,
            s.net_kbps_x10 as jlong,
            s.raw_kbps_x10 as jlong,
            s.comp_pct_x10 as jlong,
            s.rtt_us as jlong,
        ]
    };

    let Ok(arr) = env.new_long_array(5) else {
        return std::ptr::null_mut();
    };
    let _ = env.set_long_array_region(&arr, 0, &vals);
    arr.into_raw()
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeStop<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    if handle != 0 {
        unsafe {
            drop(Box::from_raw(handle as *mut NativeStreamer));
        }
    }
}

// ===========================================================================
// 2. MULTI-DEVICE LAN DISCOVERY (finds PCs AND Android Receivers)
// ===========================================================================

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeDiscoverAll<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    broadcast_csv: JString<'local>,
    timeout_ms: jint,
) -> jstring {
    let csv: String = env
        .get_string(&broadcast_csv)
        .map(|s| s.into())
        .unwrap_or_default();
    let result = discover_all_lan(&csv, timeout_ms.clamp(250, 4000) as u64);
    match env.new_string(result) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn discover_all_lan(broadcast_csv: &str, timeout_ms: u64) -> String {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return String::new();
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(80)));

    let mut targets: Vec<SocketAddr> =
        vec![SocketAddr::from(([255, 255, 255, 255], DEFAULT_DISCOVERY_PORT))];
    for entry in broadcast_csv.split(',') {
        let trimmed = entry.trim();
        if let Ok(ip) = trimmed.parse::<IpAddr>() {
            let sa = SocketAddr::new(ip, DEFAULT_DISCOVERY_PORT);
            if !targets.contains(&sa) {
                targets.push(sa);
            }
        }
    }

    let send_probes = |s: &UdpSocket| {
        for &t in &targets {
            let _ = s.send_to(DISCOVERY_QUERY, t);
        }
    };

    let start = Instant::now();
    let deadline = Duration::from_millis(timeout_ms);
    let mut resent = false;
    send_probes(&sock);

    let mut found: BTreeMap<(String, u16), String> = BTreeMap::new();
    let mut buf = [0u8; 256];

    while start.elapsed() < deadline {
        if !resent && start.elapsed() >= Duration::from_millis(250) {
            resent = true;
            send_probes(&sock);
        }
        if let Ok((len, src)) = sock.recv_from(&mut buf) {
            if let Some((port, name)) = parse_discovery_reply(&buf[..len]) {
                found.insert((src.ip().to_string(), port), name);
            }
        }
    }

    found
        .into_iter()
        .map(|((ip, port), name)| format!("{ip}|{port}|{name}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ===========================================================================
// 3. RECEIVER (Android receives live FLAC/PCM + Volume/Mute + Ed25519 Control)
// ===========================================================================

#[derive(Default, Clone)]
struct AndroidRxStats {
    active: bool,
    sender: String,
    codec: u8,
    sample_rate: u32,
    channels: u8,
    net_kbps_x10: i64,
    raw_kbps_x10: i64,
    comp_pct_x10: i64,
    buffered_ms_x10: i64,
    packets_rx: u64,
    packets_lost: u64,
}

struct ReceiverAudioControls {
    gain_bits: AtomicU32,
    muted: AtomicBool,
}

impl ReceiverAudioControls {
    fn new() -> Self {
        Self {
            gain_bits: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
        }
    }
    fn set_vol_pct(&self, pct: f32) {
        let g = (pct / 100.0).clamp(0.0, 2.0);
        self.gain_bits.store(g.to_bits(), Ordering::Relaxed);
    }
    fn gain(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Relaxed))
    }
}

struct NativeReceiver {
    stop: Arc<AtomicBool>,
    jitter: Arc<Mutex<AudioJitterBuffer>>,
    stats: Arc<Mutex<AndroidRxStats>>,
    audio_ctrl: Arc<ReceiverAudioControls>,
    out_scratch: Vec<i16>,
    rx_thread: Option<JoinHandle<()>>,
    disc_thread: Option<JoinHandle<()>>,
}

impl NativeReceiver {
    fn start(port: u16, device_name: String, target_latency_ms: f32) -> Result<Self, String> {
        let socket = UdpSocket::bind(("0.0.0.0", port))
            .map_err(|e| format!("UDP bind failed on port {port}: {e}"))?;
        let _ = socket.set_read_timeout(Some(Duration::from_millis(80)));

        let stop = Arc::new(AtomicBool::new(false));
        let jitter = Arc::new(Mutex::new(AudioJitterBuffer::new(
            48000,
            2,
            target_latency_ms,
        )));
        let stats = Arc::new(Mutex::new(AndroidRxStats {
            sample_rate: 48000,
            channels: 2,
            ..Default::default()
        }));
        let audio_ctrl = Arc::new(ReceiverAudioControls::new());

        let rx_stop = stop.clone();
        let rx_jitter = jitter.clone();
        let rx_stats = stats.clone();
        let rx_ac = audio_ctrl.clone();
        let rx_thread = thread::Builder::new()
            .name("flaccast-android-rx".into())
            .spawn(move || {
                run_android_receiver_loop(socket, rx_stop, rx_jitter, rx_stats, rx_ac);
            })
            .map_err(|e| e.to_string())?;

        let disc_stop = stop.clone();
        let disc_thread = thread::Builder::new()
            .name("flaccast-android-disc".into())
            .spawn(move || {
                run_android_discovery_responder(port, device_name, disc_stop);
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            stop,
            jitter,
            stats,
            audio_ctrl,
            out_scratch: Vec::with_capacity(2048),
            rx_thread: Some(rx_thread),
            disc_thread: Some(disc_thread),
        })
    }
}

impl Drop for NativeReceiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.rx_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.disc_thread.take() {
            let _ = h.join();
        }
    }
}

fn build_android_ctrl_state(
    caller_trusted: bool,
    auth_err: &str,
    jitter: &Arc<Mutex<AudioJitterBuffer>>,
    audio_ctrl: &Arc<ReceiverAudioControls>,
) -> String {
    let (peer_pub, peer_fp, peer_name) = {
        let g = auth().store.lock();
        if let Some(ref s) = *g {
            (s.pubkey_hex(), s.fingerprint(), s.device_name.clone())
        } else {
            (String::new(), String::new(), "Android".to_string())
        }
    };
    let auth_s = if caller_trusted { "trusted" } else { "untrusted" };
    let server_ts = now_unix_ms();
    let vol = (audio_ctrl.gain() * 100.0).round() as i32;
    let mute = if audio_ctrl.muted.load(Ordering::Relaxed) {
        1
    } else {
        0
    };
    let (lat, eff_lat, auto_j, buf_ms, underruns, lost) = {
        let jb = jitter.lock();
        (
            jb.target_latency_ms().round() as i32,
            jb.effective_target_ms().round() as i32,
            if jb.auto_jitter() { 1 } else { 0 },
            jb.buffered_ms(),
            jb.underruns,
            jb.packets_lost,
        )
    };
    format!(
        "peer_pub={peer_pub}\npeer_fp={peer_fp}\npeer_name={peer_name}\npeer_kind=android\n\
         auth={auth_s}\nauth_err={auth_err}\nserver_ts={server_ts}\nmode=receive\nrx_running=1\ntx_running=0\n\
         vol={vol}\nmute={mute}\nlatency={lat}\neff_latency={eff_lat}\nauto_jitter={auto_j}\n\
         recording=0\nrec_secs=0.0\nunderruns={underruns}\nlost={lost}\n\
         buf_ms={buf_ms:.1}\ndac_sr=48000\nselected=Android AudioTrack\ndevices=Android AudioTrack"
    )
}

fn run_android_receiver_loop(
    socket: UdpSocket,
    stop: Arc<AtomicBool>,
    jitter: Arc<Mutex<AudioJitterBuffer>>,
    stats: Arc<Mutex<AndroidRxStats>>,
    audio_ctrl: Arc<ReceiverAudioControls>,
) {
    let mut buf = [0u8; MAX_UDP_PACKET_SIZE + 64];
    let mut decoder = FlacFrameDecoder::new();
    let mut decoded_pcm = Vec::<i16>::with_capacity(1024);
    let mut reply_buf = Vec::<u8>::with_capacity(1450);

    let mut last_packet_at: Option<Instant> = None;
    let mut window_start = Instant::now();
    let mut window_net_bytes: u64 = 0;
    let mut window_raw_bytes: u64 = 0;

    while !stop.load(Ordering::Relaxed) {
        match socket.recv_from(&mut buf) {
            Ok((len, src)) => {
                let pkt = &buf[..len];
                let Some(hdr) = PacketHeader::decode(pkt) else {
                    continue;
                };
                let payload = &pkt[HEADER_SIZE..HEADER_SIZE + hdr.payload_len as usize];

                match hdr.packet_type {
                    PacketType::Ping => {
                        if let Some(ts) = decode_ping_pong_timestamp(payload) {
                            encode_ping_pong(PacketType::Pong, hdr.seq, ts, &mut reply_buf);
                            let _ = socket.send_to(&reply_buf, src);
                        }
                        continue;
                    }
                    PacketType::Pong | PacketType::CtrlState => continue,
                    PacketType::CtrlGet => {
                        let mut caller_trusted = false;
                        let mut auth_err = "";
                        if let Ok(raw) = std::str::from_utf8(payload) {
                            let mut g = auth().store.lock();
                            if let Some(s) = g.as_mut() {
                                match s.verify_envelope(raw) {
                                    VerifyOutcome::Authorized { .. } => caller_trusted = true,
                                    VerifyOutcome::Rejected("timestamp out of range") => {
                                        auth_err = "clock_skew";
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let body = build_android_ctrl_state(
                            caller_trusted,
                            auth_err,
                            &jitter,
                            &audio_ctrl,
                        );
                        encode_control(PacketType::CtrlState, hdr.seq, &body, &mut reply_buf);
                        let _ = socket.send_to(&reply_buf, src);
                        continue;
                    }
                    PacketType::CtrlSet => {
                        let mut caller_trusted = false;
                        let mut auth_err = "";
                        if let Ok(raw) = std::str::from_utf8(payload) {
                            let outcome = {
                                let mut g = auth().store.lock();
                                g.as_mut()
                                    .map(|s| s.verify_envelope(raw))
                                    .unwrap_or(VerifyOutcome::Rejected("auth not initialized"))
                            };
                            match outcome {
                                VerifyOutcome::Authorized { body, .. } => {
                                    caller_trusted = true;
                                    for line in body.lines() {
                                        if let Some((k, v)) = line.trim().split_once('=') {
                                            let key = k.trim();
                                            let val = v.trim();
                                            match key {
                                                "rx_vol" | "vol" => {
                                                    if let Ok(pct) = val.parse::<f32>() {
                                                        audio_ctrl.set_vol_pct(pct);
                                                    }
                                                }
                                                "rx_mute" | "mute" => {
                                                    let m = val == "1" || val.eq_ignore_ascii_case("true");
                                                    audio_ctrl.muted.store(m, Ordering::Relaxed);
                                                }
                                                "latency" => {
                                                    if let Ok(ms) = val.parse::<f32>() {
                                                        jitter.lock().set_target_latency_ms(ms);
                                                    }
                                                }
                                                "auto_jitter" => {
                                                    let en = val == "1" || val.eq_ignore_ascii_case("true");
                                                    jitter.lock().set_auto_jitter(en);
                                                }
                                                "reset_stats" => {
                                                    jitter.lock().reset_counters();
                                                }
                                                "mode" | "rx_start" => {
                                                    auth()
                                                        .remote_actions
                                                        .lock()
                                                        .push_back(format!("{key}={val}"));
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                }
                                VerifyOutcome::UntrustedValidPeer {
                                    pubkey_hex,
                                    fingerprint,
                                    peer_name,
                                } => {
                                    record_pending(PendingTrustRequest {
                                        pubkey_hex,
                                        fingerprint,
                                        name: peer_name,
                                        source_ip: src.ip().to_string(),
                                    });
                                }
                                VerifyOutcome::Rejected("timestamp out of range") => {
                                    auth_err = "clock_skew";
                                }
                                VerifyOutcome::Rejected(reason) => {
                                    auth_err = reason;
                                }
                            }
                        }
                        let body = build_android_ctrl_state(
                            caller_trusted,
                            auth_err,
                            &jitter,
                            &audio_ctrl,
                        );
                        encode_control(PacketType::CtrlState, hdr.seq, &body, &mut reply_buf);
                        let _ = socket.send_to(&reply_buf, src);
                        continue;
                    }
                    PacketType::Audio => {}
                }

                last_packet_at = Some(Instant::now());
                decoded_pcm.clear();

                let ok = match hdr.codec {
                    Codec::Flac => decoder.decode_frame(payload, &mut decoded_pcm).is_ok(),
                    Codec::Pcm16Le => {
                        if payload.len() % 2 == 0 {
                            decoded_pcm.reserve(payload.len() / 2);
                            for pair in payload.chunks_exact(2) {
                                decoded_pcm.push(i16::from_le_bytes([pair[0], pair[1]]));
                            }
                            true
                        } else {
                            false
                        }
                    }
                };
                if !ok || decoded_pcm.is_empty() {
                    continue;
                }

                window_net_bytes += len as u64;
                window_raw_bytes += (decoded_pcm.len() * 2) as u64;

                let (buf_ms, rx_cnt, lost_cnt) = {
                    let mut jb = jitter.lock();
                    jb.configure(hdr.sample_rate, hdr.channels as usize);
                    jb.push_packet(hdr.seq, decoded_pcm.clone());
                    (jb.buffered_ms(), jb.packets_received, jb.packets_lost)
                };

                let elapsed = window_start.elapsed().as_secs_f64();
                if elapsed >= 0.25 {
                    let net_kbps = (window_net_bytes as f64 * 8.0) / (elapsed * 1000.0);
                    let raw_kbps = (window_raw_bytes as f64 * 8.0) / (elapsed * 1000.0);
                    let comp_pct = if raw_kbps > 0.1 {
                        ((1.0 - net_kbps / raw_kbps) * 100.0).clamp(0.0, 99.9)
                    } else {
                        0.0
                    };

                    let mut st = stats.lock();
                    st.active = true;
                    st.sender = src.to_string();
                    st.codec = hdr.codec as u8;
                    st.sample_rate = hdr.sample_rate;
                    st.channels = hdr.channels;
                    st.net_kbps_x10 = (net_kbps * 10.0).round() as i64;
                    st.raw_kbps_x10 = (raw_kbps * 10.0).round() as i64;
                    st.comp_pct_x10 = (comp_pct * 10.0).round() as i64;
                    st.buffered_ms_x10 = (buf_ms * 10.0).round() as i64;
                    st.packets_rx = rx_cnt;
                    st.packets_lost = lost_cnt;

                    window_start = Instant::now();
                    window_net_bytes = 0;
                    window_raw_bytes = 0;
                }
            }
            Err(_) => {
                if let Some(t) = last_packet_at {
                    if t.elapsed() > Duration::from_millis(1200) {
                        let mut st = stats.lock();
                        st.active = false;
                        st.net_kbps_x10 = 0;
                        st.buffered_ms_x10 = 0;
                    }
                }
            }
        }
    }
}

fn run_android_discovery_responder(stream_port: u16, device_name: String, stop: Arc<AtomicBool>) {
    let Ok(sock) = UdpSocket::bind(("0.0.0.0", DEFAULT_DISCOVERY_PORT)) else {
        return;
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let reply = format_discovery_reply(&device_name, stream_port);

    let mut buf = [0u8; 128];
    while !stop.load(Ordering::Relaxed) {
        if let Ok((len, src)) = sock.recv_from(&mut buf) {
            if &buf[..len] == DISCOVERY_QUERY {
                let _ = sock.send_to(reply.as_bytes(), src);
            }
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeReceiverStart<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    port: jint,
    device_name: JString<'local>,
    target_latency_ms: jint,
) -> jlong {
    let name: String = env
        .get_string(&device_name)
        .map(|s| s.into())
        .unwrap_or_else(|_| "Android Receiver".to_string());
    match NativeReceiver::start(port as u16, name, target_latency_ms as f32) {
        Ok(rx) => Box::into_raw(Box::new(rx)) as jlong,
        Err(_) => 0,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeReceiverReadAudio<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    out_pcm: JShortArray<'local>,
    stereo_frames: jint,
) -> jint {
    if handle == 0 || stereo_frames <= 0 {
        return 0;
    }
    let rx = unsafe { &mut *(handle as *mut NativeReceiver) };
    let total_samples = (stereo_frames as usize) * 2;
    rx.out_scratch.resize(total_samples, 0);
    {
        let mut jb = rx.jitter.lock();
        jb.pop_output_i16_resampled(&mut rx.out_scratch, 2, 48000);
    }

    // Apply Receive Volume (0..200%) & Mute cleanly in native Rust
    if rx.audio_ctrl.muted.load(Ordering::Relaxed) {
        rx.out_scratch.fill(0);
    } else {
        let gain = rx.audio_ctrl.gain();
        if (gain - 1.0).abs() > 0.002 {
            for s in &mut rx.out_scratch {
                let v = (*s as f32 * gain).clamp(-32768.0, 32767.0);
                *s = v.round() as i16;
            }
        }
    }

    if env
        .set_short_array_region(&out_pcm, 0, &rx.out_scratch)
        .is_err()
    {
        return -1;
    }
    total_samples as jint
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeReceiverSetLatency<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    target_latency_ms: jint,
) {
    if handle != 0 {
        let rx = unsafe { &*(handle as *const NativeReceiver) };
        rx.jitter
            .lock()
            .set_target_latency_ms(target_latency_ms as f32);
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeReceiverSetVolume<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    vol_pct: jint,
) {
    if handle != 0 {
        let rx = unsafe { &*(handle as *const NativeReceiver) };
        rx.audio_ctrl.set_vol_pct(vol_pct as f32);
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeReceiverSetMute<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    muted: jboolean,
) {
    if handle != 0 {
        let rx = unsafe { &*(handle as *const NativeReceiver) };
        rx.audio_ctrl.muted.store(muted == JNI_TRUE, Ordering::Relaxed);
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeReceiverGetControls<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jlongArray {
    let vals: [jlong; 4] = if handle == 0 {
        [100, 0, 25, 1]
    } else {
        let rx = unsafe { &*(handle as *const NativeReceiver) };
        let jb = rx.jitter.lock();
        [
            (rx.audio_ctrl.gain() * 100.0).round() as jlong,
            if rx.audio_ctrl.muted.load(Ordering::Relaxed) { 1 } else { 0 },
            jb.target_latency_ms().round() as jlong,
            if jb.auto_jitter() { 1 } else { 0 },
        ]
    };
    let Ok(arr) = env.new_long_array(4) else {
        return std::ptr::null_mut();
    };
    let _ = env.set_long_array_region(&arr, 0, &vals);
    arr.into_raw()
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeReceiverGetStats<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jlongArray {
    let vals: [jlong; 10] = if handle == 0 {
        [0; 10]
    } else {
        let rx = unsafe { &*(handle as *const NativeReceiver) };
        let st = rx.stats.lock();
        [
            if st.active { 1 } else { 0 },
            st.packets_rx as jlong,
            st.packets_lost as jlong,
            st.net_kbps_x10 as jlong,
            st.raw_kbps_x10 as jlong,
            st.comp_pct_x10 as jlong,
            st.buffered_ms_x10 as jlong,
            st.codec as jlong,
            st.sample_rate as jlong,
            st.channels as jlong,
        ]
    };

    let Ok(arr) = env.new_long_array(10) else {
        return std::ptr::null_mut();
    };
    let _ = env.set_long_array_region(&arr, 0, &vals);
    arr.into_raw()
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeReceiverGetSender<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jstring {
    let sender = if handle == 0 {
        String::new()
    } else {
        let rx = unsafe { &*(handle as *const NativeReceiver) };
        rx.stats.lock().sender.clone()
    };
    match env.new_string(sender) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativeReceiverStop<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    if handle != 0 {
        unsafe {
            drop(Box::from_raw(handle as *mut NativeReceiver));
        }
    }
}

// ===========================================================================
// 4. SIGNED PHONE -> PC / PEER REMOTE CONTROL (Ed25519)
// ===========================================================================

#[no_mangle]
pub extern "system" fn Java_com_flaccast_app_NativeStreamer_nativePcControl<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    ip: JString<'local>,
    port: jint,
    cmd: JString<'local>,
) -> jstring {
    let ip_str: String = env.get_string(&ip).map(|s| s.into()).unwrap_or_default();
    let cmd_str: String = env.get_string(&cmd).map(|s| s.into()).unwrap_or_default();
    let reply = send_signed_control_udp(ip_str.trim(), port as u16, cmd_str.trim()).unwrap_or_default();
    match env.new_string(reply) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn send_signed_control_udp(ip: &str, port: u16, cmd: &str) -> Option<String> {
    let ip_clean = ip.trim();
    let target: SocketAddr = format!("{ip_clean}:{port}").parse().ok()?;
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    // Give WASAPI device-refresh / output-switch / sender-start plenty of time on Windows
    let timeout_ms = if cmd.is_empty() { 1000 } else { 2500 };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
    let ptype = if cmd.is_empty() {
        PacketType::CtrlGet
    } else {
        PacketType::CtrlSet
    };

    for attempt in 0..2 {
        let offset = auth()
            .clock_offsets
            .lock()
            .get(ip_clean)
            .copied()
            .unwrap_or(0);
        let ts_ms = (now_unix_ms() as i64).saturating_add(offset).max(0) as u64;

        let envelope = {
            let g = auth().store.lock();
            if let Some(ref s) = *g {
                s.sign_envelope_at(cmd, ts_ms)
            } else {
                cmd.to_string()
            }
        };

        let mut pkt = Vec::with_capacity(envelope.len() + 32);
        encode_control(ptype, (attempt + 1) as u32, &envelope, &mut pkt);
        sock.send_to(&pkt, target).ok()?;

        let mut rx_buf = [0u8; MAX_UDP_PACKET_SIZE];
        let (len, _) = sock.recv_from(&mut rx_buf).ok()?;
        let hdr = PacketHeader::decode(&rx_buf[..len])?;
        if hdr.packet_type != PacketType::CtrlState {
            return None;
        }
        let payload = &rx_buf[HEADER_SIZE..HEADER_SIZE + hdr.payload_len as usize];
        let reply = std::str::from_utf8(payload).ok()?.to_string();

        let mut server_ts: Option<u64> = None;
        let mut clock_skew = false;
        for line in reply.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "server_ts" => server_ts = v.trim().parse().ok(),
                    "auth_err" if v.trim() == "clock_skew" => clock_skew = true,
                    _ => {}
                }
            }
        }
        if let Some(sts) = server_ts {
            let new_off = (sts as i64).saturating_sub(now_unix_ms() as i64);
            auth()
                .clock_offsets
                .lock()
                .insert(ip_clean.to_string(), new_off);
        }
        if clock_skew && attempt == 0 && server_ts.is_some() {
            continue;
        }
        return Some(reply);
    }
    None
}
