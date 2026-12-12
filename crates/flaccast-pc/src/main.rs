#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! FlacCast PC — Dual-mode native Rust lossless FLAC audio streamer & receiver over IP,
//! with Ed25519 public/private key device trust and background remote control.

mod audio_out;
mod receiver;
mod sender;

use audio_out::{list_output_devices, OutputState};
use eframe::egui;
use flaccast_core::auth::DeviceTrustStore;
use flaccast_core::protocol::{Codec, DEFAULT_STREAM_PORT};
use parking_lot::Mutex;
use receiver::{PcControlBridge, PcMode, ReceiverHandle, TxConfigState};
use sender::{
    discover_lan_receivers, list_mic_devices, CaptureKind, DiscoveredTarget, SenderConfig,
    SenderHandle, SenderShared,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn config_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        PathBuf::from(appdata).join("FlacCast")
    } else {
        PathBuf::from(".flaccast")
    }
}

fn pc_device_name() -> String {
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .map(|h| format!("{h} (PC)"))
        .unwrap_or_else(|| "FlacCast (PC)".to_string())
}

fn detect_local_ips() -> Vec<String> {
    let mut ips = Vec::new();
    if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
        for (_name, ip) in ifaces {
            if let std::net::IpAddr::V4(v4) = ip {
                if !v4.is_loopback() && !v4.is_link_local() {
                    let s = v4.to_string();
                    if !ips.contains(&s) {
                        ips.push(s);
                    }
                }
            }
        }
    }
    if ips.is_empty() {
        if let Ok(ip) = local_ip_address::local_ip() {
            ips.push(ip.to_string());
        }
    }
    ips
}

struct CliArgs {
    headless: bool,
    send_to: Option<String>,
    source_mic: bool,
    endpoint_loopback: bool,
    use_pcm: bool,
    port: u16,
    latency_ms: f32,
    device: Option<String>,
    record: Option<PathBuf>,
}

fn parse_args() -> CliArgs {
    let mut out = CliArgs {
        headless: false,
        send_to: None,
        source_mic: false,
        endpoint_loopback: false,
        use_pcm: false,
        port: DEFAULT_STREAM_PORT,
        latency_ms: 25.0,
        device: None,
        record: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--headless" => out.headless = true,
            "--send" => {
                out.send_to = it.next();
                out.headless = true;
            }
            "--mic" => out.source_mic = true,
            "--endpoint-loopback" => out.endpoint_loopback = true,
            "--pcm" => out.use_pcm = true,
            "--port" => {
                if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                    out.port = v;
                }
            }
            "--latency" => {
                if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                    out.latency_ms = v;
                }
            }
            "--device" => out.device = it.next(),
            "--record" => out.record = it.next().map(PathBuf::from),
            "--list-devices" => {
                println!("Available WASAPI output devices (Playback / Endpoint Loopback):");
                for d in list_output_devices() {
                    println!("  - {d}");
                }
                println!("\nAvailable WASAPI input devices (Microphones):");
                for d in list_mic_devices() {
                    println!("  - {d}");
                }
                std::process::exit(0);
            }
            "--help" | "-h" => {
                println!("FlacCast PC (Rust) — Lossless FLAC/UDP Streamer & Receiver + Ed25519 Trust");
                println!("Usage:");
                println!("  flaccast-pc.exe                         (launch desktop GUI)");
                println!("  flaccast-pc.exe --headless [OPTIONS]    (headless receiver CLI)");
                println!("  flaccast-pc.exe --send <IP> [OPTIONS]   (headless PC -> Phone sender CLI)");
                println!("Options:");
                println!("  --port <PORT>          UDP port (default: 55100)");
                println!("  --latency <MS>         Target jitter buffer in ms (default: 25)");
                println!("  --device <NAME>        WASAPI device name");
                println!("  --endpoint-loopback    Capture endpoint loopback (with Equalizer APO)");
                println!("  --mic                  Capture PC microphone instead of system audio");
                println!("  --pcm                  Send raw PCM 16-bit instead of FLAC");
                println!("  --record <FILE>        Record incoming stream to .flac file");
                println!("  --list-devices         List WASAPI output and input devices");
                std::process::exit(0);
            }
            _ => {}
        }
    }
    out
}

#[cfg(windows)]
fn attach_parent_console_if_cli() {
    if std::env::args().len() > 1 {
        #[link(name = "kernel32")]
        extern "system" {
            fn AttachConsole(dw_process_id: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() {
    #[cfg(windows)]
    attach_parent_console_if_cli();

    let args = parse_args();
    if let Some(target_ip) = args.send_to.clone() {
        run_headless_sender(target_ip, args);
        return;
    }
    if args.headless {
        run_headless_receiver(args);
        return;
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([670.0, 760.0])
            .with_min_inner_size([580.0, 620.0])
            .with_title("FlacCast PC — Lossless FLAC Streamer & Receiver (Ed25519)"),
        ..Default::default()
    };

    let _ = eframe::run_native(
        "FlacCast PC",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(FlacCastApp::new(args)))
        }),
    );
}

fn run_headless_sender(target_ip: String, args: CliArgs) {
    let kind = if args.source_mic {
        CaptureKind::Microphone
    } else if args.endpoint_loopback {
        CaptureKind::EndpointLoopback
    } else {
        CaptureKind::ProcessLoopbackBypassApo
    };
    let codec = if args.use_pcm {
        Codec::Pcm16Le
    } else {
        Codec::Flac
    };
    let shared = Arc::new(SenderShared::new());
    let _handle = SenderHandle::start(
        SenderConfig {
            target_ip: target_ip.clone(),
            target_port: args.port,
            capture_kind: kind,
            device_name: args.device,
            codec,
            block_size: 256,
        },
        shared.clone(),
    )
    .expect("Failed to start PC audio sender");

    println!(
        "=== FlacCast PC Sender (Headless) -> {target_ip}:{} ===",
        args.port
    );
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let st = shared.stats.lock().clone();
        println!(
            "[TX] {} -> {} | {} Hz -> 48000 Hz | {:.0} kbps (-{:.0}%) | ping {:.1} ms | packets {}",
            st.capture_device,
            st.target,
            st.capture_sr,
            st.net_kbps,
            st.comp_pct,
            st.rtt_ms,
            st.packets_sent
        );
    }
}

