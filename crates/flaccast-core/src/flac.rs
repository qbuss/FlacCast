//! Zero-lookahead, RFC 9639-compliant lossless FLAC frame encoder, decoder, and `.flac` file writer.
//!
//! Designed for ultra-low-latency streaming (e.g. 256 samples = 5.33 ms @ 48 kHz) where every
//! single UDP packet carries one standalone, self-contained standard FLAC frame.

use md5::{Digest, Md5};
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlacError {
    InvalidSync,
    HeaderCrcMismatch,
    FrameCrcMismatch,
    UnexpectedEof,
    UnsupportedFormat(&'static str),
    CorruptData(&'static str),
}

impl std::fmt::Display for FlacError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSync => write!(f, "invalid FLAC sync code"),
            Self::HeaderCrcMismatch => write!(f, "FLAC frame header CRC-8 mismatch"),
            Self::FrameCrcMismatch => write!(f, "FLAC frame footer CRC-16 mismatch"),
            Self::UnexpectedEof => write!(f, "unexpected end of FLAC frame"),
            Self::UnsupportedFormat(s) => write!(f, "unsupported FLAC feature: {s}"),
            Self::CorruptData(s) => write!(f, "corrupt FLAC data: {s}"),
        }
    }
}

impl std::error::Error for FlacError {}

// ---------------------------------------------------------------------------
// CRC-8 (poly 0x07) and CRC-16 (poly 0x8005) per RFC 9639
// ---------------------------------------------------------------------------

const CRC8_TABLE: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u8;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x80) != 0 {
                crc = (crc << 1) ^ 0x07;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

const CRC16_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x8005;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

#[inline]
pub fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc = CRC8_TABLE[(crc ^ b) as usize];
    }
    crc
}

#[inline]
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc = (crc << 8) ^ CRC16_TABLE[((crc >> 8) as u8 ^ b) as usize];
    }
    crc
}

// ---------------------------------------------------------------------------
// Bitstream Writer & Reader (MSB-first)
// ---------------------------------------------------------------------------

struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    acc: u64,
    bits: u32,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u64, count: u32) {
        if count == 0 {
            return;
        }
        let mask = if count == 64 {
            u64::MAX
        } else {
            (1u64 << count) - 1
        };
        let v = value & mask;
        if self.bits + count <= 64 {
            self.acc = (self.acc << count) | v;
            self.bits += count;
            self.flush_bytes();
        } else {
            let split = 64 - self.bits;
            self.acc = (self.acc << split) | (v >> (count - split));
            self.bits = 64;
            self.flush_bytes();
            let rem = count - split;
            self.acc = v & ((1u64 << rem) - 1);
            self.bits = rem;
            self.flush_bytes();
        }
    }

    #[inline]
    fn write_signed(&mut self, value: i32, bits: u32) {
        self.write_bits(value as i64 as u64, bits);
    }

    #[inline]
    fn write_unary_zeros_then_one(&mut self, mut zeros: u32) {
        while zeros >= 32 {
            self.write_bits(0, 32);
            zeros -= 32;
        }
        self.write_bits(1, zeros + 1);
    }

    #[inline]
    fn flush_bytes(&mut self) {
        while self.bits >= 8 {
            self.bits -= 8;
            self.out.push((self.acc >> self.bits) as u8);
        }
        if self.bits == 0 {
            self.acc = 0;
        } else {
            self.acc &= (1u64 << self.bits) - 1;
        }
    }

    fn pad_to_byte(&mut self) {
        if self.bits > 0 {
            let rem = 8 - self.bits;
            self.write_bits(0, rem);
        }
    }

    fn write_utf8_u32(&mut self, val: u32) {
        debug_assert_eq!(self.bits, 0);
        let v = val & 0x7FFF_FFFF;
        if v < 0x80 {
            self.out.push(v as u8);
        } else if v < 0x800 {
            self.out.push(0xC0 | ((v >> 6) as u8));
            self.out.push(0x80 | ((v & 0x3F) as u8));
        } else if v < 0x10000 {
            self.out.push(0xE0 | ((v >> 12) as u8));
            self.out.push(0x80 | (((v >> 6) & 0x3F) as u8));
            self.out.push(0x80 | ((v & 0x3F) as u8));
        } else if v < 0x20_0000 {
            self.out.push(0xF0 | ((v >> 18) as u8));
            self.out.push(0x80 | (((v >> 12) & 0x3F) as u8));
            self.out.push(0x80 | (((v >> 6) & 0x3F) as u8));
            self.out.push(0x80 | ((v & 0x3F) as u8));
        } else if v < 0x400_0000 {
            self.out.push(0xF8 | ((v >> 24) as u8));
            self.out.push(0x80 | (((v >> 18) & 0x3F) as u8));
            self.out.push(0x80 | (((v >> 12) & 0x3F) as u8));
            self.out.push(0x80 | (((v >> 6) & 0x3F) as u8));
            self.out.push(0x80 | ((v & 0x3F) as u8));
        } else {
            self.out.push(0xFC | ((v >> 30) as u8));
            self.out.push(0x80 | (((v >> 24) & 0x3F) as u8));
            self.out.push(0x80 | (((v >> 18) & 0x3F) as u8));
            self.out.push(0x80 | (((v >> 12) & 0x3F) as u8));
            self.out.push(0x80 | (((v >> 6) & 0x3F) as u8));
            self.out.push(0x80 | ((v & 0x3F) as u8));
        }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_pos: u32, // 0..8, bits already consumed from data[byte_pos]
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_pos: 0,
        }
    }

    #[inline]
    fn read_bits(&mut self, mut count: u32) -> Result<u64, FlacError> {
        let mut out = 0u64;
        while count > 0 {
            if self.byte_pos >= self.data.len() {
                return Err(FlacError::UnexpectedEof);
            }
            let avail = 8 - self.bit_pos;
            let take = count.min(avail);
            let shift = avail - take;
            let mask = ((1u16 << take) - 1) as u8;
            let chunk = (self.data[self.byte_pos] >> shift) & mask;
            out = (out << take) | chunk as u64;
            self.bit_pos += take;
            if self.bit_pos == 8 {
                self.bit_pos = 0;
                self.byte_pos += 1;
            }
            count -= take;
        }
        Ok(out)
    }

    #[inline]
    fn read_signed(&mut self, bits: u32) -> Result<i32, FlacError> {
        let raw = self.read_bits(bits)?;
        let shift = 64 - bits;
        Ok(((raw << shift) as i64 >> shift) as i32)
    }

    #[inline]
    fn read_unary_zeros(&mut self) -> Result<u32, FlacError> {
        let mut zeros = 0u32;
        loop {
            if self.byte_pos >= self.data.len() {
                return Err(FlacError::UnexpectedEof);
            }
            let cur = self.data[self.byte_pos] << self.bit_pos;
            if cur == 0 {
                zeros += 8 - self.bit_pos;
                self.bit_pos = 0;
                self.byte_pos += 1;
            } else {
                let lz = cur.leading_zeros();
                zeros += lz;
                self.bit_pos += lz + 1;
                if self.bit_pos == 8 {
                    self.bit_pos = 0;
                    self.byte_pos += 1;
                }
                return Ok(zeros);
            }
        }
    }

    fn align_to_byte(&mut self) {
        if self.bit_pos > 0 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
    }

    fn read_byte(&mut self) -> Result<u8, FlacError> {
        debug_assert_eq!(self.bit_pos, 0);
        if self.byte_pos >= self.data.len() {
            return Err(FlacError::UnexpectedEof);
        }
        let b = self.data[self.byte_pos];
        self.byte_pos += 1;
        Ok(b)
    }

    fn read_utf8_u64(&mut self) -> Result<u64, FlacError> {
        let first = self.read_byte()?;
        if (first & 0x80) == 0 {
            return Ok(first as u64);
        }
        let leading_ones = first.leading_ones();
        if !(2..=7).contains(&leading_ones) {
            return Err(FlacError::CorruptData("invalid UTF-8 coded frame number"));
        }
        let mask = if leading_ones == 7 {
            0
        } else {
            (1u8 << (7 - leading_ones)) - 1
        };
        let mut val = (first & mask) as u64;
        for _ in 1..leading_ones {
            let cont = self.read_byte()?;
            if (cont & 0xC0) != 0x80 {
                return Err(FlacError::CorruptData("invalid UTF-8 continuation byte"));
            }
            val = (val << 6) | (cont & 0x3F) as u64;
        }
        Ok(val)
    }
}

