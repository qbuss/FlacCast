//! PC -> Android (or PC -> PC) ultra-low-latency lossless FLAC/PCM audio streamer.
//!
//! Supports:
//! - Windows WASAPI Loopback (captures everything playing on speakers/DAC: YouTube, games, Spotify)
//! - Windows WASAPI Microphone (captures any PC microphone/interface input)
//! - Automatic Hermite cubic resampling to 48 kHz when the PC device runs at 44.1/96/192/384 kHz
//! - LAN auto-discovery of Android receivers (and other FlacCast PCs) on UDP 55101

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Device, SampleFormat, Stream, StreamConfig};
use flaccast_core::flac::FlacFrameEncoder;
use flaccast_core::protocol::{
    decode_ping_pong_timestamp, encode_packet, encode_ping_pong, parse_discovery_reply, Codec,
    PacketHeader, PacketType, DEFAULT_DISCOVERY_PORT, DISCOVERY_QUERY, HEADER_SIZE,
};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureKind {
    /// Windows 10 2004+ / 11 Process Loopback (VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK):
    /// captures ALL PC audio BEFORE Equalizer APO (SFX/MFX/EFX) and BEFORE Windows master volume/mute!
    ProcessLoopbackBypassApo,
    /// Classic WASAPI Endpoint Loopback (captures post-APO output of a specific playback device)
    EndpointLoopback,
    /// Windows WASAPI Input (microphone / audio interface input)
    Microphone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredTarget {
    pub ip: String,
    pub port: u16,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct SenderConfig {
    pub target_ip: String,
    pub target_port: u16,
    pub capture_kind: CaptureKind,
    pub device_name: Option<String>,
    pub codec: Codec,
    pub block_size: u16, // 256 or 192
}

#[derive(Debug, Clone, Default)]
pub struct SenderStats {
    pub running: bool,
    pub target: String,
    pub capture_device: String,
    pub capture_sr: u32,
    pub out_channels: u8,
    pub packets_sent: u64,
    pub net_kbps: f32,
    pub raw_kbps: f32,
    pub comp_pct: f32,
    pub rtt_ms: f32, // < 0 if no pong yet
}

pub struct SenderShared {
    pub gain_bits: AtomicU32,
    pub peak_l_bits: AtomicU32,
    pub peak_r_bits: AtomicU32,
    pub stats: Mutex<SenderStats>,
}

impl SenderShared {
    pub fn new() -> Self {
        Self {
            gain_bits: AtomicU32::new(1.0f32.to_bits()),
            peak_l_bits: AtomicU32::new(0.0f32.to_bits()),
            peak_r_bits: AtomicU32::new(0.0f32.to_bits()),
            stats: Mutex::new(SenderStats::default()),
        }
    }

    pub fn set_gain(&self, gain: f32) {
        self.gain_bits
            .store(gain.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }

    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Relaxed))
    }

    pub fn peaks(&self) -> (f32, f32) {
        (
            f32::from_bits(self.peak_l_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.peak_r_bits.load(Ordering::Relaxed)),
        )
    }
}

enum CaptureBackend {
    Cpal(#[allow(dead_code)] Stream),
    ProcessLoopback(Option<JoinHandle<()>>),
}

pub struct SenderHandle {
    backend: CaptureBackend,
    stop: Arc<AtomicBool>,
    tx_thread: Option<JoinHandle<()>>,
    pub shared: Arc<SenderShared>,
}

impl Drop for SenderHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let CaptureBackend::ProcessLoopback(ref mut h) = self.backend {
            if let Some(handle) = h.take() {
                let _ = handle.join();
            }
        }
        if let Some(h) = self.tx_thread.take() {
            let _ = h.join();
        }
        self.shared.stats.lock().running = false;
    }
}

pub fn list_mic_devices() -> Vec<String> {
    let host = cpal::default_host();
    let default_name = host.default_input_device().and_then(|d| d.name().ok());
    let mut names = Vec::new();
    if let Ok(devs) = host.input_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    if let Some(def) = default_name {
        if let Some(pos) = names.iter().position(|n| n == &def) {
            let item = names.remove(pos);
            names.insert(0, item);
        }
    }
    names
}