fn run_headless_receiver(args: CliArgs) {
    let ips = detect_local_ips();
    let trust = DeviceTrustStore::load_or_create(&config_dir(), pc_device_name());
    println!("=== FlacCast PC Receiver (Headless) ===");
    println!(
        "IP: {} | UDP Port: {} | Ed25519 Fingerprint: {}",
        ips.join(", "),
        args.port,
        trust.fingerprint()
    );

    let devices = list_output_devices();
    let out_state = Arc::new(OutputState::new(args.latency_ms));
    let initial_dev = args.device.clone().or_else(|| devices.first().cloned());
    let tx_cfg = TxConfigState {
        target_ip: String::new(),
        target_port: DEFAULT_STREAM_PORT,
        capture_kind: CaptureKind::ProcessLoopbackBypassApo,
        loopback_device: initial_dev.clone().unwrap_or_default(),
        mic_device: list_mic_devices().first().cloned().unwrap_or_default(),
        use_flac: true,
        block_size: 256,
    };
    let (bridge, init_res) = PcControlBridge::new(
        trust,
        out_state,
        initial_dev,
        devices,
        tx_cfg,
        Arc::new(SenderShared::new()),
    );
    match init_res {
        Ok(msg) => println!("{msg}"),
        Err(e) => panic!("Failed to open audio device: {e}"),
    }
    let ctrl = Arc::new(bridge);

    let rx = ReceiverHandle::start(args.port, ctrl).expect("Failed to start UDP receiver");

    if let Some(rec_path) = args.record {
        let p = rx.start_recording(Some(rec_path)).expect("Recording error");
        println!("Recording .flac -> {}", p.display());
    }

    println!("Waiting for audio stream or Ed25519 remote commands (Ctrl+C to stop)...");
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let st = rx.stats.lock().clone();
        if st.active {
            println!(
                "[LIVE] {} | {:.0} kbps (-{:.0}%) | buffer {:.1}/{:.0} ms | rx {} | underruns {}",
                st.sender.map(|s| s.to_string()).unwrap_or_default(),
                st.net_kbps,
                st.compression_ratio_pct,
                st.buffered_ms,
                st.effective_target_ms,
                st.packets_received,
                st.underruns
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UiTab {
    Receive,
    Send,
    Trust,
}

#[derive(Default, Clone)]
struct RemotePhoneState {
    connected: bool,
    peer_pub: String,
    peer_fp: String,
    peer_name: String,
    auth_trusted: bool,
    mode: String,
    rx_vol: f32,
    rx_mute: bool,
    latency: f32,
    auto_jitter: bool,
    buf_ms: String,
    underruns: String,
}

fn parse_remote_state(raw: &str) -> Option<RemotePhoneState> {
    if raw.trim().is_empty() {
        return None;
    }
    let mut map = HashMap::<&str, &str>::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim(), v.trim());
        }
    }
    Some(RemotePhoneState {
        connected: true,
        peer_pub: map.get("peer_pub").copied().unwrap_or("").to_string(),
        peer_fp: map.get("peer_fp").copied().unwrap_or("").to_string(),
        peer_name: map.get("peer_name").copied().unwrap_or("Phone").to_string(),
        auth_trusted: map.get("auth").copied() == Some("trusted"),
        mode: map.get("mode").copied().unwrap_or("receive").to_string(),
        rx_vol: map
            .get("vol")
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(100.0)
            .clamp(0.0, 200.0),
        rx_mute: map.get("mute").copied() == Some("1"),
        latency: map
            .get("latency")
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(25.0)
            .clamp(5.0, 120.0),
        auto_jitter: map.get("auto_jitter").copied() != Some("0"),
        buf_ms: map.get("buf_ms").copied().unwrap_or("0.0").to_string(),
        underruns: map.get("underruns").copied().unwrap_or("0").to_string(),
    })
}

struct FlacCastApp {
    tab: UiTab,
    last_observed_mode: PcMode,
    local_ips: Vec<String>,
    port: u16,
    port_text: String,

    ctrl: Arc<PcControlBridge>,
    receiver: Option<ReceiverHandle>,

    tx_target_port_text: String,
    tx_mic_devices: Vec<String>,
    discovered_targets: Arc<Mutex<Vec<DiscoveredTarget>>>,
    tx_scanning: Arc<AtomicBool>,
    last_tx_scan_at: Option<Instant>,

    remote_phone: Arc<Mutex<RemotePhoneState>>,
    remote_poll_busy: Arc<AtomicBool>,
    last_remote_poll: Option<Instant>,

    status_msg: String,
    error_msg: Option<String>,
}

