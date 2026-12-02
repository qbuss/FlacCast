//! Low-latency WASAPI audio output using the stateful Hermite cubic drift-compensating
//! jitter buffer (zero dropped samples across callbacks at any DAC sample rate!).

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Device, SampleFormat, SampleRate, Stream, StreamConfig};
use flaccast_core::jitter::AudioJitterBuffer;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

pub struct OutputState {
    pub jitter: Mutex<AudioJitterBuffer>,
    pub gain_bits: AtomicU32,
    pub muted: AtomicBool,
    pub peak_l_bits: AtomicU32,
    pub peak_r_bits: AtomicU32,
    pub active_dac_sr: AtomicU32,
}

impl OutputState {
    pub fn new(target_latency_ms: f32) -> Self {
        Self {
            jitter: Mutex::new(AudioJitterBuffer::new(48000, 2, target_latency_ms)),
            gain_bits: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            peak_l_bits: AtomicU32::new(0.0f32.to_bits()),
            peak_r_bits: AtomicU32::new(0.0f32.to_bits()),
            active_dac_sr: AtomicU32::new(48000),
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

pub struct AudioOutput {
    _stream: Stream,
    pub device_name: String,
    pub device_sample_rate: u32,
}

pub fn list_output_devices() -> Vec<String> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().and_then(|d| d.name().ok());

    let mut names = Vec::new();
    if let Ok(devs) = host.output_devices() {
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

fn find_device(name: Option<&str>) -> Result<Device, String> {
    let host = cpal::default_host();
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
        .ok_or_else(|| "Nie znaleziono urządzenia wyjściowego audio".to_string())
}

impl AudioOutput {
    pub fn open(device_name: Option<&str>, state: Arc<OutputState>) -> Result<Self, String> {
        let device = find_device(device_name)?;
        let actual_name = device.name().unwrap_or_else(|_| "Domyślne audio".to_string());

        let default_cfg = device
            .default_output_config()
            .map_err(|e| format!("Błąd konfiguracji audio: {e}"))?;

        let sample_format = default_cfg.sample_format();
        let channels = default_cfg.channels();
        let default_sr = default_cfg.sample_rate().0;
        let preferred_sr = select_best_sample_rate(&device, default_sr);

        // Try 1: 48 kHz + default WASAPI buffer (cleanest & most stable in WASAPI Shared Mode!)
        // Try 2: Device's exact Windows default sample rate (e.g. 96/192 kHz on audiophile USB DACs)
        //        — our stateful Hermite cubic resampler handles any SR cleanly with zero clicks!
        let (stream, actual_sr) = {
            let cfg_pref = StreamConfig {
                channels,
                sample_rate: SampleRate(preferred_sr),
                buffer_size: BufferSize::Default,
            };
            match build_stream(&device, sample_format, &cfg_pref, state.clone()) {
                Ok(s) => (s, preferred_sr),
                Err(_) => {
                    let cfg_def = StreamConfig {
                        channels,
                        sample_rate: SampleRate(default_sr),
                        buffer_size: BufferSize::Default,
                    };
                    let s = build_stream(&device, sample_format, &cfg_def, state.clone())?;
                    (s, default_sr)
                }
            }
        };

        stream
            .play()
            .map_err(|e| format!("Nie udało się uruchomić strumienia audio: {e}"))?;

        state.active_dac_sr.store(actual_sr, Ordering::Relaxed);

        Ok(Self {
            _stream: stream,
            device_name: actual_name,
            device_sample_rate: actual_sr,
        })
    }
}

fn select_best_sample_rate(device: &Device, default_sr: u32) -> u32 {
    if default_sr == 48000 {
        return 48000;
    }
    if let Ok(configs) = device.supported_output_configs() {
        for cfg in configs {
            if cfg.min_sample_rate().0 <= 48000 && cfg.max_sample_rate().0 >= 48000 {
                return 48000;
            }
        }
    }
    default_sr
}

fn apply_gain_and_meter(buf: &mut [f32], channels: usize, state: &OutputState) {
    let muted = state.muted.load(Ordering::Relaxed);
    let gain = if muted { 0.0 } else { state.gain() };

    let mut max_l = 0.0f32;
    let mut max_r = 0.0f32;

    if channels == 1 {
        for s in buf.iter_mut() {
            *s = (*s * gain).clamp(-1.0, 1.0);
            let a = s.abs();
            if a > max_l {
                max_l = a;
            }
        }
        max_r = max_l;
    } else {
        for frame in buf.chunks_exact_mut(channels) {
            for s in frame.iter_mut() {
                *s = (*s * gain).clamp(-1.0, 1.0);
            }
            let al = frame[0].abs();
            let ar = frame[1].abs();
            if al > max_l {
                max_l = al;
            }
            if ar > max_r {
                max_r = ar;
            }
        }
    }

    let prev_l = f32::from_bits(state.peak_l_bits.load(Ordering::Relaxed));
    let prev_r = f32::from_bits(state.peak_r_bits.load(Ordering::Relaxed));
    let new_l = max_l.max(prev_l * 0.88);
    let new_r = max_r.max(prev_r * 0.88);
    state.peak_l_bits.store(new_l.to_bits(), Ordering::Relaxed);
    state.peak_r_bits.store(new_r.to_bits(), Ordering::Relaxed);
}

fn build_stream(
    device: &Device,
    format: SampleFormat,
    config: &StreamConfig,
    state: Arc<OutputState>,
) -> Result<Stream, String> {
    let channels = config.channels as usize;
    let dev_sr = config.sample_rate.0;
    let err_fn = |err| eprintln!("WASAPI audio stream error: {err}");

    match format {
        SampleFormat::F32 => device
            .build_output_stream(
                config,
                move |data: &mut [f32], _| {
                    state
                        .jitter
                        .lock()
                        .pop_output_f32_resampled(data, channels, dev_sr);
                    apply_gain_and_meter(data, channels, &state);
                },
                err_fn,
                None,
            )
            .map_err(|e| e.to_string()),
        SampleFormat::I16 => {
            let mut scratch = Vec::<f32>::new();
            device
                .build_output_stream(
                    config,
                    move |data: &mut [i16], _| {
                        scratch.resize(data.len(), 0.0);
                        state
                            .jitter
                            .lock()
                            .pop_output_f32_resampled(&mut scratch, channels, dev_sr);
                        apply_gain_and_meter(&mut scratch, channels, &state);
                        for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                            *dst = (src * 32767.0) as i16;
                        }
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| e.to_string())
        }
        SampleFormat::U16 => {
            let mut scratch = Vec::<f32>::new();
            device
                .build_output_stream(
                    config,
                    move |data: &mut [u16], _| {
                        scratch.resize(data.len(), 0.0);
                        state
                            .jitter
                            .lock()
                            .pop_output_f32_resampled(&mut scratch, channels, dev_sr);
                        apply_gain_and_meter(&mut scratch, channels, &state);
                        for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                            *dst = ((src * 0.5 + 0.5) * 65535.0) as u16;
                        }
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| e.to_string())
        }
        other => Err(format!("Nieobsługiwany format próbek: {other:?}")),
    }
}