/// Broadcast UDP discovery on port 55101 across all local IPv4 subnets to find Android receivers & PCs.
pub fn discover_lan_receivers(timeout_ms: u64, local_ips: &[String]) -> Vec<DiscoveredTarget> {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return Vec::new();
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(70)));

    let mut targets: Vec<SocketAddr> =
        vec![SocketAddr::from(([255, 255, 255, 255], DEFAULT_DISCOVERY_PORT))];
    for ip_str in local_ips {
        if let Ok(v4) = ip_str.parse::<Ipv4Addr>() {
            let oct = v4.octets();
            let bcast = Ipv4Addr::new(oct[0], oct[1], oct[2], 255);
            let sa = SocketAddr::new(IpAddr::V4(bcast), DEFAULT_DISCOVERY_PORT);
            if !targets.contains(&sa) {
                targets.push(sa);
            }
        }
    }

    let send_all = |s: &UdpSocket| {
        for &t in &targets {
            let _ = s.send_to(DISCOVERY_QUERY, t);
        }
    };

    let start = Instant::now();
    let deadline = Duration::from_millis(timeout_ms.clamp(250, 3000));
    let mut resent = false;
    send_all(&sock);

    let mut found: BTreeMap<(String, u16), String> = BTreeMap::new();
    let mut buf = [0u8; 256];
    while start.elapsed() < deadline {
        if !resent && start.elapsed() >= Duration::from_millis(220) {
            resent = true;
            send_all(&sock);
        }
        if let Ok((len, src)) = sock.recv_from(&mut buf) {
            let ip_s = src.ip().to_string();
            // Skip replies from this same PC
            if local_ips.iter().any(|l| l == &ip_s) {
                continue;
            }
            if let Some((port, name)) = parse_discovery_reply(&buf[..len]) {
                found.insert((ip_s, port), name);
            }
        }
    }

    found
        .into_iter()
        .map(|((ip, port), name)| DiscoveredTarget { ip, port, name })
        .collect()
}

fn find_capture_device(kind: CaptureKind, name: Option<&str>) -> Result<Device, String> {
    let host = cpal::default_host();
    match kind {
        CaptureKind::EndpointLoopback | CaptureKind::ProcessLoopbackBypassApo => {
            if let Some(wanted) = name {
                if let Ok(devs) = host.output_devices() {
                    for d in devs {
                        if d.name().ok().as_deref() == Some(wanted) {
                            return Ok(d);
                        }
                    }
                }
            }
            host.default_output_device()
                .ok_or_else(|| "Nie znaleziono urządzenia wyjściowego do przechwytywania Loopback".into())
        }
        CaptureKind::Microphone => {
            if let Some(wanted) = name {
                if let Ok(devs) = host.input_devices() {
                    for d in devs {
                        if d.name().ok().as_deref() == Some(wanted) {
                            return Ok(d);
                        }
                    }
                }
            }
            host.default_input_device()
                .ok_or_else(|| "Nie znaleziono mikrofonu / wejścia audio".into())
        }
    }
}