impl FlacCastApp {
    fn new(args: CliArgs) -> Self {
        let local_ips = detect_local_ips();
        let devices = list_output_devices();
        let mic_devices = list_mic_devices();
        let trust = DeviceTrustStore::load_or_create(&config_dir(), pc_device_name());

        let selected_device = args
            .device
            .clone()
            .or_else(|| devices.first().cloned())
            .unwrap_or_default();
        let tx_mic_device = mic_devices.first().cloned().unwrap_or_default();

        let out_state = Arc::new(OutputState::new(args.latency_ms));
        let mut error_msg = None;

        let tx_cfg = TxConfigState {
            target_ip: String::new(),
            target_port: DEFAULT_STREAM_PORT,
            capture_kind: CaptureKind::ProcessLoopbackBypassApo,
            loopback_device: selected_device.clone(),
            mic_device: tx_mic_device,
            use_flac: true,
            block_size: 256,
        };

        let (bridge, init_res) = PcControlBridge::new(
            trust,
            out_state,
            if selected_device.is_empty() {
                None
            } else {
                Some(selected_device)
            },
            devices,
            tx_cfg,
            Arc::new(SenderShared::new()),
        );
        if let Err(e) = init_res {
            error_msg = Some(e);
        }
        let ctrl = Arc::new(bridge);

        let receiver = match ReceiverHandle::start(args.port, ctrl.clone()) {
            Ok(r) => Some(r),
            Err(e) => {
                error_msg = Some(e);
                None
            }
        };

        Self {
            tab: UiTab::Receive,
            last_observed_mode: PcMode::Receive,
            local_ips,
            port: args.port,
            port_text: args.port.to_string(),
            ctrl,
            receiver,
            tx_target_port_text: DEFAULT_STREAM_PORT.to_string(),
            tx_mic_devices: mic_devices,
            discovered_targets: Arc::new(Mutex::new(Vec::new())),
            tx_scanning: Arc::new(AtomicBool::new(false)),
            last_tx_scan_at: None,
            remote_phone: Arc::new(Mutex::new(RemotePhoneState::default())),
            remote_poll_busy: Arc::new(AtomicBool::new(false)),
            last_remote_poll: None,
            status_msg:
                "Ready — trusted Ed25519 devices can switch PC modes and settings in the background."
                    .into(),
            error_msg,
        }
    }

    fn restart_receiver(&mut self, new_port: u16) {
        self.receiver = None;
        self.port = new_port;
        match ReceiverHandle::start(new_port, self.ctrl.clone()) {
            Ok(r) => {
                self.receiver = Some(r);
                self.status_msg = format!("Listening on UDP port {new_port}");
                self.error_msg = None;
            }
            Err(e) => self.error_msg = Some(e),
        }
    }

    fn trigger_lan_scan(&mut self) {
        if self.tx_scanning.swap(true, Ordering::SeqCst) {
            return;
        }
        self.last_tx_scan_at = Some(Instant::now());
        let local_ips = self.local_ips.clone();
        let results = self.discovered_targets.clone();
        let flag = self.tx_scanning.clone();
        std::thread::spawn(move || {
            let found = discover_lan_receivers(1100, &local_ips);
            *results.lock() = found;
            flag.store(false, Ordering::SeqCst);
        });
    }

    fn send_phone_control(&mut self, cmd: String) {
        let (ip, port) = {
            let tc = self.ctrl.tx_cfg.lock();
            (tc.target_ip.clone(), tc.target_port)
        };
        if ip.trim().is_empty() {
            return;
        }
        if cmd.is_empty() && self.remote_poll_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        if !cmd.is_empty() {
            self.remote_poll_busy.store(true, Ordering::SeqCst);
        }
        self.last_remote_poll = Some(Instant::now());

        let ctrl = self.ctrl.clone();
        let remote_out = self.remote_phone.clone();
        let busy = self.remote_poll_busy.clone();
        std::thread::spawn(move || {
            if let Some(reply) = ctrl.send_signed_control(&ip, port, &cmd) {
                if let Some(parsed) = parse_remote_state(&reply) {
                    *remote_out.lock() = parsed;
                }
            } else {
                remote_out.lock().connected = false;
            }
            busy.store(false, Ordering::SeqCst);
        });
    }
}