// ---------------------------------------------------------------------------
// Zigzag signed <-> unsigned folding (FLAC Rice residual mapping)
// ---------------------------------------------------------------------------

#[inline]
fn fold_signed(r: i32) -> u32 {
    if r >= 0 {
        (r as u32) << 1
    } else {
        (((-r) as u32) << 1) - 1
    }
}

#[inline]
fn unfold_unsigned(u: u32) -> i32 {
    if (u & 1) == 0 {
        (u >> 1) as i32
    } else {
        -(((u >> 1) + 1) as i32)
    }
}

// ---------------------------------------------------------------------------
// Fixed Predictor (orders 0..=4) + Adaptive Partitioned Rice Encoder
// ---------------------------------------------------------------------------

#[inline]
fn compute_fixed_residuals(samples: &[i32], order: usize, out: &mut Vec<i32>) {
    out.clear();
    let n = samples.len();
    out.reserve(n - order);
    match order {
        0 => out.extend_from_slice(samples),
        1 => {
            for i in 1..n {
                out.push(samples[i] - samples[i - 1]);
            }
        }
        2 => {
            for i in 2..n {
                let pred = 2 * samples[i - 1] - samples[i - 2];
                out.push(samples[i] - pred);
            }
        }
        3 => {
            for i in 3..n {
                let pred = 3 * samples[i - 1] - 3 * samples[i - 2] + samples[i - 3];
                out.push(samples[i] - pred);
            }
        }
        4 => {
            for i in 4..n {
                let pred = 4 * samples[i - 1] - 6 * samples[i - 2] + 4 * samples[i - 3]
                    - samples[i - 4];
                out.push(samples[i] - pred);
            }
        }
        _ => unreachable!(),
    }
}

#[derive(Clone, Copy)]
struct PartitionPlan {
    param: u32,
    bit_cost: usize,
}