/// Start Windows Process Loopback capture (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`),
/// excluding our own PID so it captures ALL PC apps BEFORE Equalizer APO and master volume/mute!
fn start_process_loopback_capture(
    tx_chan: SyncSender<Vec<[f32; 2]>>,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, String> {
    let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let thread_stop = stop.clone();

    let handle = thread::Builder::new()
        .name("flaccast-proc-loopback".into())
        .spawn(move || {
            if let Err(e) = wasapi::initialize_mta().ok() {
                let _ = init_tx.send(Err(format!("COM MTA init failed: {e:?}")));
                return;
            }

            let desired_format =
                wasapi::WaveFormat::new(32, 32, &wasapi::SampleType::Float, 48000, 2, None);

            // `include_tree = false` => PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
            // Excluding our own PID captures ALL audio across Windows, bypassing Equalizer APO!
            let mut audio_client = match wasapi::AudioClient::new_application_loopback_client(
                std::process::id(),
                false,
            ) {
                Ok(c) => c,
                Err(e) => {
                    let _ = init_tx.send(Err(format!(
                        "Windows Process Loopback nie zadziałał (wymagany Windows 10 2004+ / 11): {e}"
                    )));
                    return;
                }
            };

            let mode = wasapi::StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: 100_000, // 10 ms
            };
            if let Err(e) =
                audio_client.initialize_client(&desired_format, &wasapi::Direction::Capture, &mode)
            {
                let _ = init_tx.send(Err(format!("Błąd inicjalizacji Process Loopback: {e}")));
                return;
            }

            let h_event = match audio_client.set_get_eventhandle() {
                Ok(h) => h,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("Błąd event handle WASAPI: {e}")));
                    return;
                }
            };

            let capture_client = match audio_client.get_audiocaptureclient() {
                Ok(c) => c,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("Błąd IAudioCaptureClient: {e}")));
                    return;
                }
            };

            if let Err(e) = audio_client.start_stream() {
                let _ = init_tx.send(Err(format!("Błąd start_stream Process Loopback: {e}")));
                return;
            }

            let _ = init_tx.send(Ok(()));

            // 48 kHz * 2 ch * 4 bytes = 8 bytes/frame. 4096 frames = 32 KB scratch buffer.
            let mut raw = vec![0u8; 4096 * 8];
            while !thread_stop.load(Ordering::Relaxed) {
                let _ = h_event.wait_for_event(40);
                if thread_stop.load(Ordering::Relaxed) {
                    break;
                }
                loop {
                    match capture_client.read_from_device(&mut raw) {
                        Ok((0, _)) => break,
                        Ok((frames, flags)) => {
                            let n = frames as usize;
                            let mut stereo = Vec::with_capacity(n);
                            if flags.silent {
                                stereo.resize(n, [0.0f32, 0.0f32]);
                            } else {
                                let bytes = &raw[..n * 8];
                                for chunk in bytes.chunks_exact(8) {
                                    let l = f32::from_le_bytes([
                                        chunk[0], chunk[1], chunk[2], chunk[3],
                                    ]);
                                    let r = f32::from_le_bytes([
                                        chunk[4], chunk[5], chunk[6], chunk[7],
                                    ]);
                                    stereo.push([l, r]);
                                }
                            }
                            let _ = tx_chan.try_send(stereo);
                        }
                        Err(_) => break,
                    }
                }
            }

            let _ = audio_client.stop_stream();
        })
        .map_err(|e| e.to_string())?;

    match init_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => Ok(handle),
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(e)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            let _ = handle.join();
            Err("Przekroczono czas inicjalizacji Windows Process Loopback".into())
        }
    }
}

