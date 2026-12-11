pub mod auth;
pub mod flac;
pub mod jitter;
pub mod protocol;

#[cfg(test)]
mod e2e_tests {
    use crate::flac::{FlacFrameDecoder, FlacFrameEncoder};
    use crate::jitter::AudioJitterBuffer;
    use crate::protocol::{
        encode_packet, Codec, PacketHeader, PacketType, HEADER_SIZE, MAX_UDP_PACKET_SIZE,
    };
    use std::net::UdpSocket;
    use std::time::{Duration, Instant};

    #[test]
    fn udp_loopback_lossless_flac_streaming_and_latency_bench() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let rx_addr = rx.local_addr().unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();

        let mut encoder = FlacFrameEncoder::new();
        let mut decoder = FlacFrameDecoder::new();
        let mut jitter = AudioJitterBuffer::new(48000, 2, 15.0);

        let mut flac_buf = Vec::new();
        let mut pkt_buf = Vec::new();
        let mut rx_buf = [0u8; MAX_UDP_PACKET_SIZE];
        let mut dec_pcm = Vec::new();

        let num_frames = 100usize; // ~0.53 s of 48 kHz stereo audio
        let block_size = 256usize;
        let mut total_raw_bytes = 0usize;
        let mut total_wire_bytes = 0usize;
        let mut max_pkt_bytes = 0usize;

        let t0 = Instant::now();
        for f in 0..num_frames {
            let mut pcm = Vec::with_capacity(block_size * 2);
            for i in 0..block_size {
                let sidx = f * block_size + i;
                let t = sidx as f64 / 48000.0;
                let l = (f64::sin(2.0 * std::f64::consts::PI * 330.0 * t) * 16000.0
                    + f64::sin(2.0 * std::f64::consts::PI * 880.0 * t) * 6000.0)
                    as i16;
                let r = (f64::sin(2.0 * std::f64::consts::PI * 330.0 * t) * 15000.0
                    + f64::cos(2.0 * std::f64::consts::PI * 660.0 * t) * 5000.0)
                    as i16;
                pcm.push(l);
                pcm.push(r);
            }

            encoder
                .encode_frame(&pcm, 2, 48000, f as u32, &mut flac_buf)
                .unwrap();

            let hdr = PacketHeader {
                packet_type: PacketType::Audio,
                codec: Codec::Flac,
                channels: 2,
                seq: f as u32,
                sample_rate: 48000,
                block_size: block_size as u16,
                payload_len: flac_buf.len() as u16,
            };
            encode_packet(&hdr, &flac_buf, &mut pkt_buf);
            max_pkt_bytes = max_pkt_bytes.max(pkt_buf.len());
            assert!(
                pkt_buf.len() < 1472,
                "UDP packet {} exceeded Ethernet MTU!",
                pkt_buf.len()
            );

            tx.send_to(&pkt_buf, rx_addr).unwrap();
            let (n, _) = rx.recv_from(&mut rx_buf).unwrap();
            total_raw_bytes += pcm.len() * 2;
            total_wire_bytes += n;

            let rx_hdr = PacketHeader::decode(&rx_buf[..n]).unwrap();
            assert_eq!(rx_hdr.seq, f as u32);
            let payload = &rx_buf[HEADER_SIZE..HEADER_SIZE + rx_hdr.payload_len as usize];
            decoder.decode_frame(payload, &mut dec_pcm).unwrap();
            assert_eq!(dec_pcm, pcm, "Frame {f} did not round-trip bit-for-bit!");
            jitter.push_packet(rx_hdr.seq, dec_pcm.clone());
        }
        let elapsed_us = t0.elapsed().as_micros();
        let per_frame_us = elapsed_us as f64 / num_frames as f64;
        let saving_pct = (1.0 - total_wire_bytes as f64 / total_raw_bytes as f64) * 100.0;