impl eframe::App for FlacCastApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(33));

        let cur_mode = *self.ctrl.mode.lock();
        if cur_mode != self.last_observed_mode {
            self.last_observed_mode = cur_mode;
            if self.tab != UiTab::Trust {
                self.tab = match cur_mode {
                    PcMode::Receive => UiTab::Receive,
                    PcMode::Send => UiTab::Send,
                };
            }
        }

        if let Some(notice) = self.ctrl.last_remote_notice.lock().take() {
            self.status_msg = notice;
        }

        if self.tab == UiTab::Send && !self.ctrl.is_sending() {
            let need_scan = match self.last_tx_scan_at {
                None => true,
                Some(t) => t.elapsed() >= Duration::from_secs(5),
            };
            if need_scan {
                self.trigger_lan_scan();
            }
            let empty_ip = self.ctrl.tx_cfg.lock().target_ip.trim().is_empty();
            if empty_ip {
                if let Some(first) = self.discovered_targets.lock().first() {
                    let mut tc = self.ctrl.tx_cfg.lock();
                    tc.target_ip = first.ip.clone();
                    tc.target_port = first.port;
                    self.tx_target_port_text = first.port.to_string();
                }
            }
        }

        if self.tab == UiTab::Send {
            let due = match self.last_remote_poll {
                None => true,
                Some(t) => t.elapsed() >= Duration::from_millis(1500),
            };
            if due {
                self.send_phone_control(String::new());
            }
        }

        let rx_stats = self
            .receiver
            .as_ref()
            .map(|r| r.stats.lock().clone())
            .unwrap_or_default();
        let tx_active = self.ctrl.is_sending();
        let pending_reqs = self.ctrl.pending_requests.lock().clone();

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);

            // Header bar
            ui.horizontal(|ui| {
                ui.heading(
                    egui::RichText::new("FlacCast PC")
                        .size(23.0)
                        .strong()
                        .color(egui::Color32::from_rgb(100, 220, 255)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (badge_text, badge_color) = if tx_active && rx_stats.active {
                        ("FULL DUPLEX (SEND + RECEIVE)", egui::Color32::from_rgb(56, 220, 180))
                    } else if tx_active {
                        ("SENDING (PC -> PHONE)", egui::Color32::from_rgb(56, 189, 248))
                    } else if rx_stats.active {
                        ("LIVE STREAM (RECEIVE)", egui::Color32::from_rgb(50, 220, 110))
                    } else {
                        ("WAITING", egui::Color32::from_rgb(160, 165, 175))
                    };
                    ui.label(
                        egui::RichText::new(badge_text)
                            .strong()
                            .size(13.0)
                            .color(badge_color),
                    );
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 4.5, badge_color);
                });
            });

            // Global Pending Trust Request Banner
            for req in &pending_reqs {
                egui::Frame::group(ui.style())
                    .fill(egui::Color32::from_rgb(65, 45, 12))
                    .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(245, 175, 45)))
                    .rounding(8.0)
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "[Ed25519] Trust device: {} [{}] ({})?",
                                    req.name, req.fingerprint, req.source_ip
                                ))
                                .strong()
                                .color(egui::Color32::from_rgb(255, 225, 130)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button("Deny").clicked() {
                                        self.ctrl
                                            .pending_requests
                                            .lock()
                                            .retain(|r| r.pubkey_hex != req.pubkey_hex);
                                    }
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("TRUST")
                                                    .strong()
                                                    .color(egui::Color32::WHITE),
                                            )
                                            .fill(egui::Color32::from_rgb(22, 163, 74)),
                                        )
                                        .clicked()
                                    {
                                        self.ctrl
                                            .trust
                                            .lock()
                                            .trust_peer(&req.pubkey_hex, &req.name);
                                        self.ctrl
                                            .pending_requests
                                            .lock()
                                            .retain(|r| r.pubkey_hex != req.pubkey_hex);
                                        self.status_msg = format!(
                                            "Trusted device added: {} [{}]",
                                            req.name, req.fingerprint
                                        );
                                    }
                                },
                            );
                        });
                    });
            }

            // 3-Tab Switcher
            ui.horizontal(|ui| {
                let w = ((ui.available_width() - 16.0) / 3.0).max(120.0);
                let trust_label = if pending_reqs.is_empty() {
                    "TRUST (Ed25519)".to_string()
                } else {
                    format!("TRUST ({}!)", pending_reqs.len())
                };
                for (tab_id, label) in [
                    (UiTab::Receive, "RECEIVE (Phone -> PC)".to_string()),
                    (UiTab::Send, "SEND (PC -> Phone)".to_string()),
                    (UiTab::Trust, trust_label),
                ] {
                    let active = self.tab == tab_id;
                    let btn = egui::Button::new(egui::RichText::new(label).strong().size(13.0))
                        .fill(if active {
                            egui::Color32::from_rgb(2, 132, 199)
                        } else {
                            egui::Color32::from_rgb(30, 41, 59)
                        })
                        .min_size(egui::vec2(w, 32.0));
                    if ui.add(btn).clicked() {
                        self.tab = tab_id;
                        match tab_id {
                            UiTab::Receive => {
                                *self.ctrl.mode.lock() = PcMode::Receive;
                                self.last_observed_mode = PcMode::Receive;
                            }
                            UiTab::Send => {
                                *self.ctrl.mode.lock() = PcMode::Send;
                                self.last_observed_mode = PcMode::Send;
                                self.trigger_lan_scan();
                            }
                            UiTab::Trust => {}
                        }
                    }
                }
            });

            ui.separator();

            egui::ScrollArea::vertical()
                .auto_shrink([false; 2])
                .show(ui, |ui| {
                    match self.tab {
                        UiTab::Receive => self.ui_receive_tab(ui, &rx_stats),
                        UiTab::Send => self.ui_send_tab(ui),
                        UiTab::Trust => self.ui_trust_tab(ui),
                    }

                    ui.add_space(4.0);
                    if let Some(ref err) = self.error_msg {
                        ui.label(
                            egui::RichText::new(format!("Error: {err}"))
                                .color(egui::Color32::from_rgb(255, 95, 95)),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new(&self.status_msg)
                                .small()
                                .color(egui::Color32::from_rgb(155, 165, 180)),
                        );
                    }
                });
        });
    }
}