impl SenderHandle {
    pub fn start(cfg: SenderConfig, shared: Arc<SenderShared>) -> Result<Self, String> {
        let target_addr: SocketAddr = format!("{}:{}", cfg.target_ip.trim(), cfg.target_port)
            .parse()
            .map_err(|e| format!("Nieprawidłowy adres docelowy {}:{}: {e}", cfg.target_ip, cfg.target_port))?;

        let socket = UdpSocket::bind("0.0.0.0:0")
            .map_err(|e| format!("Nie udało się utworzyć gniazda UDP: {e}"))?;
        let _ = socket.set_nonblocking(true);

        let stop = Arc::new(AtomicBool::new(false));
        let (tx_chan, rx_chan) = mpsc::sync_channel::<Vec<[f32; 2]>>(32);

        let (backend, dev_name, cap_sr, out_channels) = match cfg.capture_kind {
            CaptureKind::ProcessLoopbackBypassApo => {
                let cap_thread = start_process_loopback_capture(tx_chan, stop.clone())?;
                (
                    CaptureBackend::ProcessLoopback(Some(cap_thread)),
                    "Windows Process Loopback (BEZ Equalizer APO)".to_string(),
                    48000u32,
                    2u8,
                )
            }
            CaptureKind::EndpointLoopback | CaptureKind::Microphone => {
                let device = find_capture_device(cfg.capture_kind, cfg.device_name.as_deref())?;
                let dev_name = device.name().unwrap_or_else(|_| "Audio".to_string());

                let supported_cfg = match cfg.capture_kind {
                    CaptureKind::EndpointLoopback | CaptureKind::ProcessLoopbackBypassApo => device
                        .default_output_config()
                        .map_err(|e| format!("Błąd odczytu formatu Loopback: {e}"))?,
                    CaptureKind::Microphone => device
                        .default_input_config()
                        .map_err(|e| format!("Błąd odczytu formatu mikrofonu: {e}"))?,
                };

                let sample_format = supported_cfg.sample_format();
                let cap_channels = supported_cfg.channels() as usize;
                let cap_sr = supported_cfg.sample_rate().0;
                let out_channels: u8 = match cfg.capture_kind {
                    CaptureKind::EndpointLoopback | CaptureKind::ProcessLoopbackBypassApo => 2,
                    CaptureKind::Microphone => {
                        if cap_channels >= 2 {
                            2
                        } else {
                            1
                        }
                    }
                };

                let stream_cfg = StreamConfig {
                    channels: supported_cfg.channels(),
                    sample_rate: supported_cfg.sample_rate(),
                    buffer_size: BufferSize::Default,
                };

                let stream = build_capture_stream(
                    &device,
                    sample_format,
                    &stream_cfg,
                    cap_channels,
                    tx_chan,
                )?;
                stream
                    .play()
                    .map_err(|e| format!("Nie udało się uruchomić przechwytywania audio: {e}"))?;
                (CaptureBackend::Cpal(stream), dev_name, cap_sr, out_channels)
            }
        };

        {
            let mut st = shared.stats.lock();
            *st = SenderStats {
                running: true,
                target: target_addr.to_string(),
                capture_device: dev_name,
                capture_sr: cap_sr,
                out_channels,
                packets_sent: 0,
                net_kbps: 0.0,
                raw_kbps: 0.0,
                comp_pct: 0.0,
                rtt_ms: -1.0,
            };
        }

        let tx_stop = stop.clone();
        let tx_shared = shared.clone();
        let codec = cfg.codec;
        let block_size = cfg.block_size.clamp(128, 512);
        let tx_thread = thread::Builder::new()
            .name("flaccast-pc-tx".into())
            .spawn(move || {
                run_sender_loop(
                    socket,
                    target_addr,
                    cap_sr,
                    out_channels,
                    codec,
                    block_size,
                    rx_chan,
                    tx_stop,
                    tx_shared,
                );
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            backend,
            stop,
            tx_thread: Some(tx_thread),
            shared,
        })
    }
}

fn push_interleaved_f32_to_stereo(data: &[f32], channels: usize, tx: &SyncSender<Vec<[f32; 2]>>) {
    if channels == 0 || data.is_empty() {
        return;
    }
    let frames = data.len() / channels;
    let mut out = Vec::with_capacity(frames);
    if channels == 1 {
        for &s in data {
            out.push([s, s]);
        }
    } else {
        for chunk in data.chunks_exact(channels) {
            out.push([chunk[0], chunk[1]]);
        }
    }
    let _ = tx.try_send(out);
}

fn build_capture_stream(
    device: &Device,
    format: SampleFormat,
    config: &StreamConfig,
    channels: usize,
    tx: SyncSender<Vec<[f32; 2]>>,
) -> Result<Stream, String> {
    let err_fn = |err| eprintln!("WASAPI capture error: {err}");
    match format {
        SampleFormat::F32 => device
            .build_input_stream(
                config,
                move |data: &[f32], _| push_interleaved_f32_to_stereo(data, channels, &tx),
                err_fn,
                None,
            )
            .map_err(|e| format!("Błąd otwarcia strumienia capture (F32): {e}")),
        SampleFormat::I16 => device
            .build_input_stream(
                config,
                move |data: &[i16], _| {
                    let frames = data.len() / channels.max(1);
                    let mut out = Vec::with_capacity(frames);
                    if channels == 1 {
                        for &s in data {
                            let v = s as f32 * (1.0 / 32768.0);
                            out.push([v, v]);
                        }
                    } else {
                        for chunk in data.chunks_exact(channels) {
                            out.push([
                                chunk[0] as f32 * (1.0 / 32768.0),
                                chunk[1] as f32 * (1.0 / 32768.0),
                            ]);
                        }
                    }
                    let _ = tx.try_send(out);
                },
                err_fn,
                None,
            )
            .map_err(|e| format!("Błąd otwarcia strumienia capture (I16): {e}")),
        SampleFormat::U16 => device
            .build_input_stream(
                config,
                move |data: &[u16], _| {
                    let frames = data.len() / channels.max(1);
                    let mut out = Vec::with_capacity(frames);
                    if channels == 1 {
                        for &s in data {
                            let v = (s as f32 / 32768.0) - 1.0;
                            out.push([v, v]);
                        }
                    } else {
                        for chunk in data.chunks_exact(channels) {
                            out.push([
                                (chunk[0] as f32 / 32768.0) - 1.0,
                                (chunk[1] as f32 / 32768.0) - 1.0,
                            ]);
                        }
                    }
                    let _ = tx.try_send(out);
                },
                err_fn,
                None,
            )
            .map_err(|e| format!("Błąd otwarcia strumienia capture (U16): {e}")),
        other => Err(format!("Nieobsługiwany format próbek capture: {other:?}")),
    }
}