        println!(
            "E2E UDP FLAC OK: {num_frames} frames, max UDP pkt = {max_pkt_bytes} B, \
             compression saving = {saving_pct:.1}%, avg encode+UDP+decode = {per_frame_us:.1} us/frame"
        );
        assert!(jitter.buffered_ms() > 5.0);
        assert_eq!(jitter.packets_lost, 0);
    }

    #[test]
    fn android_receiver_i16_playback_and_discovery_roundtrip() {
        use crate::protocol::{format_discovery_reply, parse_discovery_reply};

        // 1. Discovery protocol roundtrip for both PC and Android receiver labels
        let pc_reply = format_discovery_reply("DESKTOP-TEST (PC)", 55100);
        assert_eq!(
            parse_discovery_reply(pc_reply.as_bytes()),
            Some((55100, "DESKTOP-TEST (PC)".to_string()))
        );
        let android_reply = format_discovery_reply("Pixel 8 (Android)", 55100);
        assert_eq!(
            parse_discovery_reply(android_reply.as_bytes()),
            Some((55100, "Pixel 8 (Android)".to_string()))
        );

        // 2. Android receiver pop_output_i16 stereo playback + mono->stereo upmix
        let mut jb = AudioJitterBuffer::new(48000, 1, 10.0);
        let mono_chunk: Vec<i16> = (0..1024).map(|i| (i * 20) as i16).collect();
        jb.push_packet(0, mono_chunk.clone());
        let mut stereo_out = vec![0i16; 256 * 2];
        jb.pop_output_i16(&mut stereo_out, 2);
        // Verify stereo upmix produces identical L & R channels and non-zero signal
        let mut non_zero = 0;
        for i in 0..256 {
            assert_eq!(stereo_out[i * 2], stereo_out[i * 2 + 1]);
            if stereo_out[i * 2] != 0 {
                non_zero += 1;
            }
        }
        assert!(non_zero > 200);
    }

    #[test]
    fn zero_underruns_under_clock_drift_and_192khz_dac_resampling() {
        // Simulate 10 seconds of 48 kHz stereo audio in 192-sample (4 ms) packets
        // playing out on a 192 kHz audiophile USB DAC whose crystal runs 0.15% FASTER than phone!
        let mut jb = AudioJitterBuffer::new(48000, 2, 25.0);
        let mut seq = 0u32;
        // Prime initial 30 ms
        for _ in 0..8 {
            let pcm = vec![10000i16; 192 * 2];
            jb.push_packet(seq, pcm);
            seq += 1;
        }
        // Run 1000 WASAPI 10ms callbacks (1920 frames @ 192 kHz = 10.0 ms each, 10 seconds total)
        // Phone delivers 48000 * 0.9985 = 47928 Hz (0.15% slower than DAC!)
        let mut out = vec![0.0f32; 1920 * 2];
        let mut phone_frames_acc = 0.0f64;
        for _cb in 0..1000 {
            phone_frames_acc += 480.0 * 0.9985;
            while phone_frames_acc >= 192.0 {
                phone_frames_acc -= 192.0;
                jb.push_packet(seq, vec![12000i16; 192 * 2]);
                seq += 1;
            }
            jb.pop_output_f32_resampled(&mut out, 2, 192000);
        }
        assert_eq!(
            jb.underruns, 0,
            "Drift-compensated Hermite resampler must produce ZERO underruns! got {}",
            jb.underruns
        );
        assert!(
            jb.buffered_ms() > 15.0 && jb.buffered_ms() < 40.0,
            "Buffer should stay tightly centered near 25 ms, got {:.1} ms",
            jb.buffered_ms()
        );
    }

    #[test]
    fn mono_mic_flac_udp_and_utf8_control_truncation() {
        use crate::protocol::encode_control;

        // 1. Verify mono 48 kHz microphone FLAC encode -> decode -> stereo WASAPI f32 playback
        let mut enc = FlacFrameEncoder::new();
        let mut dec = FlacFrameDecoder::new();
        let mut jb = AudioJitterBuffer::new(48000, 2, 20.0);
        let mut flac = Vec::new();
        let mut decoded = Vec::new();

        for f in 0..20u32 {
            let pcm: Vec<i16> = (0..256)
                .map(|i| {
                    let t = (f as usize * 256 + i) as f64 / 48000.0;
                    (f64::sin(2.0 * std::f64::consts::PI * 440.0 * t) * 12000.0) as i16
                })
                .collect();
            enc.encode_frame(&pcm, 1, 48000, f, &mut flac).unwrap();
            dec.decode_frame(&flac, &mut decoded).unwrap();
            assert_eq!(decoded, pcm);
            jb.configure(48000, 1);
            jb.push_packet(f, decoded.clone());
        }
        let mut out = vec![0.0f32; 480 * 2];
        jb.pop_output_f32_resampled(&mut out, 2, 48000);
        let peak = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(peak > 0.25, "Expected strong mono->stereo output peak, got {peak}");

        // 2. Verify encode_control safely truncates multi-byte UTF-8 device lists without invalid UTF-8
        let long_polish = "devices=".to_string() + &"Głośniki USB DAC (Łódź)||".repeat(120);
        let mut pkt = Vec::new();
        encode_control(PacketType::CtrlState, 1, &long_polish, &mut pkt);
        let hdr = PacketHeader::decode(&pkt).unwrap();
        let body = &pkt[HEADER_SIZE..HEADER_SIZE + hdr.payload_len as usize];
        let text = std::str::from_utf8(body).expect("Truncated control payload must remain valid UTF-8");
        assert!(text.starts_with("devices=Głośniki"));
    }
}
