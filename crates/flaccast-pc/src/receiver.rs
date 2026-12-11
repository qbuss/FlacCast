//! UDP audio receiver, LAN auto-discovery responder, `.flac` recorder, AND
//! Ed25519-authenticated background Remote Control engine (works even when PC window is minimized!).

use crate::audio_out::{list_output_devices, AudioOutput, OutputState};
use crate::sender::{CaptureKind, SenderConfig, SenderHandle, SenderShared};
use chrono::Local;
use flaccast_core::auth::{now_unix_ms, DeviceTrustStore, PendingTrustRequest, VerifyOutcome};
use flaccast_core::flac::{FlacFileWriter, FlacFrameDecoder};
use flaccast_core::protocol::{
    decode_ping_pong_timestamp, encode_control, encode_ping_pong, format_discovery_reply, Codec,
    PacketHeader, PacketType, DEFAULT_DISCOVERY_PORT, DEFAULT_STREAM_PORT, DISCOVERY_QUERY,
    HEADER_SIZE, MAX_UDP_PACKET_SIZE,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcMode {
    Receive,
    Send,
}

#[derive(Debug, Clone)]
pub struct StreamStats {
    pub active: bool,
    pub sender: Option<SocketAddr>,
    pub codec: Option<Codec>,
    pub sample_rate: u32,
    pub channels: u8,
    pub block_size: u16,
    pub net_kbps: f32,
    pub raw_kbps: f32,
    pub compression_ratio_pct: f32,
    pub buffered_ms: f32,
    pub effective_target_ms: f32,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub underruns: u64,
    pub decode_errors: u64,
    pub recording_path: Option<PathBuf>,
    pub recorded_seconds: f32,
}

impl Default for StreamStats {
    fn default() -> Self {
        Self {
            active: false,
            sender: None,
            codec: None,
            sample_rate: 48000,
            channels: 2,
            block_size: 256,
            net_kbps: 0.0,
            raw_kbps: 0.0,
            compression_ratio_pct: 0.0,
            buffered_ms: 0.0,
            effective_target_ms: 25.0,
            packets_received: 0,
            packets_lost: 0,
            underruns: 0,
            decode_errors: 0,
            recording_path: None,
            recorded_seconds: 0.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TxConfigState {
    pub target_ip: String,
    pub target_port: u16,
    pub capture_kind: CaptureKind,
    pub loopback_device: String,
    pub mic_device: String,
    pub use_flac: bool,
    pub block_size: u16,
}

enum AudioMgrCmd {
    SwitchOutput {
        device_name: Option<String>,
        reply: mpsc::SyncSender<Result<(String, u32), String>>,
    },
    StartSend {
        cfg: SenderConfig,
        reply: mpsc::SyncSender<Result<String, String>>,
    },
    StopSend,
}

/// Shared background controller executed directly by the UDP thread (even when PC GUI is minimized!)
/// and observed/edited live by the PC GUI.
pub struct PcControlBridge {
    pub trust: Mutex<DeviceTrustStore>,
    pub pending_requests: Mutex<Vec<PendingTrustRequest>>,
    pub mode: Mutex<PcMode>,

    // Receive audio output state
    pub out_state: Arc<OutputState>,
    pub devices: Mutex<Vec<String>>,
    pub selected_device: Mutex<String>,

    // Send (PC -> Phone) state
    pub tx_cfg: Mutex<TxConfigState>,
    pub tx_shared: Arc<SenderShared>,
    tx_active: AtomicBool,

    // Dedicated Send-safe channel to the background thread owning non-Send `cpal::Stream`s
    audio_cmd_tx: Mutex<mpsc::Sender<AudioMgrCmd>>,
    peer_clock_offsets: Mutex<HashMap<String, i64>>,

    pub last_remote_notice: Mutex<Option<String>>,
}

impl PcControlBridge {
    pub fn new(
        trust: DeviceTrustStore,
        out_state: Arc<OutputState>,
        initial_device: Option<String>,
        devices: Vec<String>,
        tx_cfg: TxConfigState,
        tx_shared: Arc<SenderShared>,
    ) -> (Self, Result<String, String>) {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioMgrCmd>();
        let mgr_out_state = out_state.clone();
        let mgr_tx_shared = tx_shared.clone();

        // Spawn dedicated background thread owning cpal Output + Capture streams (100% safe & Send!)
        let _ = thread::Builder::new()
            .name("flaccast-audio-mgr".into())
            .spawn(move || {
                let mut current_out: Option<AudioOutput> = None;
                let mut current_tx: Option<SenderHandle> = None;

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        AudioMgrCmd::SwitchOutput { device_name, reply } => {
                            drop(current_out.take());
                            match AudioOutput::open(device_name.as_deref(), mgr_out_state.clone()) {
                                Ok(a) => {
                                    let info = (a.device_name.clone(), a.device_sample_rate);
                                    current_out = Some(a);
                                    let _ = reply.send(Ok(info));
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                        AudioMgrCmd::StartSend { cfg, reply } => {
                            drop(current_tx.take());
                            match SenderHandle::start(cfg.clone(), mgr_tx_shared.clone()) {
                                Ok(h) => {
                                    current_tx = Some(h);
                                    let _ = reply.send(Ok(format!(
                                        "Streaming PC -> {}:{}",
                                        cfg.target_ip, cfg.target_port
                                    )));
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                        AudioMgrCmd::StopSend => {
                            drop(current_tx.take());
                        }
                    }
                }
                drop(current_out.take());
                drop(current_tx.take());
            });

        let bridge = Self {
            trust: Mutex::new(trust),
            pending_requests: Mutex::new(Vec::new()),
            mode: Mutex::new(PcMode::Receive),
            out_state,
            devices: Mutex::new(devices),
            selected_device: Mutex::new(initial_device.clone().unwrap_or_default()),
            tx_cfg: Mutex::new(tx_cfg),
            tx_shared,
            tx_active: AtomicBool::new(false),
            audio_cmd_tx: Mutex::new(cmd_tx),
            peer_clock_offsets: Mutex::new(HashMap::new()),
            last_remote_notice: Mutex::new(None),
        };

        let init_res = bridge.switch_output_device_opt(initial_device);
        (bridge, init_res)
    }

    pub fn switch_output_device(&self, name: &str) -> Result<String, String> {
        self.switch_output_device_opt(Some(name.to_string()))
    }

    fn switch_output_device_opt(&self, name: Option<String>) -> Result<String, String> {
        let (rep_tx, rep_rx) = mpsc::sync_channel(1);
        self.audio_cmd_tx
            .lock()
            .send(AudioMgrCmd::SwitchOutput {
                device_name: name,
                reply: rep_tx,
            })
            .map_err(|_| "Audio manager thread disconnected".to_string())?;
        let (actual, sr) = rep_rx
            .recv_timeout(Duration::from_secs(4))
            .map_err(|_| "Timed out opening audio device".to_string())??;
        *self.selected_device.lock() = actual.clone();
        Ok(format!("Audio output: {actual} ({sr} Hz)"))
    }

    pub fn start_sending(&self) -> Result<String, String> {
        let cfg = self.tx_cfg.lock().clone();
        if cfg.target_ip.trim().is_empty() {
            return Err("No target receiver IP configured".into());
        }
        let dev_name = match cfg.capture_kind {
            CaptureKind::ProcessLoopbackBypassApo => None,
            CaptureKind::EndpointLoopback => {
                if cfg.loopback_device.is_empty() {
                    None
                } else {
                    Some(cfg.loopback_device)
                }
            }
            CaptureKind::Microphone => {
                if cfg.mic_device.is_empty() {
                    None
                } else {
                    Some(cfg.mic_device)
                }
            }
        };
        let sc = SenderConfig {
            target_ip: cfg.target_ip.clone(),
            target_port: cfg.target_port,
            capture_kind: cfg.capture_kind,
            device_name: dev_name,
            codec: if cfg.use_flac {
                Codec::Flac
            } else {
                Codec::Pcm16Le
            },
            block_size: cfg.block_size,
        };
        let (rep_tx, rep_rx) = mpsc::sync_channel(1);
        self.audio_cmd_tx
            .lock()
            .send(AudioMgrCmd::StartSend {
                cfg: sc,
                reply: rep_tx,
            })
            .map_err(|_| "Audio manager thread disconnected".to_string())?;
        let msg = rep_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Timed out starting PC sender".to_string())??;
        self.tx_active.store(true, Ordering::Relaxed);
        *self.mode.lock() = PcMode::Send;
        Ok(msg)
    }

    pub fn stop_sending(&self) {
        let _ = self.audio_cmd_tx.lock().send(AudioMgrCmd::StopSend);
        self.tx_active.store(false, Ordering::Relaxed);
    }

    pub fn is_sending(&self) -> bool {
        self.tx_active.load(Ordering::Relaxed)
    }

    pub fn record_pending_request(&self, req: PendingTrustRequest) {
        let mut list = self.pending_requests.lock();
        if let Some(existing) = list.iter_mut().find(|r| r.pubkey_hex == req.pubkey_hex) {
            existing.name = req.name;
            existing.source_ip = req.source_ip;
        } else {
            list.push(req);
        }
    }

    /// Send a signed Ed25519 control command (`CtrlGet` if `cmd` empty, else `CtrlSet`) to a remote peer.
    /// Automatically syncs peer clock offset if PC and phone wall clocks differ by > 2 minutes.
    pub fn send_signed_control(&self, ip: &str, port: u16, cmd: &str) -> Option<String> {
        let ip_clean = ip.trim();
        let target: SocketAddr = format!("{ip_clean}:{port}").parse().ok()?;
        let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
        let timeout_ms = if cmd.is_empty() { 1000 } else { 2500 };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
        let ptype = if cmd.is_empty() {
            PacketType::CtrlGet
        } else {
            PacketType::CtrlSet
        };

        for attempt in 0..2 {
            let offset = self
                .peer_clock_offsets
                .lock()
                .get(ip_clean)
                .copied()
                .unwrap_or(0);
            let ts_ms = (now_unix_ms() as i64).saturating_add(offset).max(0) as u64;
            let envelope = self.trust.lock().sign_envelope_at(cmd, ts_ms);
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
                self.peer_clock_offsets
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
}

struct RecorderState {
    writer: FlacFileWriter,
    path: PathBuf,
    sample_rate: u32,
    channels: u8,
    samples_written: u64,
}

pub struct ReceiverHandle {
    stop: Arc<AtomicBool>,
    pub stats: Arc<Mutex<StreamStats>>,
    recorder: Arc<Mutex<Option<RecorderState>>>,
    _rx_thread: JoinHandle<()>,
    _disc_thread: JoinHandle<()>,
}

impl ReceiverHandle {
    pub fn start(port: u16, ctrl_bridge: Arc<PcControlBridge>) -> Result<Self, String> {
        let socket = UdpSocket::bind(("0.0.0.0", port))
            .map_err(|e| format!("Failed to bind UDP port {port}: {e}"))?;
        socket
            .set_read_timeout(Some(Duration::from_millis(80)))
            .map_err(|e| e.to_string())?;

        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(StreamStats::default()));
        let recorder: Arc<Mutex<Option<RecorderState>>> = Arc::new(Mutex::new(None));

        let rx_stop = stop.clone();
        let rx_stats = stats.clone();
        let rx_rec = recorder.clone();
        let rx_ctrl = ctrl_bridge;
        let rx_thread = thread::Builder::new()
            .name("flaccast-udp-rx".into())
            .spawn(move || {
                run_receiver_loop(socket, rx_stop, rx_stats, rx_rec, rx_ctrl);
            })
            .map_err(|e| e.to_string())?;

        let disc_stop = stop.clone();
        let disc_thread = thread::Builder::new()
            .name("flaccast-discovery".into())
            .spawn(move || {
                run_discovery_responder(port, disc_stop);
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            stop,
            stats,
            recorder,
            _rx_thread: rx_thread,
            _disc_thread: disc_thread,
        })
    }

    pub fn start_recording(&self, custom_path: Option<PathBuf>) -> Result<PathBuf, String> {
        start_recording_shared(&self.stats, &self.recorder, custom_path)
    }

    pub fn stop_recording(&self) -> Result<Option<(PathBuf, u64)>, String> {
        stop_recording_shared(&self.stats, &self.recorder)
    }

    pub fn is_recording(&self) -> bool {
        self.recorder.lock().is_some()
    }
}

impl Drop for ReceiverHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.stop_recording();
    }
}

fn start_recording_shared(
    stats: &Arc<Mutex<StreamStats>>,
    recorder: &Arc<Mutex<Option<RecorderState>>>,
    custom_path: Option<PathBuf>,
) -> Result<PathBuf, String> {
    if let Some(ref r) = *recorder.lock() {
        return Ok(r.path.clone());
    }
    let (sr, ch, bs) = {
        let st = stats.lock();
        (
            st.sample_rate.max(8000),
            st.channels.clamp(1, 2),
            (st.block_size as usize).clamp(192, 4096),
        )
    };

    let path = match custom_path {
        Some(p) => p,
        None => {
            let dir = PathBuf::from("recordings");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let stamp = Local::now().format("%Y%m%d_%H%M%S");
            dir.join(format!("flaccast_{stamp}.flac"))
        }
    };

    let writer = FlacFileWriter::create(&path, sr, ch, bs)
        .map_err(|e| format!("Failed to create .flac file: {e}"))?;

    *recorder.lock() = Some(RecorderState {
        writer,
        path: path.clone(),
        sample_rate: sr,
        channels: ch,
        samples_written: 0,
    });

    let mut st = stats.lock();
    st.recording_path = Some(path.clone());
    st.recorded_seconds = 0.0;
    Ok(path)
}

fn stop_recording_shared(
    stats: &Arc<Mutex<StreamStats>>,
    recorder: &Arc<Mutex<Option<RecorderState>>>,
) -> Result<Option<(PathBuf, u64)>, String> {
    let maybe_rec = recorder.lock().take();
    {
        let mut st = stats.lock();
        st.recording_path = None;
        st.recorded_seconds = 0.0;
    }
    if let Some(rec) = maybe_rec {
        let total = rec
            .writer
            .finish()
            .map_err(|e| format!("Failed to finalize .flac header: {e}"))?;
        Ok(Some((rec.path, total)))
    } else {
        Ok(None)
    }
}

fn build_control_state_payload(
    caller_trusted: bool,
    auth_err: &str,
    recorder: &Arc<Mutex<Option<RecorderState>>>,
    ctrl: &PcControlBridge,
) -> String {
    let (peer_pub, peer_fp, peer_name) = {
        let t = ctrl.trust.lock();
        (t.pubkey_hex(), t.fingerprint(), t.device_name.clone())
    };
    let auth = if caller_trusted { "trusted" } else { "untrusted" };
    let server_ts = now_unix_ms();
    let mode = match *ctrl.mode.lock() {
        PcMode::Receive => "receive",
        PcMode::Send => "send",
    };

    let vol = (ctrl.out_state.gain() * 100.0).round() as i32;
    let mute = if ctrl.out_state.muted.load(Ordering::Relaxed) {
        1
    } else {
        0
    };
    let dac_sr = ctrl.out_state.active_dac_sr.load(Ordering::Relaxed);

    let (lat, eff_lat, auto_j, buf_ms, underruns, lost) = {
        let jb = ctrl.out_state.jitter.lock();
        (
            jb.target_latency_ms().round() as i32,
            jb.effective_target_ms().round() as i32,
            if jb.auto_jitter() { 1 } else { 0 },
            jb.buffered_ms(),
            jb.underruns,
            jb.packets_lost,
        )
    };

    let (recording, rec_secs) = {
        let r = recorder.lock();
        match r.as_ref() {
            Some(rs) => (1, rs.samples_written as f32 / rs.sample_rate.max(1) as f32),
            None => (0, 0.0),
        }
    };

    let tx_running = if ctrl.is_sending() { 1 } else { 0 };
    let tx_cfg = ctrl.tx_cfg.lock().clone();
    let tx_gain = (ctrl.tx_shared.gain() * 100.0).round() as i32;
    let tx_source = match tx_cfg.capture_kind {
        CaptureKind::ProcessLoopbackBypassApo => "process_loopback",
        CaptureKind::EndpointLoopback => "endpoint_loopback",
        CaptureKind::Microphone => "mic",
    };
    let tx_codec = if tx_cfg.use_flac { "flac" } else { "pcm" };
    let tx_target = if tx_cfg.target_ip.is_empty() {
        String::new()
    } else {
        format!("{}:{}", tx_cfg.target_ip, tx_cfg.target_port)
    };

    let selected = ctrl.selected_device.lock().clone();
    let devices_joined = ctrl
        .devices
        .lock()
        .iter()
        .map(|d| d.replace(['\n', '\r'], " "))
        .collect::<Vec<_>>()
        .join("||");

    format!(
        "peer_pub={peer_pub}\npeer_fp={peer_fp}\npeer_name={peer_name}\npeer_kind=pc\nauth={auth}\n\
         auth_err={auth_err}\nserver_ts={server_ts}\n\
         mode={mode}\ntx_running={tx_running}\ntx_target={tx_target}\ntx_source={tx_source}\n\
         tx_codec={tx_codec}\ntx_block={}\ntx_gain={tx_gain}\nrx_running=1\n\
         vol={vol}\nmute={mute}\nlatency={lat}\neff_latency={eff_lat}\nauto_jitter={auto_j}\n\
         recording={recording}\nrec_secs={rec_secs:.1}\nunderruns={underruns}\nlost={lost}\n\
         buf_ms={buf_ms:.1}\ndac_sr={dac_sr}\nselected={selected}\ndevices={devices_joined}",
        tx_cfg.block_size
    )
}

fn handle_authorized_commands(
    body: &str,
    peer_name: &str,
    src_ip: &str,
    stats: &Arc<Mutex<StreamStats>>,
    recorder: &Arc<Mutex<Option<RecorderState>>>,
    ctrl: &PcControlBridge,
) {
    let mut want_restart_tx = false;
    let mut explicit_tx_start: Option<bool> = None;

    for line in body.lines() {
        let Some((k, v)) = line.trim().split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "mode" => {
                if val == "send" {
                    *ctrl.mode.lock() = PcMode::Send;
                    *ctrl.last_remote_notice.lock() =
                        Some(format!("[{peer_name}] switched PC to SEND mode"));
                } else if val == "receive" {
                    ctrl.stop_sending();
                    *ctrl.mode.lock() = PcMode::Receive;
                    *ctrl.last_remote_notice.lock() =
                        Some(format!("[{peer_name}] switched PC to RECEIVE mode"));
                }
            }
            "tx_target" => {
                // Supports "self:55100" (uses caller's UDP source IP!) or "192.168.x.x:55100"
                let (ip_part, port_part) = match val.split_once(':') {
                    Some((i, p)) => (i.trim(), p.trim().parse::<u16>().unwrap_or(DEFAULT_STREAM_PORT)),
                    None => (val, DEFAULT_STREAM_PORT),
                };
                let resolved_ip = if ip_part.eq_ignore_ascii_case("self") || ip_part.is_empty() {
                    src_ip.to_string()
                } else {
                    ip_part.to_string()
                };
                let mut tc = ctrl.tx_cfg.lock();
                if tc.target_ip != resolved_ip || tc.target_port != port_part {
                    tc.target_ip = resolved_ip;
                    tc.target_port = port_part;
                    want_restart_tx = true;
                }
            }
            "tx_source" => {
                let kind = match val {
                    "endpoint_loopback" => CaptureKind::EndpointLoopback,
                    "mic" => CaptureKind::Microphone,
                    _ => CaptureKind::ProcessLoopbackBypassApo,
                };
                let mut tc = ctrl.tx_cfg.lock();
                if tc.capture_kind != kind {
                    tc.capture_kind = kind;
                    want_restart_tx = true;
                }
                *ctrl.last_remote_notice.lock() =
                    Some(format!("[{peer_name}] changed PC send source: {val}"));
            }
            "tx_codec" => {
                let use_flac = val != "pcm";
                let mut tc = ctrl.tx_cfg.lock();
                if tc.use_flac != use_flac {
                    tc.use_flac = use_flac;
                    want_restart_tx = true;
                }
            }
            "tx_block" => {
                if let Ok(bs) = val.parse::<u16>() {
                    let b = if bs == 192 { 192 } else { 256 };
                    let mut tc = ctrl.tx_cfg.lock();
                    if tc.block_size != b {
                        tc.block_size = b;
                        want_restart_tx = true;
                    }
                }
            }
            "tx_gain" => {
                if let Ok(pct) = val.parse::<f32>() {
                    ctrl.tx_shared.set_gain((pct / 100.0).clamp(0.0, 2.0));
                    *ctrl.last_remote_notice.lock() =
                        Some(format!("[{peer_name}] set PC send gain: {:.0}%", pct.clamp(0.0, 200.0)));
                }
            }
            "tx_start" => {
                explicit_tx_start = Some(val == "1" || val.eq_ignore_ascii_case("true"));
            }
            "vol" => {
                if let Ok(pct) = val.parse::<f32>() {
                    ctrl.out_state.set_gain((pct / 100.0).clamp(0.0, 2.0));
                    *ctrl.last_remote_notice.lock() = Some(format!(
                        "[{peer_name}] set PC volume: {:.0}%",
                        pct.clamp(0.0, 200.0)
                    ));
                }
            }
            "mute" => {
                let m = val == "1" || val.eq_ignore_ascii_case("true");
                ctrl.out_state.muted.store(m, Ordering::Relaxed);
                *ctrl.last_remote_notice.lock() = Some(if m {
                    format!("[{peer_name}] muted PC")
                } else {
                    format!("[{peer_name}] unmuted PC")
                });
            }
            "latency" => {
                if let Ok(ms) = val.parse::<f32>() {
                    let clamped = ms.clamp(5.0, 120.0);
                    ctrl.out_state.jitter.lock().set_target_latency_ms(clamped);
                    *ctrl.last_remote_notice.lock() =
                        Some(format!("[{peer_name}] set PC buffer: {:.0} ms", clamped));
                }
            }
            "auto_jitter" => {
                let en = val == "1" || val.eq_ignore_ascii_case("true");
                ctrl.out_state.jitter.lock().set_auto_jitter(en);
            }
            "device" => {
                if !val.is_empty() {
                    match ctrl.switch_output_device(val) {
                        Ok(msg) => *ctrl.last_remote_notice.lock() = Some(format!("[{peer_name}] {msg}")),
                        Err(e) => *ctrl.last_remote_notice.lock() = Some(format!("DAC switch error: {e}")),
                    }
                }
            }
            "refresh_devices" => {
                *ctrl.devices.lock() = list_output_devices();
            }
            "record" => {
                let want = val == "1" || val.eq_ignore_ascii_case("true");
                if want {
                    if let Ok(p) = start_recording_shared(stats, recorder, None) {
                        *ctrl.last_remote_notice.lock() =
                            Some(format!("[{peer_name}] started recording: {}", p.display()));
                    }
                } else if let Ok(Some((p, samples))) = stop_recording_shared(stats, recorder) {
                    *ctrl.last_remote_notice.lock() = Some(format!(
                        "[{peer_name}] saved .flac: {} ({samples} samples)",
                        p.display()
                    ));
                }
            }
            "reset_stats" => {
                ctrl.out_state.jitter.lock().reset_counters();
            }
            _ => {}
        }
    }

    match explicit_tx_start {
        Some(true) => match ctrl.start_sending() {
            Ok(msg) => *ctrl.last_remote_notice.lock() = Some(format!("[{peer_name}] {msg}")),
            Err(e) => *ctrl.last_remote_notice.lock() = Some(format!("PC send start error: {e}")),
        },
        Some(false) => {
            ctrl.stop_sending();
            *ctrl.last_remote_notice.lock() =
                Some(format!("[{peer_name}] stopped PC streaming"));
        }
        None if want_restart_tx && ctrl.is_sending() => {
            let _ = ctrl.start_sending();
        }
        None => {}
    }
}

fn run_receiver_loop(
    socket: UdpSocket,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<StreamStats>>,
    recorder: Arc<Mutex<Option<RecorderState>>>,
    ctrl: Arc<PcControlBridge>,
) {
    let mut buf = [0u8; MAX_UDP_PACKET_SIZE + 64];
    let mut decoder = FlacFrameDecoder::new();
    let mut decoded_pcm = Vec::<i16>::with_capacity(1024);
    let mut reply_buf = Vec::<u8>::with_capacity(1450);

    let mut last_packet_at: Option<Instant> = None;
    let mut window_start = Instant::now();
    let mut window_net_bytes: u64 = 0;
    let mut window_raw_bytes: u64 = 0;
    let mut decode_errors: u64 = 0;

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
                            if raw.contains("\n---\n") {
                                match ctrl.trust.lock().verify_envelope(raw) {
                                    VerifyOutcome::Authorized { .. } => caller_trusted = true,
                                    VerifyOutcome::Rejected("timestamp out of range") => {
                                        auth_err = "clock_skew";
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let state_str = build_control_state_payload(
                            caller_trusted,
                            auth_err,
                            &recorder,
                            &ctrl,
                        );
                        encode_control(PacketType::CtrlState, hdr.seq, &state_str, &mut reply_buf);
                        let _ = socket.send_to(&reply_buf, src);
                        continue;
                    }
                    PacketType::CtrlSet => {
                        let mut caller_trusted = false;
                        let mut auth_err = "";
                        if let Ok(raw) = std::str::from_utf8(payload) {
                            let outcome = ctrl.trust.lock().verify_envelope(raw);
                            match outcome {
                                VerifyOutcome::Authorized {
                                    peer_name, body, ..
                                } => {
                                    caller_trusted = true;
                                    handle_authorized_commands(
                                        &body,
                                        &peer_name,
                                        &src.ip().to_string(),
                                        &stats,
                                        &recorder,
                                        &ctrl,
                                    );
                                }
                                VerifyOutcome::UntrustedValidPeer {
                                    pubkey_hex,
                                    fingerprint,
                                    peer_name,
                                } => {
                                    ctrl.record_pending_request(PendingTrustRequest {
                                        pubkey_hex,
                                        fingerprint: fingerprint.clone(),
                                        name: peer_name.clone(),
                                        source_ip: src.ip().to_string(),
                                    });
                                    *ctrl.last_remote_notice.lock() = Some(format!(
                                        "New Ed25519 trust request: {peer_name} [{fingerprint}]"
                                    ));
                                }
                                VerifyOutcome::Rejected("timestamp out of range") => {
                                    auth_err = "clock_skew";
                                }
                                VerifyOutcome::Rejected(reason) => {
                                    auth_err = reason;
                                }
                            }
                        }
                        let state_str = build_control_state_payload(
                            caller_trusted,
                            auth_err,
                            &recorder,
                            &ctrl,
                        );
                        encode_control(PacketType::CtrlState, hdr.seq, &state_str, &mut reply_buf);
                        let _ = socket.send_to(&reply_buf, src);
                        continue;
                    }
                    PacketType::Audio => {}
                }

                last_packet_at = Some(Instant::now());
                decoded_pcm.clear();

                let decode_ok = match hdr.codec {
                    Codec::Flac => match decoder.decode_frame(payload, &mut decoded_pcm) {
                        Ok(_) => true,
                        Err(_) => {
                            decode_errors += 1;
                            false
                        }
                    },
                    Codec::Pcm16Le => {
                        if payload.len() % 2 == 0 {
                            decoded_pcm.reserve(payload.len() / 2);
                            for pair in payload.chunks_exact(2) {
                                decoded_pcm.push(i16::from_le_bytes([pair[0], pair[1]]));
                            }
                            true
                        } else {
                            decode_errors += 1;
                            false
                        }
                    }
                };

                if !decode_ok || decoded_pcm.is_empty() {
                    continue;
                }

                window_net_bytes += len as u64;
                window_raw_bytes += (decoded_pcm.len() * 2) as u64;

                if let Some(ref mut rec) = *recorder.lock() {
                    if rec.sample_rate == hdr.sample_rate && rec.channels == hdr.channels {
                        if rec.writer.write_samples(&decoded_pcm).is_ok() {
                            rec.samples_written +=
                                (decoded_pcm.len() / hdr.channels.max(1) as usize) as u64;
                        }
                    }
                }

                let (buf_ms, eff_ms, rx_cnt, lost_cnt, underruns) = {
                    let mut jb = ctrl.out_state.jitter.lock();
                    jb.configure(hdr.sample_rate, hdr.channels as usize);
                    jb.push_packet(hdr.seq, decoded_pcm.clone());
                    (
                        jb.buffered_ms(),
                        jb.effective_target_ms(),
                        jb.packets_received,
                        jb.packets_lost,
                        jb.underruns,
                    )
                };

                let elapsed = window_start.elapsed().as_secs_f32();
                if elapsed >= 0.5 {
                    let net_kbps = (window_net_bytes as f32 * 8.0) / (elapsed * 1000.0);
                    let raw_kbps = (window_raw_bytes as f32 * 8.0) / (elapsed * 1000.0);
                    let comp_pct = if raw_kbps > 0.1 {
                        ((1.0 - net_kbps / raw_kbps) * 100.0).clamp(0.0, 99.9)
                    } else {
                        0.0
                    };

                    let rec_secs = recorder
                        .lock()
                        .as_ref()
                        .map(|r| r.samples_written as f32 / r.sample_rate.max(1) as f32)
                        .unwrap_or(0.0);

                    let mut st = stats.lock();
                    st.active = true;
                    st.sender = Some(src);
                    st.codec = Some(hdr.codec);
                    st.sample_rate = hdr.sample_rate;
                    st.channels = hdr.channels;
                    st.block_size = hdr.block_size;
                    st.net_kbps = net_kbps;
                    st.raw_kbps = raw_kbps;
                    st.compression_ratio_pct = comp_pct;
                    st.buffered_ms = buf_ms;
                    st.effective_target_ms = eff_ms;
                    st.packets_received = rx_cnt;
                    st.packets_lost = lost_cnt;
                    st.underruns = underruns;
                    st.decode_errors = decode_errors;
                    st.recorded_seconds = rec_secs;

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
                        st.net_kbps = 0.0;
                        st.buffered_ms = 0.0;
                    }
                }
            }
        }
    }
}

fn run_discovery_responder(stream_port: u16, stop: Arc<AtomicBool>) {
    let Ok(sock) = UdpSocket::bind(("0.0.0.0", DEFAULT_DISCOVERY_PORT)) else {
        return;
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));

    let host_name = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .map(|h| format!("{h} (PC)"))
        .unwrap_or_else(|| "FlacCast (PC)".to_string());
    let reply = format_discovery_reply(&host_name, stream_port);

    let mut buf = [0u8; 128];
    while !stop.load(Ordering::Relaxed) {
        if let Ok((len, src)) = sock.recv_from(&mut buf) {
            if &buf[..len] == DISCOVERY_QUERY {
                let _ = sock.send_to(reply.as_bytes(), src);
            }
        }
    }
}