fn best_rice_param(residuals: &[i32], is_rice2: bool) -> PartitionPlan {
    let max_k: u32 = if is_rice2 { 30 } else { 14 };
    let header_bits = if is_rice2 { 5 } else { 4 };
    if residuals.is_empty() {
        return PartitionPlan {
            param: 0,
            bit_cost: header_bits,
        };
    }

    let mut sum: u64 = 0;
    for &r in residuals {
        sum += fold_signed(r) as u64;
    }
    let avg = sum / (residuals.len() as u64);
    let est_k = if avg == 0 {
        0
    } else {
        (63 - avg.leading_zeros()).min(max_k)
    };

    // Test est_k - 1, est_k, est_k + 1 for exact minimum bit count
    let k_lo = est_k.saturating_sub(1);
    let k_hi = (est_k + 1).min(max_k);

    let mut best_k = est_k;
    let mut best_bits = usize::MAX;

    for k in k_lo..=k_hi {
        let mut bits = header_bits;
        let mut overflow = false;
        for &r in residuals {
            let u = fold_signed(r);
            let q = (u >> k) as usize;
            if q > 2048 {
                overflow = true;
                break;
            }
            bits += q + 1 + k as usize;
        }
        if !overflow && bits < best_bits {
            best_bits = bits;
            best_k = k;
        }
    }

    PartitionPlan {
        param: best_k,
        bit_cost: best_bits,
    }
}

struct SubframePlan {
    order: usize,
    partition_order: u32,
    use_rice2: bool,
    params: [u32; 8],
    total_bits: usize,
}

fn find_best_fixed_plan(samples: &[i32], bps: u32, scratch_res: &mut Vec<i32>) -> Option<SubframePlan> {
    let n = samples.len();
    let verbatim_bits = 8 + n * bps as usize;
    let mut best: Option<SubframePlan> = None;
    let mut best_bits = verbatim_bits;

    let max_order = 4.min(n.saturating_sub(1));
    let mut best_order = 0usize;
    let mut best_l1 = u64::MAX;
    for order in 0..=max_order {
        compute_fixed_residuals(samples, order, scratch_res);
        let l1: u64 = scratch_res.iter().map(|&r| r.unsigned_abs() as u64).sum();
        if l1 < best_l1 {
            best_l1 = l1;
            best_order = order;
        }
    }

    // Evaluate best_order and also order 1/2 if different (super fast for 256 samples)
    let mut orders_to_try = [best_order, 1.min(max_order), 2.min(max_order)];
    orders_to_try.sort_unstable();

    let mut prev_order = usize::MAX;
    for &order in &orders_to_try {
        if order == prev_order {
            continue;
        }
        prev_order = order;
        compute_fixed_residuals(samples, order, scratch_res);

        // Try partition orders 0, 1, 2 (up to 4 partitions)
        for p_order in 0u32..=2 {
            let num_parts = 1usize << p_order;
            if n % num_parts != 0 {
                continue;
            }
            let part_len = n / num_parts;
            if part_len <= order {
                continue;
            }

            // Try RICE (4-bit) first; if any partition overflows, try RICE2 (5-bit)
            for &use_rice2 in &[false, true] {
                let mut params = [0u32; 8];
                let mut bits = 8 + order * bps as usize + 6; // subframe hdr + warmup + coding method(2)+porder(4)
                let mut offset = 0usize;
                let mut valid = true;

                for p in 0..num_parts {
                    let count = if p == 0 { part_len - order } else { part_len };
                    let slice = &scratch_res[offset..offset + count];
                    offset += count;
                    let plan = best_rice_param(slice, use_rice2);
                    if plan.bit_cost == usize::MAX {
                        valid = false;
                        break;
                    }
                    params[p] = plan.param;
                    bits += plan.bit_cost;
                }

                if valid && bits < best_bits {
                    best_bits = bits;
                    best = Some(SubframePlan {
                        order,
                        partition_order: p_order,
                        use_rice2,
                        params,
                        total_bits: bits,
                    });
                }
                if valid && !use_rice2 {
                    // RICE worked without overflow; RICE2 only adds 1 bit per partition
                    break;
                }
            }
        }
    }

    best
}

fn encode_subframe(
    bw: &mut BitWriter<'_>,
    samples: &[i32],
    bps: u32,
    scratch_res: &mut Vec<i32>,
) {
    let n = samples.len();
    debug_assert!(n > 0);

    // 1. CONSTANT subframe check (great for silence / digital zero!)
    let first = samples[0];
    if samples.iter().all(|&s| s == first) {
        bw.write_bits(0, 1); // zero pad
        bw.write_bits(0, 6); // CONSTANT
        bw.write_bits(0, 1); // no wasted bits
        bw.write_signed(first, bps);
        return;
    }

    // 2. FIXED predictor + Rice
    if let Some(plan) = find_best_fixed_plan(samples, bps, scratch_res) {
        compute_fixed_residuals(samples, plan.order, scratch_res);
        bw.write_bits(0, 1); // zero pad
        bw.write_bits(8 + plan.order as u64, 6); // FIXED(order)
        bw.write_bits(0, 1); // no wasted bits

        // Warmup samples
        for &s in &samples[..plan.order] {
            bw.write_signed(s, bps);
        }

        // Residual coding method (0 = RICE, 1 = RICE2) + 4-bit partition order
        bw.write_bits(if plan.use_rice2 { 1 } else { 0 }, 2);
        bw.write_bits(plan.partition_order as u64, 4);

        let num_parts = 1usize << plan.partition_order;
        let part_len = n / num_parts;
        let param_bits = if plan.use_rice2 { 5 } else { 4 };
        let mut offset = 0usize;

        for p in 0..num_parts {
            let k = plan.params[p];
            bw.write_bits(k as u64, param_bits);
            let count = if p == 0 {
                part_len - plan.order
            } else {
                part_len
            };
            let mask = if k == 0 { 0 } else { (1u32 << k) - 1 };
            for &r in &scratch_res[offset..offset + count] {
                let u = fold_signed(r);
                let q = u >> k;
                bw.write_unary_zeros_then_one(q);
                if k > 0 {
                    bw.write_bits((u & mask) as u64, k);
                }
            }
            offset += count;
        }
        let _ = plan.total_bits;
        return;
    }

    // 3. Fallback: VERBATIM subframe (guaranteed bounded size!)
    bw.write_bits(0, 1); // zero pad
    bw.write_bits(1, 6); // VERBATIM
    bw.write_bits(0, 1); // no wasted bits
    for &s in samples {
        bw.write_signed(s, bps);
    }
}