impl FlacCastApp {
    fn ui_receive_tab(&mut self, ui: &mut egui::Ui, stats: &receiver::StreamStats) {
        let mut target_latency_ms = self.ctrl.out_state.jitter.lock().target_latency_ms();
        let mut auto_jitter = self.ctrl.out_state.jitter.lock().auto_jitter();
        let effective_latency_ms = self.ctrl.out_state.jitter.lock().effective_target_ms();
        let mut volume_pct = (self.ctrl.out_state.gain() * 100.0).round();
        let mut muted = self.ctrl.out_state.muted.load(Ordering::Relaxed);
        let dac_sr = self.ctrl.out_state.active_dac_sr.load(Ordering::Relaxed);
        let devices = self.ctrl.devices.lock().clone();
        let selected_device = self.ctrl.selected_device.lock().clone();
        let is_recording = self
            .receiver
            .as_ref()
            .map(|r| r.is_recording())
            .unwrap_or(false);
        let (peak_l, peak_r) = self.ctrl.out_state.peaks();

        // Network card
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .rounding(8.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                let fp = self.ctrl.trust.lock().fingerprint();
                ui.label(
                    egui::RichText::new(format!(
                        "This PC IP Address (Ed25519 Key: {fp}) — auto-discovered by phone on LAN"
                    ))
                    .small()
                    .color(egui::Color32::from_rgb(165, 175, 190)),
                );
                let ip_str = if self.local_ips.is_empty() {
                    "No LAN IP detected".to_string()
                } else {
                    self.local_ips.join("  |  ")
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(ip_str)
                            .monospace()
                            .strong()
                            .size(15.0)
                            .color(egui::Color32::WHITE),
                    )
                    .wrap(),
                );
                ui.horizontal(|ui| {
                    ui.label("UDP Port:");
                    ui.add(egui::TextEdit::singleline(&mut self.port_text).desired_width(64.0));
                    if ui.button("Apply Port").clicked() {
                        if let Ok(p) = self.port_text.trim().parse::<u16>() {
                            if p >= 1024 {
                                self.restart_receiver(p);
                            }
                        }
                    }
                });
            });

        // Output device & controls
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .rounding(8.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Audio Output (WASAPI + Hermite Drift-Sync)")
                            .strong()
                            .color(egui::Color32::from_rgb(210, 220, 235)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("DAC: {dac_sr} Hz"))
                                .small()
                                .monospace()
                                .color(egui::Color32::from_rgb(100, 220, 255)),
                        );
                    });
                });

                ui.horizontal(|ui| {
                    let mut changed_to: Option<String> = None;
                    egui::ComboBox::from_id_salt("audio_dev_combo")
                        .width(440.0)
                        .selected_text(&selected_device)
                        .show_ui(ui, |ui| {
                            for dev in &devices {
                                if ui
                                    .selectable_label(selected_device == *dev, dev)
                                    .clicked()
                                {
                                    changed_to = Some(dev.clone());
                                }
                            }
                        });
                    if let Some(new_dev) = changed_to {
                        match self.ctrl.switch_output_device(&new_dev) {
                            Ok(msg) => {
                                self.status_msg = msg;
                                self.error_msg = None;
                            }
                            Err(e) => self.error_msg = Some(e),
                        }
                    }
                    if ui.button("Refresh").clicked() {
                        *self.ctrl.devices.lock() = list_output_devices();
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Target Jitter Buffer:");
                    let resp = ui.add(
                        egui::Slider::new(&mut target_latency_ms, 5.0..=120.0)
                            .suffix(" ms")
                            .fixed_decimals(0),
                    );
                    if resp.changed() {
                        self.ctrl
                            .out_state
                            .jitter
                            .lock()
                            .set_target_latency_ms(target_latency_ms);
                    }
                });

                ui.horizontal(|ui| {
                    if ui
                        .checkbox(
                            &mut auto_jitter,
                            "Auto Anti-Crackle (absorbs Wi-Fi jitter spikes automatically)",
                        )
                        .changed()
                    {
                        self.ctrl
                            .out_state
                            .jitter
                            .lock()
                            .set_auto_jitter(auto_jitter);
                    }
                    if auto_jitter && (effective_latency_ms - target_latency_ms).abs() >= 1.0 {
                        ui.label(
                            egui::RichText::new(format!(
                                "(active target: {:.0} ms)",
                                effective_latency_ms
                            ))
                            .small()
                            .color(egui::Color32::from_rgb(245, 200, 80)),
                        );
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Volume:");
                    let resp = ui.add(
                        egui::Slider::new(&mut volume_pct, 0.0..=200.0)
                            .suffix(" %")
                            .fixed_decimals(0),
                    );
                    if resp.changed() {
                        self.ctrl.out_state.set_gain(volume_pct / 100.0);
                    }
                    if ui
                        .selectable_label(
                            muted,
                            if muted { "[X] Muted" } else { "[ON] Sound" },
                        )
                        .clicked()
                    {
                        muted = !muted;
                        self.ctrl.out_state.muted.store(muted, Ordering::Relaxed);
                    }
                });

                ui.add_space(4.0);
                draw_vu_bar(ui, "L", peak_l);
                draw_vu_bar(ui, "R", peak_r);
                if stats.active
                    && !muted
                    && stats.compression_ratio_pct >= 93.0
                    && peak_l < 0.001
                    && peak_r < 0.001
                {
                    ui.label(
                        egui::RichText::new(
                            "Stream is receiving digital silence (0%) from Android — raise media volume, disable Samsung Dolby Atmos, or test with YouTube (apps like Spotify/Netflix block Android AudioPlaybackCapture).",
                        )
                        .small()
                        .color(egui::Color32::from_rgb(250, 200, 80)),
                    );
                }
            });

        // Telemetry + .flac recorder
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .rounding(8.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Stream Telemetry & Lossless .flac Recording")
                            .strong()
                            .color(egui::Color32::from_rgb(210, 220, 235)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Reset Counters").clicked() {
                            self.ctrl.out_state.jitter.lock().reset_counters();
                        }
                    });
                });

                egui::Grid::new("stats_grid")
                    .num_columns(2)
                    .spacing([24.0, 4.0])
                    .show(ui, |ui| {
                        let codec_str = match stats.codec {
                            Some(Codec::Flac) => "FLAC (lossless RFC 9639)",
                            Some(Codec::Pcm16Le) => "PCM 16-bit (raw)",
                            None => "—",
                        };
                        ui.label("Codec:");
                        ui.strong(codec_str);
                        ui.end_row();

                        ui.label("Format / frame:");
                        ui.strong(format!(
                            "{} Hz • {} ch • {} samples ({:.2} ms/frame)",
                            stats.sample_rate,
                            stats.channels,
                            stats.block_size,
                            (stats.block_size as f32 * 1000.0) / stats.sample_rate.max(1) as f32
                        ));
                        ui.end_row();

                        ui.label("Bitrate / savings:");
                        ui.strong(format!(
                            "{:.0} kbps (PCM: {:.0} kbps, saved {:.0}%)",
                            stats.net_kbps, stats.raw_kbps, stats.compression_ratio_pct
                        ));
                        ui.end_row();

                        ui.label("Buffer / packets:");
                        ui.strong(format!(
                            "{:.1} ms (target {:.0} ms) • rx {} • lost {} • underruns {}",
                            stats.buffered_ms,
                            stats.effective_target_ms,
                            stats.packets_received,
                            stats.packets_lost,
                            stats.underruns
                        ));
                        ui.end_row();

                        ui.label("Sender:");
                        ui.strong(
                            stats
                                .sender
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| "—".to_string()),
                        );
                        ui.end_row();
                    });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if !is_recording {
                        if ui
                            .button(
                                egui::RichText::new("[REC] Record to .flac file")
                                    .strong()
                                    .color(egui::Color32::from_rgb(255, 110, 110)),
                            )
                            .clicked()
                        {
                            if let Some(ref rx) = self.receiver {
                                match rx.start_recording(None) {
                                    Ok(p) => {
                                        self.status_msg =
                                            format!("Recording .flac -> {}", p.display());
                                        self.error_msg = None;
                                    }
                                    Err(e) => self.error_msg = Some(e),
                                }
                            }
                        }
                    } else {
                        if ui
                            .button(
                                egui::RichText::new(format!(
                                    "[STOP] Stop Recording ({:.1} s)",
                                    stats.recorded_seconds
                                ))
                                .strong()
                                .color(egui::Color32::from_rgb(255, 220, 90)),
                            )
                            .clicked()
                        {
                            if let Some(ref rx) = self.receiver {
                                match rx.stop_recording() {
                                    Ok(Some((p, samples))) => {
                                        self.status_msg = format!(
                                            "Saved .flac: {} ({} samples)",
                                            p.display(),
                                            samples
                                        );
                                        self.error_msg = None;
                                    }
                                    Ok(None) => {}
                                    Err(e) => self.error_msg = Some(e),
                                }
                            }
                        }
                        if let Some(ref p) = stats.recording_path {
                            ui.label(egui::RichText::new(p.display().to_string()).small());
                        }
                    }
                });
            });
    }

    fn ui_send_tab(&mut self, ui: &mut egui::Ui) {
        let tx_running = self.ctrl.is_sending();
        let tx_stats = self.ctrl.tx_shared.stats.lock().clone();
        let (peak_l, peak_r) = self.ctrl.tx_shared.peaks();
        let is_scanning = self.tx_scanning.load(Ordering::Relaxed);
        let targets = self.discovered_targets.lock().clone();
        let devices = self.ctrl.devices.lock().clone();
        let mut tx_cfg = self.ctrl.tx_cfg.lock().clone();
        let mut tx_gain_pct = (self.ctrl.tx_shared.gain() * 100.0).round();

        // 1. Target phone / receiver card
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .rounding(8.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Network Receivers (Android in RECEIVE mode / PC)")
                            .strong()
                            .color(egui::Color32::from_rgb(210, 220, 235)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = egui::Button::new(if is_scanning {
                            "Scanning..."
                        } else {
                            "Scan LAN"
                        });
                        if ui.add_enabled(!is_scanning, btn).clicked() {
                            self.trigger_lan_scan();
                        }
                    });
                });

                if targets.is_empty() {
                    ui.label(
                        egui::RichText::new(
                            "No receivers detected yet (auto-scanning every 5s) — or type IP manually:",
                        )
                        .small()
                        .color(egui::Color32::from_rgb(145, 160, 180)),
                    );
                } else {
                    for dev in &targets {
                        let selected = tx_cfg.target_ip.trim() == dev.ip
                            && tx_cfg.target_port == dev.port;
                        let label = format!("{}   |   {}:{}", dev.name, dev.ip, dev.port);
                        let btn = egui::Button::new(egui::RichText::new(label).monospace())
                            .fill(if selected {
                                egui::Color32::from_rgb(3, 105, 161)
                            } else {
                                egui::Color32::from_rgb(38, 46, 60)
                            })
                            .min_size(egui::vec2(ui.available_width(), 26.0));
                        if ui.add(btn).clicked() {
                            tx_cfg.target_ip = dev.ip.clone();
                            tx_cfg.target_port = dev.port;
                            self.tx_target_port_text = dev.port.to_string();
                        }
                    }
                }

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Target IP:");
                    ui.add_enabled(
                        !tx_running,
                        egui::TextEdit::singleline(&mut tx_cfg.target_ip)
                            .hint_text("e.g. 192.168.1.100")
                            .desired_width(180.0),
                    );
                    ui.label("UDP Port:");
                    if ui
                        .add_enabled(
                            !tx_running,
                            egui::TextEdit::singleline(&mut self.tx_target_port_text)
                                .desired_width(65.0),
                        )
                        .changed()
                    {
                        if let Ok(p) = self.tx_target_port_text.trim().parse::<u16>() {
                            tx_cfg.target_port = p;
                        }
                    }
                });
            });

        // 2. Capture Source & Codec Card
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .rounding(8.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("PC Audio Capture Source (WASAPI)")
                        .strong()
                        .color(egui::Color32::from_rgb(210, 220, 235)),
                );

                ui.add_enabled_ui(!tx_running, |ui| {
                    ui.radio_value(
                        &mut tx_cfg.capture_kind,
                        CaptureKind::ProcessLoopbackBypassApo,
                        "PC Audio — Bypass Equalizer APO (clean, Process Loopback)",
                    );
                    ui.horizontal(|ui| {
                        ui.radio_value(
                            &mut tx_cfg.capture_kind,
                            CaptureKind::EndpointLoopback,
                            "DAC Output Loopback (includes Equalizer APO)",
                        );
                        ui.radio_value(
                            &mut tx_cfg.capture_kind,
                            CaptureKind::Microphone,
                            "PC Microphone",
                        );
                    });

                    match tx_cfg.capture_kind {
                        CaptureKind::ProcessLoopbackBypassApo => {
                            ui.label(
                                egui::RichText::new(
                                    "Bypasses Equalizer APO (SFX/MFX/EFX) and PC master volume/mute — clean 48 kHz audio.",
                                )
                                .small()
                                .color(egui::Color32::from_rgb(100, 220, 175)),
                            );
                        }
                        CaptureKind::EndpointLoopback => {
                            ui.horizontal(|ui| {
                                egui::ComboBox::from_id_salt("tx_loopback_combo")
                                    .width(420.0)
                                    .selected_text(&tx_cfg.loopback_device)
                                    .show_ui(ui, |ui| {
                                        for dev in &devices {
                                            ui.selectable_value(
                                                &mut tx_cfg.loopback_device,
                                                dev.clone(),
                                                dev,
                                            );
                                        }
                                    });
                                if ui.button("Refresh").clicked() {
                                    *self.ctrl.devices.lock() = list_output_devices();
                                }
                            });
                        }
                        CaptureKind::Microphone => {
                            ui.horizontal(|ui| {
                                egui::ComboBox::from_id_salt("tx_mic_combo")
                                    .width(420.0)
                                    .selected_text(&tx_cfg.mic_device)
                                    .show_ui(ui, |ui| {
                                        for dev in &self.tx_mic_devices {
                                            ui.selectable_value(
                                                &mut tx_cfg.mic_device,
                                                dev.clone(),
                                                dev,
                                            );
                                        }
                                    });
                                if ui.button("Refresh").clicked() {
                                    self.tx_mic_devices = list_mic_devices();
                                }
                            });
                        }
                    }

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("Codec:");
                        ui.radio_value(&mut tx_cfg.use_flac, true, "FLAC (lossless)");
                        ui.radio_value(&mut tx_cfg.use_flac, false, "PCM (raw)");
                        ui.separator();
                        ui.label("Frame:");
                        ui.radio_value(&mut tx_cfg.block_size, 256, "256 (5.3 ms)");
                        ui.radio_value(&mut tx_cfg.block_size, 192, "192 (4.0 ms)");
                    });
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("PC Send Gain:");
                    let resp = ui.add(
                        egui::Slider::new(&mut tx_gain_pct, 0.0..=200.0)
                            .suffix(" %")
                            .fixed_decimals(0),
                    );
                    if resp.changed() {
                        self.ctrl.tx_shared.set_gain(tx_gain_pct / 100.0);
                    }
                });

                draw_vu_bar(ui, "L", peak_l);
                draw_vu_bar(ui, "R", peak_r);
            });

        *self.ctrl.tx_cfg.lock() = tx_cfg;

        // 3. Start / Stop Stream Button
        let action_btn = if tx_running {
            egui::Button::new(
                egui::RichText::new("STOP SENDING (PC -> Phone)")
                    .strong()
                    .size(15.0)
                    .color(egui::Color32::WHITE),
            )
            .fill(egui::Color32::from_rgb(200, 38, 38))
            .min_size(egui::vec2(ui.available_width(), 40.0))
        } else {
            egui::Button::new(
                egui::RichText::new("START SENDING (PC -> Phone)")
                    .strong()
                    .size(15.0)
                    .color(egui::Color32::WHITE),
            )
            .fill(egui::Color32::from_rgb(22, 163, 74))
            .min_size(egui::vec2(ui.available_width(), 40.0))
        };
        if ui.add(action_btn).clicked() {
            if tx_running {
                self.ctrl.stop_sending();
                self.status_msg = "Stopped PC streaming.".into();
            } else {
                match self.ctrl.start_sending() {
                    Ok(msg) => {
                        self.status_msg = msg;
                        self.error_msg = None;
                    }
                    Err(e) => self.error_msg = Some(e),
                }
            }
        }

        // 4. Remote Control of Target Phone (Ed25519)
        let mut rphone = self.remote_phone.lock().clone();
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(24, 34, 48))
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(14, 116, 144)))
            .rounding(8.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Remote Phone Control (Ed25519)")
                            .strong()
                            .color(egui::Color32::from_rgb(56, 189, 248)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Sync").clicked() {
                            self.send_phone_control(String::new());
                        }
                    });
                });

                if !rphone.connected {
                    ui.label(
                        egui::RichText::new(
                            "No control reply from phone — open FlacCast on Android (RECEIVE mode also runs in background).",
                        )
                        .small()
                        .color(egui::Color32::from_rgb(145, 160, 180)),
                    );
                } else {
                    ui.label(
                        egui::RichText::new(format!(
                            "{} [{}] • {} • Mode: {} • Buf {} ms • Underruns: {}",
                            rphone.peer_name,
                            rphone.peer_fp,
                            if rphone.auth_trusted { "TRUSTED" } else { "UNTRUSTED" },
                            rphone.mode.to_uppercase(),
                            rphone.buf_ms,
                            rphone.underruns
                        ))
                        .small()
                        .monospace()
                        .color(if rphone.auth_trusted {
                            egui::Color32::from_rgb(100, 230, 150)
                        } else {
                            egui::Color32::from_rgb(250, 200, 80)
                        }),
                    );

                    if !rphone.auth_trusted {
                        if ui
                            .button("Request Trust on Phone (Pair Ed25519)")
                            .clicked()
                        {
                            if !rphone.peer_pub.is_empty() {
                                self.ctrl
                                    .trust
                                    .lock()
                                    .trust_peer(&rphone.peer_pub, &rphone.peer_name);
                            }
                            self.send_phone_control("pair_request=1".into());
                            self.status_msg = "Trust request sent — tap TRUST on your phone!".into();
                        }
                    } else {
                        ui.horizontal(|ui| {
                            ui.label("Phone Volume:");
                            let vol_resp = ui.add(
                                egui::Slider::new(&mut rphone.rx_vol, 0.0..=200.0)
                                    .suffix(" %")
                                    .fixed_decimals(0),
                            );
                            if vol_resp.changed() {
                                self.remote_phone.lock().rx_vol = rphone.rx_vol;
                            }
                            if vol_resp.drag_stopped()
                                || (vol_resp.changed() && !vol_resp.dragged())
                            {
                                self.send_phone_control(format!("rx_vol={:.0}", rphone.rx_vol));
                            }
                            if ui
                                .button(if rphone.rx_mute { "Unmute Phone" } else { "Mute Phone" })
                                .clicked()
                            {
                                self.send_phone_control(format!(
                                    "rx_mute={}",
                                    if rphone.rx_mute { 0 } else { 1 }
                                ));
                            }
                        });

                        ui.horizontal(|ui| {
                            ui.label("Phone Buffer:");
                            let lat_resp = ui.add(
                                egui::Slider::new(&mut rphone.latency, 5.0..=120.0)
                                    .suffix(" ms")
                                    .fixed_decimals(0),
                            );
                            if lat_resp.changed() {
                                self.remote_phone.lock().latency = rphone.latency;
                            }
                            if lat_resp.drag_stopped()
                                || (lat_resp.changed() && !lat_resp.dragged())
                            {
                                self.send_phone_control(format!("latency={:.0}", rphone.latency));
                            }
                            if ui
                                .checkbox(&mut rphone.auto_jitter, "Auto Anti-Crackle")
                                .changed()
                            {
                                self.remote_phone.lock().auto_jitter = rphone.auto_jitter;
                                self.send_phone_control(format!(
                                    "auto_jitter={}",
                                    if rphone.auto_jitter { 1 } else { 0 }
                                ));
                            }
                        });

                        ui.horizontal(|ui| {
                            if ui.button("Switch Phone -> RECEIVE").clicked() {
                                self.send_phone_control("mode=receive\nrx_start=1".into());
                            }
                            if ui.button("Switch Phone -> SEND").clicked() {
                                self.send_phone_control("mode=send".into());
                            }
                            if ui.button("Reset Phone Stats").clicked() {
                                self.send_phone_control("reset_stats=1".into());
                            }
                        });
                    }
                }
            });

        // 5. Live Sender Telemetry
        if tx_running {
            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(28, 32, 40))
                .rounding(8.0)
                .inner_margin(12.0)
                .show(ui, |ui| {
                    egui::Grid::new("tx_stats_grid")
                        .num_columns(2)
                        .spacing([24.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Target:");
                            ui.strong(&tx_stats.target);
                            ui.end_row();
                            ui.label("Capture:");
                            ui.strong(format!(
                                "{} ({} Hz -> 48000 Hz, {} ch)",
                                tx_stats.capture_device, tx_stats.capture_sr, tx_stats.out_channels
                            ));
                            ui.end_row();
                            ui.label("Bitrate / savings:");
                            ui.strong(format!(
                                "{:.0} kbps (PCM: {:.0} kbps, saved {:.0}%)",
                                tx_stats.net_kbps, tx_stats.raw_kbps, tx_stats.comp_pct
                            ));
                            ui.end_row();
                            ui.label("LAN Ping (RTT):");
                            ui.strong(if tx_stats.rtt_ms >= 0.0 {
                                format!("{:.1} ms", tx_stats.rtt_ms)
                            } else {
                                "waiting for pong...".to_string()
                            });
                            ui.end_row();
                            ui.label("Packets sent:");
                            ui.strong(format!("{}", tx_stats.packets_sent));
                            ui.end_row();
                        });
                });
        }
    }

    fn ui_trust_tab(&mut self, ui: &mut egui::Ui) {
        let (my_name, my_fp, my_pub, trusted) = {
            let t = self.ctrl.trust.lock();
            (
                t.device_name.clone(),
                t.fingerprint(),
                t.pubkey_hex(),
                t.list_trusted(),
            )
        };

        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .rounding(8.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("This PC's Cryptographic Identity (Ed25519)")
                        .strong()
                        .color(egui::Color32::from_rgb(100, 220, 255)),
                );
                ui.label(format!("Device Name: {my_name}"));
                ui.label(
                    egui::RichText::new(format!("Key Fingerprint: {my_fp}"))
                        .monospace()
                        .strong()
                        .color(egui::Color32::WHITE),
                );
                ui.label(
                    egui::RichText::new(format!("Public Key: {}...", &my_pub[..32]))
                        .small()
                        .monospace()
                        .color(egui::Color32::from_rgb(140, 155, 175)),
                );
                ui.label(
                    egui::RichText::new(
                        "All remote setting changes (Receive/Send switching, DAC, volume, buffer, .flac recording) require an Ed25519 signature from a trusted device. Works even when this window is minimized in the background.",
                    )
                    .small()
                    .color(egui::Color32::from_rgb(155, 170, 190)),
                );
            });

        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .rounding(8.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!("Trusted Devices ({})", trusted.len()))
                        .strong()
                        .color(egui::Color32::from_rgb(210, 220, 235)),
                );
                if trusted.is_empty() {
                    ui.label(
                        egui::RichText::new(
                            "No trusted devices yet. On your phone, tap 'Request Trust on PC (Pair Ed25519)' and click TRUST on the banner above.",
                        )
                        .small()
                        .color(egui::Color32::from_rgb(150, 165, 180)),
                    );
                } else {
                    for peer in trusted {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{}   [{}]",
                                    peer.name, peer.fingerprint
                                ))
                                .monospace()
                                .color(egui::Color32::WHITE),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button("Revoke Trust").clicked() {
                                        self.ctrl.trust.lock().untrust_peer(&peer.pubkey_hex);
                                        self.status_msg =
                                            format!("Revoked trusted device: {}", peer.name);
                                    }
                                },
                            );
                        });
                    }
                }
            });
    }
}

fn draw_vu_bar(ui: &mut egui::Ui, label: &str, level: f32) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).monospace().strong());
        // Perceptual dB scale (-54 dB .. 0 dB) so normal speech & music levels display accurately
        let fill_frac = if level <= 0.0005 {
            0.0
        } else {
            ((20.0 * level.log10() + 54.0) / 54.0).clamp(0.0, 1.0)
        };
        let color = if level > 0.92 {
            egui::Color32::from_rgb(245, 70, 70)
        } else if level > 0.55 {
            egui::Color32::from_rgb(245, 190, 50)
        } else {
            egui::Color32::from_rgb(60, 215, 120)
        };
        let bar = egui::ProgressBar::new(fill_frac)
            .desired_height(10.0)
            .fill(color);
        ui.add(bar);
    });
}
