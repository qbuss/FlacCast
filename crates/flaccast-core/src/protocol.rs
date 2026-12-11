//! Ultra-low-latency UDP wire protocol, LAN discovery, and PC remote-control messages for FlacCast.

pub const MAGIC: [u8; 4] = *b"FLCS";
pub const PROTOCOL_VERSION: u8 = 1;
pub const HEADER_SIZE: usize = 20;

pub const DEFAULT_STREAM_PORT: u16 = 55100;
pub const DEFAULT_DISCOVERY_PORT: u16 = 55101;
pub const DISCOVERY_QUERY: &[u8] = b"FLACCAST_DISCOVER_V1";
pub const DISCOVERY_REPLY_PREFIX: &str = "FLACCAST_HERE:";

/// Maximum UDP payload we expect in a single datagram (stays well under Ethernet MTU 1500).
pub const MAX_UDP_PACKET_SIZE: usize = 1500;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketType {
    Audio = 0,
    Ping = 1,
    Pong = 2,
    /// Phone -> PC: request current receiver settings & output device list
    CtrlGet = 3,
    /// Phone -> PC: change a receiver setting (`key=value`)
    CtrlSet = 4,
    /// PC -> Phone: snapshot of current receiver settings & output devices
    CtrlState = 5,
}

impl PacketType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Audio),
            1 => Some(Self::Ping),
            2 => Some(Self::Pong),
            3 => Some(Self::CtrlGet),
            4 => Some(Self::CtrlSet),
            5 => Some(Self::CtrlState),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Flac = 0,
    Pcm16Le = 1,
}

impl Codec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Flac),
            1 => Some(Self::Pcm16Le),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub packet_type: PacketType,
    pub codec: Codec,
    pub channels: u8,
    pub seq: u32,
    pub sample_rate: u32,
    pub block_size: u16,
    pub payload_len: u16,
}

impl PacketHeader {
    pub fn encode(&self, out: &mut [u8; HEADER_SIZE]) {
        out[0..4].copy_from_slice(&MAGIC);
        out[4] = PROTOCOL_VERSION;
        out[5] = self.packet_type as u8;
        out[6] = self.codec as u8;
        out[7] = self.channels;
        out[8..12].copy_from_slice(&self.seq.to_be_bytes());
        out[12..16].copy_from_slice(&self.sample_rate.to_be_bytes());
        out[16..18].copy_from_slice(&self.block_size.to_be_bytes());
        out[18..20].copy_from_slice(&self.payload_len.to_be_bytes());
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < HEADER_SIZE {
            return None;
        }
        if buf[0..4] != MAGIC || buf[4] != PROTOCOL_VERSION {
            return None;
        }
        let packet_type = PacketType::from_u8(buf[5])?;
        let codec = Codec::from_u8(buf[6])?;
        let channels = buf[7];
        if packet_type == PacketType::Audio && (channels == 0 || channels > 2) {
            return None;
        }
        let seq = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let sample_rate = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
        let block_size = u16::from_be_bytes([buf[16], buf[17]]);
        let payload_len = u16::from_be_bytes([buf[18], buf[19]]);
        if buf.len() < HEADER_SIZE + payload_len as usize {
            return None;
        }
        Some(Self {
            packet_type,
            codec,
            channels,
            seq,
            sample_rate,
            block_size,
            payload_len,
        })
    }
}

/// Encode a complete UDP packet (header + payload) into `out` (cleared first).
pub fn encode_packet(header: &PacketHeader, payload: &[u8], out: &mut Vec<u8>) {
    debug_assert_eq!(header.payload_len as usize, payload.len());
    out.clear();
    out.reserve(HEADER_SIZE + payload.len());
    let mut hdr_bytes = [0u8; HEADER_SIZE];
    header.encode(&mut hdr_bytes);
    out.extend_from_slice(&hdr_bytes);
    out.extend_from_slice(payload);
}

/// Build a 28-byte Ping or Pong packet carrying an 8-byte monotonic timestamp (microseconds).
pub fn encode_ping_pong(packet_type: PacketType, seq: u32, timestamp_us: u64, out: &mut Vec<u8>) {
    let hdr = PacketHeader {
        packet_type,
        codec: Codec::Pcm16Le,
        channels: 0,
        seq,
        sample_rate: 0,
        block_size: 0,
        payload_len: 8,
    };
    encode_packet(&hdr, &timestamp_us.to_be_bytes(), out);
}

/// Build a control packet (`CtrlGet`, `CtrlSet`, or `CtrlState`) with UTF-8 payload.
pub fn encode_control(packet_type: PacketType, seq: u32, body: &str, out: &mut Vec<u8>) {
    let max_body = MAX_UDP_PACKET_SIZE - HEADER_SIZE - 28; // safe under 1472 Ethernet UDP MTU
    let slice = if body.len() > max_body {
        let mut end = max_body;
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        &body.as_bytes()[..end]
    } else {
        body.as_bytes()
    };
    let hdr = PacketHeader {
        packet_type,
        codec: Codec::Pcm16Le,
        channels: 0,
        seq,
        sample_rate: 0,
        block_size: 0,
        payload_len: slice.len() as u16,
    };
    encode_packet(&hdr, slice, out);
}

pub fn decode_ping_pong_timestamp(payload: &[u8]) -> Option<u64> {
    if payload.len() < 8 {
        return None;
    }
    Some(u64::from_be_bytes([
        payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
        payload[7],
    ]))
}

pub fn format_discovery_reply(host_name: &str, stream_port: u16) -> String {
    let clean_name: String = host_name
        .chars()
        .filter(|c| !c.is_control() && *c != ':')
        .take(48)
        .collect();
    format!("{DISCOVERY_REPLY_PREFIX}{stream_port}:{clean_name}")
}

pub fn parse_discovery_reply(data: &[u8]) -> Option<(u16, String)> {
    let text = std::str::from_utf8(data).ok()?;
    let rest = text.strip_prefix(DISCOVERY_REPLY_PREFIX)?;
    let (port_str, name) = rest.split_once(':')?;
    let port: u16 = port_str.parse().ok()?;
    Some((port, name.to_string()))
}