// ---------------------------------------------------------------------------
// Public Single-Frame Encoder (reusable scratch buffers -> zero heap allocs!)
// ---------------------------------------------------------------------------

pub struct FlacFrameEncoder {
    ch0: Vec<i32>,
    ch1: Vec<i32>,
    mid: Vec<i32>,
    side: Vec<i32>,
    scratch_res: Vec<i32>,
    alt_buf: Vec<u8>,
}

impl Default for FlacFrameEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FlacFrameEncoder {
    pub fn new() -> Self {
        Self {
            ch0: Vec::with_capacity(512),
            ch1: Vec::with_capacity(512),
            mid: Vec::with_capacity(512),
            side: Vec::with_capacity(512),
            scratch_res: Vec::with_capacity(512),
            alt_buf: Vec::with_capacity(1400),
        }
    }

    /// Encode one interleaved 16-bit PCM block into a standalone, RFC 9639-compliant FLAC frame.
    ///
    /// - `pcm`: interleaved signed 16-bit samples (`block_size * channels` elements)
    /// - `channels`: 1 (mono) or 2 (stereo)
    /// - `sample_rate`: e.g. 48000 or 44100
    /// - `frame_number`: sequential frame index (0, 1, 2, ...)
    /// - `out`: cleared and populated with the encoded FLAC frame bytes
    pub fn encode_frame(
        &mut self,
        pcm: &[i16],
        channels: u8,
        sample_rate: u32,
        frame_number: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), FlacError> {
        if channels != 1 && channels != 2 {
            return Err(FlacError::UnsupportedFormat("only mono and stereo supported"));
        }
        let ch = channels as usize;
        if pcm.is_empty() || pcm.len() % ch != 0 {
            return Err(FlacError::CorruptData("PCM length not divisible by channel count"));
        }
        let block_size = pcm.len() / ch;
        if block_size > 65536 {
            return Err(FlacError::UnsupportedFormat("block size > 65536"));
        }

        if channels == 1 {
            self.ch0.clear();
            self.ch0.extend(pcm.iter().map(|&s| s as i32));
            write_complete_frame(
                out,
                block_size,
                sample_rate,
                0, // mono
                frame_number,
                &self.ch0,
                None,
                16,
                16,
                &mut self.scratch_res,
            );
        } else {
            self.ch0.clear();
            self.ch1.clear();
            self.mid.clear();
            self.side.clear();
            for pair in pcm.chunks_exact(2) {
                let l = pair[0] as i32;
                let r = pair[1] as i32;
                self.ch0.push(l);
                self.ch1.push(r);
                self.mid.push((l + r) >> 1);
                self.side.push(l - r);
            }

            // Encode mid-side (channel_assignment = 10) into `out`
            write_complete_frame(
                out,
                block_size,
                sample_rate,
                10, // mid-side
                frame_number,
                &self.mid,
                Some(&self.side),
                16,
                17, // side channel uses bps + 1 = 17 bits
                &mut self.scratch_res,
            );

            // Also test independent L/R (channel_assignment = 1) into `alt_buf` and pick smaller!
            write_complete_frame(
                &mut self.alt_buf,
                block_size,
                sample_rate,
                1, // independent stereo
                frame_number,
                &self.ch0,
                Some(&self.ch1),
                16,
                16,
                &mut self.scratch_res,
            );

            if self.alt_buf.len() < out.len() {
                out.clear();
                out.extend_from_slice(&self.alt_buf);
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn write_complete_frame(
    out: &mut Vec<u8>,
    block_size: usize,
    sample_rate: u32,
    channel_assignment: u8,
    frame_number: u32,
    ch0: &[i32],
    ch1: Option<&[i32]>,
    bps0: u32,
    bps1: u32,
    scratch_res: &mut Vec<i32>,
) {
    out.clear();
    let mut bw = BitWriter::new(out);

    // Sync code (14 bits = 0x3FFE) + reserved(0) + blocking_strategy(0 = fixed)
    bw.write_bits(0x3FFE, 14);
    bw.write_bits(0, 1);
    bw.write_bits(0, 1);

    // Block size code (4 bits)
    let (bs_code, bs_extra) = match block_size {
        192 => (1u8, 0u8),
        256 => (8, 0),
        512 => (9, 0),
        1024 => (10, 0),
        2048 => (11, 0),
        4096 => (12, 0),
        n if n <= 256 => (6, 1),
        _ => (7, 2),
    };
    bw.write_bits(bs_code as u64, 4);

    // Sample rate code (4 bits)
    let (sr_code, sr_extra) = match sample_rate {
        8000 => (4u8, 0u8),
        16000 => (5, 0),
        22050 => (6, 0),
        24000 => (7, 0),
        32000 => (8, 0),
        44100 => (9, 0),
        48000 => (10, 0),
        96000 => (11, 0),
        sr if sr <= 65535 => (13, 1),
        _ => (14, 2),
    };
    bw.write_bits(sr_code as u64, 4);

    // Channel assignment (4 bits) + sample size (3 bits: 4 = 16-bit) + reserved (1 bit = 0)
    bw.write_bits(channel_assignment as u64, 4);
    bw.write_bits(4, 3); // 16 bps
    bw.write_bits(0, 1);

    // UTF-8 coded frame number
    bw.write_utf8_u32(frame_number);

    // Uncommon block size
    match bs_extra {
        1 => bw.write_bits((block_size - 1) as u64, 8),
        2 => bw.write_bits((block_size - 1) as u64, 16),
        _ => {}
    }

    // Uncommon sample rate
    match sr_extra {
        1 => bw.write_bits(sample_rate as u64, 16),
        2 => bw.write_bits((sample_rate / 10) as u64, 16),
        _ => {}
    }

    // Frame header CRC-8
    let hdr_crc = crc8(bw.out);
    bw.write_bits(hdr_crc as u64, 8);

    // Subframes
    encode_subframe(&mut bw, ch0, bps0, scratch_res);
    if let Some(c1) = ch1 {
        encode_subframe(&mut bw, c1, bps1, scratch_res);
    }

    // Zero-pad to byte boundary
    bw.pad_to_byte();

    // Frame footer CRC-16
    let frame_crc = crc16(bw.out);
    bw.write_bits(frame_crc as u64, 16);
}

// ---------------------------------------------------------------------------
// Public Single-Frame Decoder
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct DecodedFrameInfo {
    pub block_size: usize,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_number: u64,
}

pub struct FlacFrameDecoder {
    ch0: Vec<i32>,
    ch1: Vec<i32>,
}

impl Default for FlacFrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FlacFrameDecoder {
    pub fn new() -> Self {
        Self {
            ch0: Vec::with_capacity(512),
            ch1: Vec::with_capacity(512),
        }
    }

    /// Decode a standalone RFC 9639 FLAC frame into interleaved `i16` PCM samples (`out` is cleared).
    pub fn decode_frame(
        &mut self,
        frame: &[u8],
        out: &mut Vec<i16>,
    ) -> Result<DecodedFrameInfo, FlacError> {
        if frame.len() < 8 {
            return Err(FlacError::UnexpectedEof);
        }

        // Verify frame footer CRC-16 upfront
        let expected_crc16 = u16::from_be_bytes([frame[frame.len() - 2], frame[frame.len() - 1]]);
        let actual_crc16 = crc16(&frame[..frame.len() - 2]);
        if expected_crc16 != actual_crc16 {
            return Err(FlacError::FrameCrcMismatch);
        }

        let mut br = BitReader::new(&frame[..frame.len() - 2]);

        let sync = br.read_bits(14)?;
        if sync != 0x3FFE {
            return Err(FlacError::InvalidSync);
        }
        let reserved = br.read_bits(1)?;
        if reserved != 0 {
            return Err(FlacError::CorruptData("non-zero header reserved bit"));
        }
        let _blocking_strategy = br.read_bits(1)?;

        let bs_code = br.read_bits(4)? as u8;
        let sr_code = br.read_bits(4)? as u8;
        let ch_assign = br.read_bits(4)? as u8;
        let bps_code = br.read_bits(3)? as u8;
        let reserved2 = br.read_bits(1)?;
        if reserved2 != 0 {
            return Err(FlacError::CorruptData("non-zero sample-size reserved bit"));
        }

        let bps: u32 = match bps_code {
            1 => 8,
            2 => 12,
            4 => 16,
            5 => 20,
            6 => 24,
            _ => return Err(FlacError::UnsupportedFormat("unsupported sample bit depth")),
        };
        if bps != 16 {
            return Err(FlacError::UnsupportedFormat("only 16-bit audio supported"));
        }

        let frame_number = br.read_utf8_u64()?;

        let block_size: usize = match bs_code {
            1 => 192,
            2..=5 => 576 << (bs_code - 2),
            6 => br.read_byte()? as usize + 1,
            7 => {
                let hi = br.read_byte()? as usize;
                let lo = br.read_byte()? as usize;
                ((hi << 8) | lo) + 1
            }
            8..=15 => 256 << (bs_code - 8),
            _ => return Err(FlacError::CorruptData("invalid block size code")),
        };

        let sample_rate: u32 = match sr_code {
            1 => 88200,
            2 => 176400,
            3 => 192000,
            4 => 8000,
            5 => 16000,
            6 => 22050,
            7 => 24000,
            8 => 32000,
            9 => 44100,
            10 => 48000,
            11 => 96000,
            12 => br.read_byte()? as u32 * 1000,
            13 => {
                let hi = br.read_byte()? as u32;
                let lo = br.read_byte()? as u32;
                (hi << 8) | lo
            }
            14 => {
                let hi = br.read_byte()? as u32;
                let lo = br.read_byte()? as u32;
                ((hi << 8) | lo) * 10
            }
            _ => return Err(FlacError::CorruptData("invalid sample rate code")),
        };

        let hdr_end = br.byte_pos;
        let expected_crc8 = br.read_byte()?;
        if crc8(&frame[..hdr_end]) != expected_crc8 {
            return Err(FlacError::HeaderCrcMismatch);
        }

        let (channels, bps0, bps1) = match ch_assign {
            0 => (1u8, 16u32, 0u32),
            1 => (2, 16, 16),
            8 => (2, 16, 17), // left-side
            9 => (2, 17, 16), // right-side
            10 => (2, 16, 17), // mid-side
            _ => return Err(FlacError::UnsupportedFormat("unsupported channel assignment")),
        };

        self.ch0.clear();
        decode_subframe(&mut br, block_size, bps0, &mut self.ch0)?;
        if channels == 2 {
            self.ch1.clear();
            decode_subframe(&mut br, block_size, bps1, &mut self.ch1)?;
        }

        br.align_to_byte();

        out.clear();
        out.reserve(block_size * channels as usize);
        match ch_assign {
            0 => {
                for &s in &self.ch0 {
                    out.push(s as i16);
                }
            }
            1 => {
                for i in 0..block_size {
                    out.push(self.ch0[i] as i16);
                    out.push(self.ch1[i] as i16);
                }
            }
            8 => {
                // left-side: ch0 = L, ch1 = L - R => R = L - side
                for i in 0..block_size {
                    let l = self.ch0[i];
                    let r = l - self.ch1[i];
                    out.push(l as i16);
                    out.push(r as i16);
                }
            }
            9 => {
                // right-side: ch0 = L - R, ch1 = R => L = side + R
                for i in 0..block_size {
                    let r = self.ch1[i];
                    let l = self.ch0[i] + r;
                    out.push(l as i16);
                    out.push(r as i16);
                }
            }
            10 => {
                // mid-side: ch0 = mid, ch1 = side
                for i in 0..block_size {
                    let side = self.ch1[i];
                    let mid = (self.ch0[i] << 1) | (side & 1);
                    let l = (mid + side) >> 1;
                    let r = (mid - side) >> 1;
                    out.push(l as i16);
                    out.push(r as i16);
                }
            }
            _ => unreachable!(),
        }

        Ok(DecodedFrameInfo {
            block_size,
            sample_rate,
            channels,
            frame_number,
        })
    }
}

fn decode_subframe(
    br: &mut BitReader<'_>,
    block_size: usize,
    mut bps: u32,
    out: &mut Vec<i32>,
) -> Result<(), FlacError> {
    if br.read_bits(1)? != 0 {
        return Err(FlacError::CorruptData("non-zero subframe padding bit"));
    }
    let sf_type = br.read_bits(6)? as u8;
    let wasted_flag = br.read_bits(1)?;
    let wasted_bits = if wasted_flag != 0 {
        let w = br.read_unary_zeros()? + 1;
        bps = bps.saturating_sub(w);
        w
    } else {
        0
    };

    out.reserve(block_size);
    match sf_type {
        0 => {
            // CONSTANT
            let v = br.read_signed(bps)?;
            out.resize(block_size, v);
        }
        1 => {
            // VERBATIM
            for _ in 0..block_size {
                out.push(br.read_signed(bps)?);
            }
        }
        8..=12 => {
            // FIXED predictor
            let order = (sf_type - 8) as usize;
            if order > block_size {
                return Err(FlacError::CorruptData("fixed order > block size"));
            }
            for _ in 0..order {
                out.push(br.read_signed(bps)?);
            }
            decode_residuals(br, block_size, order, out)?;
            // Restore samples from residuals
            match order {
                0 => {}
                1 => {
                    for i in 1..block_size {
                        out[i] = out[i].wrapping_add(out[i - 1]);
                    }
                }
                2 => {
                    for i in 2..block_size {
                        let pred = 2 * out[i - 1] - out[i - 2];
                        out[i] = out[i].wrapping_add(pred);
                    }
                }
                3 => {
                    for i in 3..block_size {
                        let pred = 3 * out[i - 1] - 3 * out[i - 2] + out[i - 3];
                        out[i] = out[i].wrapping_add(pred);
                    }
                }
                4 => {
                    for i in 4..block_size {
                        let pred = 4 * out[i - 1] - 6 * out[i - 2] + 4 * out[i - 3] - out[i - 4];
                        out[i] = out[i].wrapping_add(pred);
                    }
                }
                _ => unreachable!(),
            }
        }
        32..=63 => {
            // LPC predictor
            let order = (sf_type - 31) as usize;
            if order > block_size {
                return Err(FlacError::CorruptData("LPC order > block size"));
            }
            for _ in 0..order {
                out.push(br.read_signed(bps)?);
            }
            let qlp_prec = br.read_bits(4)? as u32 + 1;
            if qlp_prec == 16 {
                return Err(FlacError::CorruptData("invalid QLP precision 16"));
            }
            let qlp_shift = br.read_signed(5)?;
            let mut coeffs = [0i64; 32];
            for c in coeffs.iter_mut().take(order) {
                *c = br.read_signed(qlp_prec)? as i64;
            }
            decode_residuals(br, block_size, order, out)?;
            for i in order..block_size {
                let mut sum = 0i64;
                for j in 0..order {
                    sum += coeffs[j] * (out[i - 1 - j] as i64);
                }
                let pred = if qlp_shift >= 0 {
                    (sum >> qlp_shift) as i32
                } else {
                    (sum << (-qlp_shift)) as i32
                };
                out[i] = out[i].wrapping_add(pred);
            }
        }
        _ => return Err(FlacError::CorruptData("reserved subframe type")),
    }

    if wasted_bits > 0 {
        for s in out.iter_mut() {
            *s <<= wasted_bits;
        }
    }
    Ok(())
}

fn decode_residuals(
    br: &mut BitReader<'_>,
    block_size: usize,
    predictor_order: usize,
    out: &mut Vec<i32>,
) -> Result<(), FlacError> {
    let coding_method = br.read_bits(2)?;
    let (param_bits, escape_code) = match coding_method {
        0 => (4u32, 15u32),
        1 => (5u32, 31u32),
        _ => return Err(FlacError::CorruptData("reserved residual coding method")),
    };
    let partition_order = br.read_bits(4)? as u32;
    let num_parts = 1usize << partition_order;
    if block_size % num_parts != 0 {
        return Err(FlacError::CorruptData("block_size not divisible by partitions"));
    }
    let part_len = block_size / num_parts;
    if part_len < predictor_order {
        return Err(FlacError::CorruptData("partition smaller than predictor order"));
    }

    for p in 0..num_parts {
        let count = if p == 0 {
            part_len - predictor_order
        } else {
            part_len
        };
        let param = br.read_bits(param_bits)? as u32;
        if param == escape_code {
            let raw_bits = br.read_bits(5)? as u32;
            for _ in 0..count {
                let v = if raw_bits == 0 {
                    0
                } else {
                    br.read_signed(raw_bits)?
                };
                out.push(v);
            }
        } else {
            for _ in 0..count {
                let q = br.read_unary_zeros()?;
                let rem = if param > 0 {
                    br.read_bits(param)? as u32
                } else {
                    0
                };
                let u = (q << param) | rem;
                out.push(unfold_unsigned(u));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Compliant `.flac` File Writer (writes STREAMINFO + frames + MD5 checksum!)
// ---------------------------------------------------------------------------

pub struct FlacFileWriter {
    writer: BufWriter<File>,
    encoder: FlacFrameEncoder,
    frame_buf: Vec<u8>,
    md5: Md5,
    sample_rate: u32,
    channels: u8,
    block_size: usize,
    frame_number: u32,
    total_samples: u64,
    min_frame_size: u32,
    max_frame_size: u32,
    pending_pcm: Vec<i16>,
}

impl FlacFileWriter {
    pub fn create(
        path: &Path,
        sample_rate: u32,
        channels: u8,
        block_size: usize,
    ) -> io::Result<Self> {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        // Write "fLaC" magic + placeholder 38-byte STREAMINFO metadata block (42 bytes total)
        writer.write_all(b"fLaC")?;
        writer.write_all(&[0x80, 0x00, 0x00, 34])?; // is_last=1, type=0 (STREAMINFO), len=34
        writer.write_all(&[0u8; 34])?;

        Ok(Self {
            writer,
            encoder: FlacFrameEncoder::new(),
            frame_buf: Vec::with_capacity(1400),
            md5: Md5::new(),
            sample_rate,
            channels,
            block_size,
            frame_number: 0,
            total_samples: 0,
            min_frame_size: u32::MAX,
            max_frame_size: 0,
            pending_pcm: Vec::with_capacity(block_size * channels as usize * 2),
        })
    }

    pub fn write_samples(&mut self, interleaved_pcm: &[i16]) -> io::Result<()> {
        self.pending_pcm.extend_from_slice(interleaved_pcm);
        let chunk_len = self.block_size * self.channels as usize;
        while self.pending_pcm.len() >= chunk_len {
            let chunk: Vec<i16> = self.pending_pcm.drain(..chunk_len).collect();
            self.write_block(&chunk)?;
        }
        Ok(())
    }

    fn write_block(&mut self, chunk: &[i16]) -> io::Result<()> {
        // Update MD5 with little-endian signed 16-bit PCM bytes (RFC 9639 spec)
        for &s in chunk {
            self.md5.update(s.to_le_bytes());
        }
        self.encoder
            .encode_frame(
                chunk,
                self.channels,
                self.sample_rate,
                self.frame_number,
                &mut self.frame_buf,
            )
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

        let flen = self.frame_buf.len() as u32;
        self.min_frame_size = self.min_frame_size.min(flen);
        self.max_frame_size = self.max_frame_size.max(flen);
        self.writer.write_all(&self.frame_buf)?;
        self.frame_number = self.frame_number.wrapping_add(1);
        self.total_samples += (chunk.len() / self.channels as usize) as u64;
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<u64> {
        if !self.pending_pcm.is_empty() {
            let rem = std::mem::take(&mut self.pending_pcm);
            self.write_block(&rem)?;
        }
        self.writer.flush()?;

        let md5_bytes = self.md5.finalize();
        let min_fs = if self.min_frame_size == u32::MAX {
            0
        } else {
            self.min_frame_size
        };

        let mut streaminfo = [0u8; 34];
        let bs = self.block_size as u16;
        streaminfo[0..2].copy_from_slice(&bs.to_be_bytes());
        streaminfo[2..4].copy_from_slice(&bs.to_be_bytes());
        streaminfo[4..7].copy_from_slice(&min_fs.to_be_bytes()[1..4]);
        streaminfo[7..10].copy_from_slice(&self.max_frame_size.to_be_bytes()[1..4]);

        // 20-bit sample_rate | 3-bit (channels-1) | 5-bit (bps-1) | 36-bit total_samples
        let packed: u64 = ((self.sample_rate as u64 & 0xF_FFFF) << 44)
            | (((self.channels as u64 - 1) & 0x7) << 41)
            | ((15u64 & 0x1F) << 36)
            | (self.total_samples & 0xF_FFFF_FFFF);
        streaminfo[10..18].copy_from_slice(&packed.to_be_bytes());
        streaminfo[18..34].copy_from_slice(&md5_bytes);

        self.writer.seek(SeekFrom::Start(8))?;
        self.writer.write_all(&streaminfo)?;
        self.writer.flush()?;
        Ok(self.total_samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_silence_sine_music_and_extremes() {
        let mut enc = FlacFrameEncoder::new();
        let mut dec = FlacFrameDecoder::new();
        let mut frame = Vec::new();
        let mut decoded = Vec::new();

        // 1. Silence (stereo 256)
        let silence = vec![0i16; 256 * 2];
        enc.encode_frame(&silence, 2, 48000, 0, &mut frame).unwrap();
        assert!(frame.len() < 32, "silence should compress to tiny CONSTANT frame, got {}", frame.len());
        dec.decode_frame(&frame, &mut decoded).unwrap();
        assert_eq!(decoded, silence);

        // 2. Stereo sine waves (440 Hz + 660 Hz)
        let mut sine = Vec::with_capacity(256 * 2);
        for i in 0..256 {
            let t = i as f64 / 48000.0;
            let l = (f64::sin(2.0 * std::f64::consts::PI * 440.0 * t) * 28000.0) as i16;
            let r = (f64::sin(2.0 * std::f64::consts::PI * 660.0 * t) * 24000.0) as i16;
            sine.push(l);
            sine.push(r);
        }
        enc.encode_frame(&sine, 2, 48000, 1, &mut frame).unwrap();
        assert!(frame.len() < 512, "sine should compress strongly, got {} bytes", frame.len());
        dec.decode_frame(&frame, &mut decoded).unwrap();
        assert_eq!(decoded, sine);

        // 3. Extreme alternating min/max values (stress tests 17-bit mid-side & verbatim fallback)
        let mut extreme = Vec::with_capacity(256 * 2);
        for i in 0..256 {
            if i % 2 == 0 {
                extreme.push(i16::MIN);
                extreme.push(i16::MAX);
            } else {
                extreme.push(i16::MAX);
                extreme.push(i16::MIN);
            }
        }
        enc.encode_frame(&extreme, 2, 48000, 2, &mut frame).unwrap();
        assert!(frame.len() < 1200, "even worst-case frame must fit inside 1 UDP MTU, got {}", frame.len());
        dec.decode_frame(&frame, &mut decoded).unwrap();
        assert_eq!(decoded, extreme);

        // 4. Mono 192 samples
        let mut mono = Vec::with_capacity(192);
        for i in 0..192 {
            mono.push(((i as i32 * 317) % 30000 - 15000) as i16);
        }
        enc.encode_frame(&mono, 1, 48000, 42, &mut frame).unwrap();
        let info = dec.decode_frame(&frame, &mut decoded).unwrap();
        assert_eq!(info.block_size, 192);
        assert_eq!(info.channels, 1);
        assert_eq!(info.frame_number, 42);
        assert_eq!(decoded, mono);
    }

    #[test]
    fn verify_flac_file_with_independent_claxon_decoder() {
        let tmp = std::env::temp_dir().join("flaccast_claxon_verify.flac");
        let mut original = Vec::new();
        // Generate 40 blocks (~0.21 s) of rich multi-harmonic stereo + silence + noise bursts
        let mut lfsr: u32 = 0x1234_5678;
        for blk in 0..40 {
            for i in 0..256 {
                let sample_idx = blk * 256 + i;
                let t = sample_idx as f64 / 48000.0;
                let (l, r) = if blk == 5 {
                    (0i16, 0i16) // silence
                } else if blk == 10 {
                    // Pseudo-random white noise
                    lfsr = lfsr.wrapping_mul(1664525).wrapping_add(1013904223);
                    let a = (lfsr >> 16) as i16;
                    lfsr = lfsr.wrapping_mul(1664525).wrapping_add(1013904223);
                    let b = (lfsr >> 16) as i16;
                    (a, b)
                } else {
                    let s1 = f64::sin(2.0 * std::f64::consts::PI * 220.0 * t) * 14000.0;
                    let s2 = f64::sin(2.0 * std::f64::consts::PI * 554.37 * t) * 9000.0;
                    let s3 = f64::cos(2.0 * std::f64::consts::PI * 1318.5 * t) * 5000.0;
                    ((s1 + s2) as i16, (s1 - s2 * 0.5 + s3) as i16)
                };
                original.push(l);
                original.push(r);
            }
        }

        let mut writer = FlacFileWriter::create(&tmp, 48000, 2, 256).unwrap();
        writer.write_samples(&original).unwrap();
        let total = writer.finish().unwrap();
        assert_eq!(total, 40 * 256);

        // Decode with independent third-party `claxon` FLAC decoder!
        let mut reader = claxon::FlacReader::open(&tmp).unwrap();
        let info = reader.streaminfo();
        assert_eq!(info.sample_rate, 48000);
        assert_eq!(info.channels, 2);
        assert_eq!(info.bits_per_sample, 16);
        assert_eq!(info.samples, Some(40 * 256));

        let decoded: Vec<i16> = reader
            .samples()
            .map(|s| s.expect("claxon decode error") as i16)
            .collect();
        assert_eq!(decoded.len(), original.len());
        assert_eq!(decoded, original, "FLAC output must be bit-for-bit lossless!");

        let _ = std::fs::remove_file(&tmp);
    }
}