#[inline]
fn hermite4(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

#[allow(clippy::too_many_arguments)]
fn run_sender_loop(
    socket: UdpSocket,
    target: SocketAddr,
    capture_sr: u32,
    out_channels: u8,
    codec: Codec,
    block_size: u16,
    rx_chan: Receiver<Vec<[f32; 2]>>,
    stop: Arc<AtomicBool>,
    shared: Arc<SenderShared>,
) {
    const STREAM_SR: u32 = 48000;
    let need_resample = capture_sr != STREAM_SR;
    let ratio = capture_sr as f64 / STREAM_SR as f64;

    let mut hist = [[0.0f32; 2]; 4];
    let mut frac = 0.0f64;

    let mut encoder = FlacFrameEncoder::new();
    let chunk_samples = block_size as usize * out_channels as usize;
    let mut pcm_accum: Vec<i16> = Vec::with_capacity(chunk_samples * 4);
    let mut payload_buf: Vec<u8> = Vec::with_capacity(1400);
    let mut packet_buf: Vec<u8> = Vec::with_capacity(1450);
    let mut ping_buf: Vec<u8> = Vec::with_capacity(32);
    let mut pong_rx = [0u8; 64];

    let mut seq: u32 = 0;
    let mut frame_num: u32 = 0;
    let start_time = Instant::now();
    let mut last_ping = start_time - Duration::from_secs(2);
    let mut window_start = start_time;
    let mut window_net_bytes: u64 = 0;
    let mut window_raw_bytes: u64 = 0;
    let mut packets_sent: u64 = 0;
    let mut rtt_ms: f32 = -1.0;

    while !stop.load(Ordering::Relaxed) {
        let frames = match rx_chan.recv_timeout(Duration::from_millis(50)) {
            Ok(f) => f,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Decay VU meter smoothly when PC is silent (WASAPI loopback pauses on silence)
                let pl = f32::from_bits(shared.peak_l_bits.load(Ordering::Relaxed)) * 0.80;
                let pr = f32::from_bits(shared.peak_r_bits.load(Ordering::Relaxed)) * 0.80;
                shared.peak_l_bits.store(pl.to_bits(), Ordering::Relaxed);
                shared.peak_r_bits.store(pr.to_bits(), Ordering::Relaxed);
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let gain = shared.gain();
        let mut max_l = 0.0f32;
        let mut max_r = 0.0f32;

        // Convert incoming capture frames -> 48 kHz stereo/mono i16 samples
        if !need_resample {
            for [l, r] in frames {
                let lg = (l * gain).clamp(-1.0, 1.0);
                let rg = (r * gain).clamp(-1.0, 1.0);
                max_l = max_l.max(lg.abs());
                max_r = max_r.max(rg.abs());
                if out_channels == 2 {
                    pcm_accum.push((lg * 32767.0).round() as i16);
                    pcm_accum.push((rg * 32767.0).round() as i16);
                } else {
                    let m = (lg + rg) * 0.5;
                    pcm_accum.push((m * 32767.0).round() as i16);
                }
            }
        } else {
            for sample in frames {
                hist[0] = hist[1];
                hist[1] = hist[2];
                hist[2] = hist[3];
                hist[3] = sample;
                while frac < 1.0 {
                    let t = frac as f32;
                    let l = hermite4(hist[0][0], hist[1][0], hist[2][0], hist[3][0], t);
                    let r = hermite4(hist[0][1], hist[1][1], hist[2][1], hist[3][1], t);
                    let lg = (l * gain).clamp(-1.0, 1.0);
                    let rg = (r * gain).clamp(-1.0, 1.0);
                    max_l = max_l.max(lg.abs());
                    max_r = max_r.max(rg.abs());
                    if out_channels == 2 {
                        pcm_accum.push((lg * 32767.0).round() as i16);
                        pcm_accum.push((rg * 32767.0).round() as i16);
                    } else {
                        let m = (lg + rg) * 0.5;
                        pcm_accum.push((m * 32767.0).round() as i16);
                    }
                    frac += ratio;
                }
                frac -= 1.0;
            }
        }

        // Update VU peaks
        let prev_l = f32::from_bits(shared.peak_l_bits.load(Ordering::Relaxed));
        let prev_r = f32::from_bits(shared.peak_r_bits.load(Ordering::Relaxed));
        shared
            .peak_l_bits
            .store(max_l.max(prev_l * 0.85).to_bits(), Ordering::Relaxed);
        shared
            .peak_r_bits
            .store(max_r.max(prev_r * 0.85).to_bits(), Ordering::Relaxed);

        // Emit complete `block_size` packets immediately
        let mut consumed = 0usize;
        while pcm_accum.len() - consumed >= chunk_samples {
            let chunk = &pcm_accum[consumed..consumed + chunk_samples];
            consumed += chunk_samples;

            payload_buf.clear();
            match codec {
                Codec::Flac => {
                    if encoder
                        .encode_frame(chunk, out_channels, STREAM_SR, frame_num, &mut payload_buf)
                        .is_err()
                    {
                        continue;
                    }
                    frame_num = frame_num.wrapping_add(1);
                }
                Codec::Pcm16Le => {
                    payload_buf.reserve(chunk.len() * 2);
                    for &s in chunk {
                        payload_buf.extend_from_slice(&s.to_le_bytes());
                    }
                }
            }

            let hdr = PacketHeader {
                packet_type: PacketType::Audio,
                codec,
                channels: out_channels,
                seq,
                sample_rate: STREAM_SR,
                block_size,
                payload_len: payload_buf.len() as u16,
            };
            seq = seq.wrapping_add(1);
            encode_packet(&hdr, &payload_buf, &mut packet_buf);

            if let Ok(sent) = socket.send_to(&packet_buf, target) {
                packets_sent += 1;
                window_net_bytes += sent as u64;
                window_raw_bytes += (chunk.len() * 2) as u64;
            }
        }
        if consumed > 0 {
            pcm_accum.drain(..consumed);
        }

        // Periodic 1 Hz Ping/Pong RTT measurement
        let now = Instant::now();
        if now.duration_since(last_ping) >= Duration::from_secs(1) {
            last_ping = now;
            let ts_us = now.duration_since(start_time).as_micros() as u64;
            encode_ping_pong(PacketType::Ping, seq, ts_us, &mut ping_buf);
            let _ = socket.send_to(&ping_buf, target);
        }
        while let Ok((len, _)) = socket.recv_from(&mut pong_rx) {
            if let Some(ph) = PacketHeader::decode(&pong_rx[..len]) {
                if ph.packet_type == PacketType::Pong {
                    let payload = &pong_rx[HEADER_SIZE..HEADER_SIZE + ph.payload_len as usize];
                    if let Some(orig_ts) = decode_ping_pong_timestamp(payload) {
                        let now_us = now.duration_since(start_time).as_micros() as u64;
                        if now_us >= orig_ts {
                            rtt_ms = (now_us - orig_ts) as f32 / 1000.0;
                        }
                    }
                }
            }
        }

        let elapsed = now.duration_since(window_start).as_secs_f32();
        if elapsed >= 0.4 {
            let net_kbps = (window_net_bytes as f32 * 8.0) / (elapsed * 1000.0);
            let raw_kbps = (window_raw_bytes as f32 * 8.0) / (elapsed * 1000.0);
            let comp_pct = if raw_kbps > 0.1 {
                ((1.0 - net_kbps / raw_kbps) * 100.0).clamp(0.0, 99.9)
            } else {
                0.0
            };

            let mut st = shared.stats.lock();
            st.packets_sent = packets_sent;
            st.net_kbps = net_kbps;
            st.raw_kbps = raw_kbps;
            st.comp_pct = comp_pct;
            st.rtt_ms = rtt_ms;

            window_start = now;
            window_net_bytes = 0;
            window_raw_bytes = 0;
        }
    }
}
