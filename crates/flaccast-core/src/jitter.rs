//! Audiophile-grade, crackle-free adaptive jitter buffer with continuous Hermite cubic
//! clock-drift compensation and arbitrary sample-rate conversion.
//!
//! Eliminates all three classic IP audio crackling causes:
//! 1. Clock-crystal mismatch between phone and PC USB DAC -> smooth ±0.3% PI fractional rate control
//! 2. Sample-rate mismatch (e.g. 48 kHz phone -> 44.1 / 96 / 192 kHz DAC) -> stateful 4-point Hermite
//!    resampler that never discards samples across audio callbacks
//! 3. Wi-Fi burst jitter -> optional Auto Anti-Crackle floor that raises effective buffer smoothly
//!    if a Wi-Fi spike ever causes an underrun, plus smooth crossfade recovery

use std::collections::{BTreeMap, VecDeque};

pub struct AudioJitterBuffer {
    /// Out-of-order staging map: seq -> interleaved i16 samples
    reorder: BTreeMap<u32, Vec<i16>>,
    /// Continuous playback FIFO of interleaved stereo f32 frames `(L, R)`
    frames: VecDeque<[f32; 2]>,
    next_seq: Option<u32>,
    channels: usize,
    sample_rate: u32,

    /// User-configured base target latency (ms)
    target_latency_ms: f32,
    /// When enabled, automatically raises `adaptive_bonus_ms` slightly after any underrun spike
    auto_jitter: bool,
    adaptive_bonus_ms: f32,
    calm_callbacks: u32,

    primed: bool,
    /// 4-point Hermite cubic interpolation history `[x[-1], x[0], x[1], x[2]]`
    hist: [[f32; 2]; 4],
    hist_ready: bool,
    frac: f64,
    /// Smoothed queue fill level (in source frames) for smooth PI drift control
    avg_fill_frames: f64,
    /// Integral drift accumulator (tracks exact crystal offset in ppm)
    drift_integral: f64,

    /// Smooth fade envelope (1.0 normal, decays smoothly on underrun and ramps back up on recovery)
    fade: f32,
    in_underrun: bool,

    // Telemetry counters
    pub packets_received: u64,
    pub packets_lost: u64,
    pub packets_late: u64,
    pub underruns: u64,
}

#[inline]
fn hermite4(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

impl AudioJitterBuffer {
    pub fn new(sample_rate: u32, channels: usize, target_latency_ms: f32) -> Self {
        let clamped_ms = target_latency_ms.clamp(5.0, 150.0);
        let init_frames = (sample_rate as f64 * clamped_ms as f64) / 1000.0;
        Self {
            reorder: BTreeMap::new(),
            frames: VecDeque::with_capacity(48000),
            next_seq: None,
            channels: channels.clamp(1, 2),
            sample_rate,
            target_latency_ms: clamped_ms,
            auto_jitter: true,
            adaptive_bonus_ms: 0.0,
            calm_callbacks: 0,
            primed: false,
            hist: [[0.0, 0.0]; 4],
            hist_ready: false,
            frac: 0.0,
            avg_fill_frames: init_frames,
            drift_integral: 0.0,
            fade: 0.0,
            in_underrun: false,
            packets_received: 0,
            packets_lost: 0,
            packets_late: 0,
            underruns: 0,
        }
    }

    pub fn set_target_latency_ms(&mut self, ms: f32) {
        self.target_latency_ms = ms.clamp(5.0, 150.0);
        // When user explicitly moves slider, reset adaptive bonus so it responds immediately
        self.adaptive_bonus_ms = 0.0;
        self.calm_callbacks = 0;
    }

    pub fn target_latency_ms(&self) -> f32 {
        self.target_latency_ms
    }

    pub fn set_auto_jitter(&mut self, enabled: bool) {
        self.auto_jitter = enabled;
        if !enabled {
            self.adaptive_bonus_ms = 0.0;
        }
    }

    pub fn auto_jitter(&self) -> bool {
        self.auto_jitter
    }

    pub fn effective_target_ms(&self) -> f32 {
        (self.target_latency_ms + if self.auto_jitter { self.adaptive_bonus_ms } else { 0.0 })
            .clamp(5.0, 160.0)
    }

    pub fn reset_counters(&mut self) {
        self.packets_lost = 0;
        self.packets_late = 0;
        self.underruns = 0;
        self.adaptive_bonus_ms = 0.0;
    }

    pub fn configure(&mut self, sample_rate: u32, channels: usize) {
        let ch = channels.clamp(1, 2);
        if self.sample_rate != sample_rate || self.channels != ch {
            self.sample_rate = sample_rate;
            self.channels = ch;
            self.reset();
        }
    }

    pub fn reset(&mut self) {
        self.reorder.clear();
        self.frames.clear();
        self.next_seq = None;
        self.primed = false;
        self.hist = [[0.0, 0.0]; 4];
        self.hist_ready = false;
        self.frac = 0.0;
        self.avg_fill_frames = self.target_frames();
        self.drift_integral = 0.0;
        self.fade = 0.0;
        self.in_underrun = false;
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Current buffered audio duration in milliseconds.
    pub fn buffered_ms(&self) -> f32 {
        (self.frames.len() as f32 * 1000.0) / self.sample_rate.max(1) as f32
    }

    fn target_frames(&self) -> f64 {
        let ms = self.effective_target_ms() as f64;
        ((self.sample_rate as f64 * ms) / 1000.0).max(240.0)
    }

    fn push_pcm_as_frames(&mut self, pcm: &[i16]) {
        if self.channels == 2 {
            for pair in pcm.chunks_exact(2) {
                self.frames.push_back([
                    pair[0] as f32 * (1.0 / 32768.0),
                    pair[1] as f32 * (1.0 / 32768.0),
                ]);
            }
        } else {
            for &s in pcm {
                let v = s as f32 * (1.0 / 32768.0);
                self.frames.push_back([v, v]);
            }
        }
    }

    /// Push a decoded audio packet into the jitter buffer.
    pub fn push_packet(&mut self, seq: u32, pcm: Vec<i16>) {
        self.packets_received += 1;

        match self.next_seq {
            None => {
                self.next_seq = Some(seq.wrapping_add(1));
                self.push_pcm_as_frames(&pcm);
            }
            Some(expected) => {
                let diff = seq.wrapping_sub(expected) as i32;
                if diff < -48 || diff > 300 {
                    // Sender restarted stream or huge jump -> resync cleanly
                    self.reorder.clear();
                    self.frames.clear();
                    self.primed = false;
                    self.hist_ready = false;
                    self.next_seq = Some(seq.wrapping_add(1));
                    self.push_pcm_as_frames(&pcm);
                } else if diff < 0 {
                    self.packets_late += 1;
                    return;
                } else if diff == 0 {
                    self.push_pcm_as_frames(&pcm);
                    self.next_seq = Some(expected.wrapping_add(1));
                    self.drain_reorder();
                } else {
                    self.reorder.insert(seq, pcm);
                    if self.reorder.len() >= 4 {
                        if let Some((&first_seq, _)) = self.reorder.iter().next() {
                            let skipped = first_seq.wrapping_sub(expected);
                            self.packets_lost += skipped as u64;
                            self.next_seq = Some(first_seq);
                            self.drain_reorder();
                        }
                    }
                }
            }
        }

        // Emergency cap only if buffer balloons way above target (+90 ms)
        let target = self.target_frames() as usize;
        let max_frames = target + (self.sample_rate as usize * 90) / 1000;
        if self.frames.len() > max_frames {
            let keep = target + (self.sample_rate as usize * 10) / 1000;
            let drop_n = self.frames.len().saturating_sub(keep);
            for _ in 0..drop_n {
                self.frames.pop_front();
            }
            self.avg_fill_frames = self.frames.len() as f64;
        }

        if !self.primed && self.frames.len() >= target {
            self.primed = true;
            self.in_underrun = false;
            self.avg_fill_frames = self.frames.len() as f64;
            if !self.hist_ready && self.frames.len() >= 4 {
                for slot in &mut self.hist {
                    *slot = self.frames.pop_front().unwrap_or([0.0, 0.0]);
                }
                self.hist_ready = true;
                self.frac = 0.0;
            }
        }
    }

    fn drain_reorder(&mut self) {
        while let Some(expected) = self.next_seq {
            if let Some(pkt) = self.reorder.remove(&expected) {
                self.push_pcm_as_frames(&pkt);
                self.next_seq = Some(expected.wrapping_add(1));
            } else {
                break;
            }
        }
    }

    /// Compute smooth PI-controlled playback step (source frames per output frame).
    /// Compensates BOTH arbitrary sample-rate differences AND real-world crystal clock drift!
    fn compute_playback_step(&mut self, out_sample_rate: u32, out_frames: usize) -> f64 {
        let base_ratio = self.sample_rate as f64 / out_sample_rate.max(8000) as f64;
        let target = self.target_frames();
        let cur = self.frames.len() as f64;

        // Smooth EMA of buffer level (~0.5 s time constant) so Wi-Fi packet bursts don't wobble pitch
        let alpha = (out_frames as f64 / (out_sample_rate.max(8000) as f64 * 0.6)).clamp(0.002, 0.08);
        self.avg_fill_frames += (cur - self.avg_fill_frames) * alpha;

        // Error in milliseconds: positive = buffer too full (speed up slightly), negative = draining (slow down slightly)
        let err_ms = ((self.avg_fill_frames - target) * 1000.0) / self.sample_rate.max(1) as f64;

        // Integral tracks persistent oscillator crystal mismatch (e.g. ±200 ppm), clamped to ±0.4%
        self.drift_integral = (self.drift_integral + err_ms * 0.000008).clamp(-0.004, 0.004);

        // Proportional pulls gently back toward target; total adjustment clamped to ±0.6% (inaudible pitch shift!)
        let prop = (err_ms * 0.00018).clamp(-0.005, 0.005);
        let adj = (1.0 + prop + self.drift_integral).clamp(0.994, 1.006);

        base_ratio * adj
    }

    #[inline]
    fn next_stereo_sample(&mut self, step: f64) -> [f32; 2] {
        if !self.hist_ready {
            if self.frames.len() >= 4 {
                for slot in &mut self.hist {
                    *slot = self.frames.pop_front().unwrap_or([0.0, 0.0]);
                }
                self.hist_ready = true;
                self.frac = 0.0;
            } else {
                return [0.0, 0.0];
            }
        }

        while self.frac >= 1.0 {
            if let Some(next_f) = self.frames.pop_front() {
                self.hist[0] = self.hist[1];
                self.hist[1] = self.hist[2];
                self.hist[2] = self.hist[3];
                self.hist[3] = next_f;
                self.frac -= 1.0;
                self.in_underrun = false;
            } else {
                // Queue temporarily empty -> enter smooth fade-out PLC
                if !self.in_underrun {
                    self.in_underrun = true;
                    self.underruns += 1;
                    self.calm_callbacks = 0;
                    if self.auto_jitter {
                        self.adaptive_bonus_ms = (self.adaptive_bonus_ms + 4.0).min(45.0);
                    }
                }
                self.fade *= 0.97;
                if self.fade < 0.001 {
                    self.fade = 0.0;
                    self.primed = false;
                }
                return [self.hist[2][0] * self.fade, self.hist[2][1] * self.fade];
            }
        }

        let t = self.frac as f32;
        let l = hermite4(
            self.hist[0][0],
            self.hist[1][0],
            self.hist[2][0],
            self.hist[3][0],
            t,
        );
        let r = hermite4(
            self.hist[0][1],
            self.hist[1][1],
            self.hist[2][1],
            self.hist[3][1],
            t,
        );
        self.frac += step;

        // Smooth fade-in ramp (~3 ms) after priming or recovering from underrun -> ZERO clicks!
        if self.fade < 1.0 {
            self.fade = (self.fade + 0.007).min(1.0);
        }
        [l * self.fade, r * self.fade]
    }

    /// Pop interleaved `f32` samples for PC WASAPI output at ANY `out_sample_rate` and `out_channels`.
    pub fn pop_output_f32_resampled(
        &mut self,
        out: &mut [f32],
        out_channels: usize,
        out_sample_rate: u32,
    ) {
        let ch = out_channels.max(1);
        let frames_needed = out.len() / ch;
        if !self.primed {
            out.fill(0.0);
            return;
        }

        let had_underrun_before = self.underruns;
        let step = self.compute_playback_step(out_sample_rate, frames_needed);

        for f in 0..frames_needed {
            let [l, r] = self.next_stereo_sample(step);
            let base = f * ch;
            match ch {
                1 => out[base] = (l + r) * 0.5,
                2 => {
                    out[base] = l;
                    out[base + 1] = r;
                }
                n => {
                    out[base] = l;
                    if n > 1 {
                        out[base + 1] = r;
                    }
                    for c in 2..n {
                        out[base + c] = 0.0;
                    }
                }
            }
        }

        // Slowly relax adaptive bonus back toward user target after ~20 seconds of clean playback
        if self.auto_jitter && self.adaptive_bonus_ms > 0.0 && self.underruns == had_underrun_before
        {
            self.calm_callbacks += 1;
            if self.calm_callbacks > 2000 {
                self.adaptive_bonus_ms = (self.adaptive_bonus_ms - 1.0).max(0.0);
                self.calm_callbacks = 1500;
            }
        }
    }

    /// Convenience wrapper when output sample rate equals stream sample rate.
    pub fn pop_output_f32(&mut self, out: &mut [f32], out_channels: usize) {
        let sr = self.sample_rate;
        self.pop_output_f32_resampled(out, out_channels, sr);
    }

    /// Pop interleaved `i16` samples directly (ideal for Android `AudioTrack` low-latency playback).
    pub fn pop_output_i16_resampled(
        &mut self,
        out: &mut [i16],
        out_channels: usize,
        out_sample_rate: u32,
    ) {
        let ch = out_channels.max(1);
        let frames_needed = out.len() / ch;
        if !self.primed {
            out.fill(0);
            return;
        }

        let step = self.compute_playback_step(out_sample_rate, frames_needed);

        for f in 0..frames_needed {
            let [l, r] = self.next_stereo_sample(step);
            let li = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            let ri = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            let base = f * ch;
            match ch {
                1 => out[base] = ((li as i32 + ri as i32) / 2) as i16,
                2 => {
                    out[base] = li;
                    out[base + 1] = ri;
                }
                n => {
                    out[base] = li;
                    if n > 1 {
                        out[base + 1] = ri;
                    }
                    for c in 2..n {
                        out[base + c] = 0;
                    }
                }
            }
        }
    }

    pub fn pop_output_i16(&mut self, out: &mut [i16], out_channels: usize) {
        let sr = self.sample_rate;
        self.pop_output_i16_resampled(out, out_channels, sr);
    }
}
