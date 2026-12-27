//! Wire protocol shared by the Camera Android app and Camera Link desktop.
//!
//! The phone is reached over ADB (`adb forward` to its loopback WebSocket
//! server); each WebSocket binary message carries one packet. On the local
//! socket towards the OBS plugin the same packets are length-prefixed:
//! `[len u32 BE][packet]`. Packet payloads:
//!  - config: `[1][width u16 BE][height u16 BE][fps u8][SPS/PPS Annex B]`
//!  - frame:  `[2 = key / 3 = delta][presentation time us i64 BE][Annex B access unit]`
//!  - audio config: `[19][sample_rate u32 BE][channels u8]` (raw PCM, 48 kHz;
//!    the phone decides mono/stereo)
//!  - audio frame:  `[20][pts us i64 BE][PCM s16le interleaved]`
//!  - pairing token: `[22][token UTF-8 base64url]` (phone-to-desktop
//!    only, first packet after a successful pairing-code handshake;
//!    the desktop stores it and authenticates with it from then on)
//!
//! Desktop-to-phone control packets use types >= 16:
//!  - hello:          `[16][utf8 json]`
//!  - request keyframe: `[17]`
//!  - set bitrate:    `[18][bitrate bps u32 BE]`
//!  - set audio enabled: `[21][0 | 1]`

pub const PACKET_CONFIG: u8 = 1;
pub const PACKET_KEY_FRAME: u8 = 2;
pub const PACKET_DELTA_FRAME: u8 = 3;
pub const PACKET_HELLO: u8 = 16;
pub const PACKET_REQUEST_KEYFRAME: u8 = 17;
pub const PACKET_SET_BITRATE: u8 = 18;
pub const PACKET_AUDIO_CONFIG: u8 = 19;
pub const PACKET_AUDIO_FRAME: u8 = 20;
pub const PACKET_SET_AUDIO_ENABLED: u8 = 21;
pub const PACKET_PAIRING_TOKEN: u8 = 22;

/// Largest accepted packet. A 4K60 keyframe at 50 Mbps is well under this.
pub const MAX_PACKET_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub enum Packet {
    Config {
        width: u16,
        height: u16,
        fps: u8,
        sps_pps: Vec<u8>,
    },
    Frame {
        key: bool,
        pts_us: i64,
        data: Vec<u8>,
    },
    Hello(String),
    RequestKeyframe,
    SetBitrate(u32),
    AudioConfig {
        sample_rate: u32,
        channels: u8,
    },
    AudioFrame {
        pts_us: i64,
        /// Interleaved signed 16-bit little-endian PCM samples.
        pcm_s16le: Vec<u8>,
    },
    SetAudioEnabled(bool),
    /// Trusted-device token issued by the phone after pairing-code
    /// auth. Never republished towards OBS and never logged.
    PairingToken(String),
    Unknown(u8, Vec<u8>),
}

// Manual Debug: a pairing token must never reach a log line through
// a stray `{:?}`, and frame payloads are far too large to print.
impl std::fmt::Debug for Packet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config {
                width,
                height,
                fps,
                sps_pps,
            } => f
                .debug_struct("Config")
                .field("width", width)
                .field("height", height)
                .field("fps", fps)
                .field("sps_pps_len", &sps_pps.len())
                .finish(),
            Self::Frame { key, pts_us, data } => f
                .debug_struct("Frame")
                .field("key", key)
                .field("pts_us", pts_us)
                .field("data_len", &data.len())
                .finish(),
            Self::Hello(json) => f.debug_tuple("Hello").field(json).finish(),
            Self::RequestKeyframe => f.write_str("RequestKeyframe"),
            Self::SetBitrate(bps) => f.debug_tuple("SetBitrate").field(bps).finish(),
            Self::AudioConfig {
                sample_rate,
                channels,
            } => f
                .debug_struct("AudioConfig")
                .field("sample_rate", sample_rate)
                .field("channels", channels)
                .finish(),
            Self::AudioFrame { pts_us, pcm_s16le } => f
                .debug_struct("AudioFrame")
                .field("pts_us", pts_us)
                .field("pcm_len", &pcm_s16le.len())
                .finish(),
            Self::SetAudioEnabled(enabled) => {
                f.debug_tuple("SetAudioEnabled").field(enabled).finish()
            }
            Self::PairingToken(_) => f.write_str("PairingToken(<redacted>)"),
            Self::Unknown(kind, data) => f
                .debug_tuple("Unknown")
                .field(kind)
                .field(&data.len())
                .finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    PacketTooLarge(usize),
    Truncated,
    InvalidUtf8,
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PacketTooLarge(n) => write!(f, "packet too large: {n} bytes"),
            Self::Truncated => write!(f, "truncated packet"),
            Self::InvalidUtf8 => write!(f, "invalid utf-8 in hello packet"),
        }
    }
}
impl std::error::Error for ProtocolError {}

/// Encode one packet payload (without the length prefix).
pub fn encode_packet(packet: &Packet) -> Vec<u8> {
    match packet {
        Packet::Config {
            width,
            height,
            fps,
            sps_pps,
        } => {
            let mut out = Vec::with_capacity(6 + sps_pps.len());
            out.push(PACKET_CONFIG);
            out.extend_from_slice(&width.to_be_bytes());
            out.extend_from_slice(&height.to_be_bytes());
            out.push(*fps);
            out.extend_from_slice(sps_pps);
            out
        }
        Packet::Frame { key, pts_us, data } => {
            let mut out = Vec::with_capacity(9 + data.len());
            out.push(if *key {
                PACKET_KEY_FRAME
            } else {
                PACKET_DELTA_FRAME
            });
            out.extend_from_slice(&pts_us.to_be_bytes());
            out.extend_from_slice(data);
            out
        }
        Packet::Hello(json) => {
            let mut out = Vec::with_capacity(1 + json.len());
            out.push(PACKET_HELLO);
            out.extend_from_slice(json.as_bytes());
            out
        }
        Packet::RequestKeyframe => vec![PACKET_REQUEST_KEYFRAME],
        Packet::SetBitrate(bps) => {
            let mut out = Vec::with_capacity(5);
            out.push(PACKET_SET_BITRATE);
            out.extend_from_slice(&bps.to_be_bytes());
            out
        }
        Packet::AudioConfig {
            sample_rate,
            channels,
        } => {
            let mut out = Vec::with_capacity(6);
            out.push(PACKET_AUDIO_CONFIG);
            out.extend_from_slice(&sample_rate.to_be_bytes());
            out.push(*channels);
            out
        }
        Packet::AudioFrame { pts_us, pcm_s16le } => {
            let mut out = Vec::with_capacity(9 + pcm_s16le.len());
            out.push(PACKET_AUDIO_FRAME);
            out.extend_from_slice(&pts_us.to_be_bytes());
            out.extend_from_slice(pcm_s16le);
            out
        }
        Packet::SetAudioEnabled(enabled) => {
            vec![PACKET_SET_AUDIO_ENABLED, u8::from(*enabled)]
        }
        Packet::PairingToken(token) => {
            let mut out = Vec::with_capacity(1 + token.len());
            out.push(PACKET_PAIRING_TOKEN);
            out.extend_from_slice(token.as_bytes());
            out
        }
        Packet::Unknown(kind, data) => {
            let mut out = Vec::with_capacity(1 + data.len());
            out.push(*kind);
            out.extend_from_slice(data);
            out
        }
    }
}

/// Encode one length-prefixed message for the bulk stream. Single
/// allocation: the payload is written straight after the length prefix
/// instead of encoding into a temporary buffer and copying it again
/// (a 4K keyframe is hundreds of KB, at 60 FPS that copy adds up).
pub fn encode_message(packet: &Packet) -> Vec<u8> {
    let mut out = vec![0u8; 4];
    match packet {
        Packet::Config {
            width,
            height,
            fps,
            sps_pps,
        } => {
            out.reserve(6 + sps_pps.len());
            out.push(PACKET_CONFIG);
            out.extend_from_slice(&width.to_be_bytes());
            out.extend_from_slice(&height.to_be_bytes());
            out.push(*fps);
            out.extend_from_slice(sps_pps);
        }
        Packet::Frame { key, pts_us, data } => {
            out.reserve(9 + data.len());
            out.push(if *key {
                PACKET_KEY_FRAME
            } else {
                PACKET_DELTA_FRAME
            });
            out.extend_from_slice(&pts_us.to_be_bytes());
            out.extend_from_slice(data);
        }
        Packet::AudioConfig {
            sample_rate,
            channels,
        } => {
            out.reserve(6);
            out.push(PACKET_AUDIO_CONFIG);
            out.extend_from_slice(&sample_rate.to_be_bytes());
            out.push(*channels);
        }
        Packet::AudioFrame { pts_us, pcm_s16le } => {
            out.reserve(9 + pcm_s16le.len());
            out.push(PACKET_AUDIO_FRAME);
            out.extend_from_slice(&pts_us.to_be_bytes());
            out.extend_from_slice(pcm_s16le);
        }
        // Control packets are tiny; reuse the plain encoder for them.
        other => out.extend_from_slice(&encode_packet(other)),
    }
    let len = (out.len() - 4) as u32;
    out[..4].copy_from_slice(&len.to_be_bytes());
    out
}

pub fn decode_packet(payload: &[u8]) -> Result<Packet, ProtocolError> {
    let (&kind, rest) = payload.split_first().ok_or(ProtocolError::Truncated)?;
    Ok(match kind {
        PACKET_CONFIG => {
            if rest.len() < 5 {
                return Err(ProtocolError::Truncated);
            }
            Packet::Config {
                width: u16::from_be_bytes([rest[0], rest[1]]),
                height: u16::from_be_bytes([rest[2], rest[3]]),
                fps: rest[4],
                sps_pps: rest[5..].to_vec(),
            }
        }
        PACKET_KEY_FRAME | PACKET_DELTA_FRAME => {
            if rest.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            let mut pts = [0u8; 8];
            pts.copy_from_slice(&rest[..8]);
            Packet::Frame {
                key: kind == PACKET_KEY_FRAME,
                pts_us: i64::from_be_bytes(pts),
                data: rest[8..].to_vec(),
            }
        }
        PACKET_HELLO => {
            Packet::Hello(String::from_utf8(rest.to_vec()).map_err(|_| ProtocolError::InvalidUtf8)?)
        }
        PACKET_REQUEST_KEYFRAME => Packet::RequestKeyframe,
        PACKET_SET_BITRATE => {
            if rest.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Packet::SetBitrate(u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]))
        }
        PACKET_AUDIO_CONFIG => {
            if rest.len() < 5 {
                return Err(ProtocolError::Truncated);
            }
            Packet::AudioConfig {
                sample_rate: u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]),
                channels: rest[4],
            }
        }
        PACKET_AUDIO_FRAME => {
            if rest.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            let mut pts = [0u8; 8];
            pts.copy_from_slice(&rest[..8]);
            Packet::AudioFrame {
                pts_us: i64::from_be_bytes(pts),
                pcm_s16le: rest[8..].to_vec(),
            }
        }
        PACKET_SET_AUDIO_ENABLED => {
            let Some(&value) = rest.first() else {
                return Err(ProtocolError::Truncated);
            };
            Packet::SetAudioEnabled(value != 0)
        }
        PACKET_PAIRING_TOKEN => {
            // A malformed token must not kill an otherwise healthy
            // stream: it degrades to Unknown and is simply not
            // stored (the next connect asks for the code again).
            match parse_pairing_token(rest) {
                Some(token) => Packet::PairingToken(token),
                None => Packet::Unknown(kind, rest.to_vec()),
            }
        }
        other => Packet::Unknown(other, rest.to_vec()),
    })
}

/// Validates a pairing-token payload: UTF-8 base64url (padding
/// optional), sane length. Mirrors `link_core::pairing::is_valid_token`
/// without coupling the crates.
fn parse_pairing_token(rest: &[u8]) -> Option<String> {
    if rest.is_empty() || rest.len() > 512 {
        return None;
    }
    let token = std::str::from_utf8(rest).ok()?;
    let valid = token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
        && token.trim_end_matches('=').len() >= 8;
    valid.then(|| token.to_string())
}

/// True when `bytes` plausibly begins a phone-to-desktop message: a sane
/// length followed by a config, key frame or delta frame type. Used to
/// resynchronise when reading starts in the middle of a transmission.
pub fn starts_message(bytes: &[u8]) -> bool {
    let Some(&[a, b, c, d, kind]) = bytes.get(..5) else {
        return false;
    };
    let len = u32::from_be_bytes([a, b, c, d]) as usize;
    (1..=MAX_PACKET_BYTES).contains(&len)
        && matches!(
            kind,
            PACKET_CONFIG
                | PACKET_KEY_FRAME
                | PACKET_DELTA_FRAME
                | PACKET_AUDIO_CONFIG
                | PACKET_AUDIO_FRAME
        )
}

/// Incremental decoder for the length-prefixed local stream towards the OBS
/// plugin. TCP reads do not respect message boundaries, so bytes are fed in
/// as they arrive.
#[derive(Default)]
pub struct MessageDecoder {
    buffer: Vec<u8>,
    /// Read offset into `buffer`. Consumed messages advance the offset
    /// instead of draining the front, which memmoved the whole remaining
    /// backlog for every packet.
    offset: usize,
}

impl MessageDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        // Compact occasionally so the buffer cannot grow without bound.
        if self.offset > 0 && (self.offset == self.buffer.len() || self.offset >= 256 * 1024) {
            self.buffer.drain(..self.offset);
            self.offset = 0;
        }
        self.buffer.extend_from_slice(bytes);
    }

    /// Returns the next complete packet, if one is buffered.
    pub fn next_packet(&mut self) -> Result<Option<Packet>, ProtocolError> {
        let available = &self.buffer[self.offset..];
        if available.len() < 4 {
            return Ok(None);
        }
        let len =
            u32::from_be_bytes([available[0], available[1], available[2], available[3]]) as usize;
        if len == 0 || len > MAX_PACKET_BYTES {
            return Err(ProtocolError::PacketTooLarge(len));
        }
        if available.len() < 4 + len {
            return Ok(None);
        }
        let packet = decode_packet(&available[4..4 + len]);
        self.offset += 4 + len;
        if self.offset == self.buffer.len() {
            self.buffer.clear();
            self.offset = 0;
        }
        packet.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_message_start() {
        let frame = encode_message(&Packet::Frame {
            key: true,
            pts_us: 1,
            data: vec![0, 0, 0, 1, 0x65],
        });
        assert!(starts_message(&frame));
        assert!(!starts_message(&frame[1..]));
        assert!(!starts_message(&frame[..4]));
        assert!(!starts_message(&[0, 0, 0, 1, 0x65, 0x88]));
    }

    #[test]
    fn config_round_trip() {
        let packet = Packet::Config {
            width: 3840,
            height: 2160,
            fps: 60,
            sps_pps: vec![0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x68],
        };
        assert_eq!(decode_packet(&encode_packet(&packet)).unwrap(), packet);
    }

    #[test]
    fn frame_round_trip() {
        let packet = Packet::Frame {
            key: true,
            pts_us: 1_234_567,
            data: vec![9, 8, 7],
        };
        assert_eq!(decode_packet(&encode_packet(&packet)).unwrap(), packet);
    }

    #[test]
    fn audio_packets_have_exact_wire_format() {
        // Shared with the phone: ids and field layout must not drift.
        let config = Packet::AudioConfig {
            sample_rate: 48_000,
            channels: 2,
        };
        assert_eq!(encode_packet(&config), vec![19, 0x00, 0x00, 0xBB, 0x80, 2]);
        assert_eq!(decode_packet(&encode_packet(&config)).unwrap(), config);

        let frame = Packet::AudioFrame {
            pts_us: 1_000_000,
            pcm_s16le: vec![0x01, 0x00, 0xFF, 0x7F],
        };
        assert_eq!(
            encode_packet(&frame),
            vec![20, 0, 0, 0, 0, 0, 0x0F, 0x42, 0x40, 0x01, 0x00, 0xFF, 0x7F]
        );
        assert_eq!(decode_packet(&encode_packet(&frame)).unwrap(), frame);

        assert_eq!(encode_packet(&Packet::SetAudioEnabled(true)), vec![21, 1]);
        assert_eq!(encode_packet(&Packet::SetAudioEnabled(false)), vec![21, 0]);
        assert_eq!(
            decode_packet(&[21, 1]).unwrap(),
            Packet::SetAudioEnabled(true)
        );
        assert_eq!(
            decode_packet(&[21, 0]).unwrap(),
            Packet::SetAudioEnabled(false)
        );
    }

    #[test]
    fn decoder_handles_split_and_batched_messages() {
        let a = encode_message(&Packet::RequestKeyframe);
        let b = encode_message(&Packet::SetBitrate(36_000_000));
        let mut decoder = MessageDecoder::new();
        decoder.feed(&a[..2]);
        assert_eq!(decoder.next_packet().unwrap(), None);
        decoder.feed(&a[2..]);
        decoder.feed(&b);
        assert_eq!(
            decoder.next_packet().unwrap(),
            Some(Packet::RequestKeyframe)
        );
        assert_eq!(
            decoder.next_packet().unwrap(),
            Some(Packet::SetBitrate(36_000_000))
        );
        assert_eq!(decoder.next_packet().unwrap(), None);
    }

    #[test]
    fn decoder_rejects_oversized_length() {
        let mut decoder = MessageDecoder::new();
        decoder.feed(&((MAX_PACKET_BYTES as u32 + 1).to_be_bytes()));
        assert!(matches!(
            decoder.next_packet(),
            Err(ProtocolError::PacketTooLarge(_))
        ));
    }
    #[test]
    fn decoder_handles_multiple_messages_with_large_payloads() {
        let first = Packet::Frame {
            key: true,
            pts_us: 4,
            data: vec![7; 4096],
        };
        let second = Packet::SetBitrate(12_000_000);
        let mut bytes = encode_message(&first);
        bytes.extend_from_slice(&encode_message(&second));
        let mut decoder = MessageDecoder::new();
        decoder.feed(&bytes);
        assert_eq!(decoder.next_packet().unwrap(), Some(first));
        assert_eq!(decoder.next_packet().unwrap(), Some(second));
        assert_eq!(decoder.next_packet().unwrap(), None);
    }

    #[test]
    fn pairing_token_packet_has_exact_wire_format() {
        // Shared with the phone: type 22, then the token as UTF-8
        // base64url, nothing else.
        let token = "AbC-123_xYzAbC-123_xYz";
        let packet = Packet::PairingToken(token.into());
        let mut wire = vec![22u8];
        wire.extend_from_slice(token.as_bytes());
        assert_eq!(encode_packet(&packet), wire);
        assert_eq!(decode_packet(&wire).unwrap(), packet);
        // Padded base64url is accepted too.
        assert_eq!(
            decode_packet(b"\x16AbC-123_xYzAbC-123_xYz==").unwrap(),
            Packet::PairingToken("AbC-123_xYzAbC-123_xYz==".into())
        );
    }

    #[test]
    fn malformed_pairing_token_degrades_to_unknown() {
        // Empty, too short, non-base64url and non-UTF-8 payloads are
        // ignored as Unknown instead of failing the stream.
        for payload in [
            vec![22u8],
            b"\x16short".to_vec(),
            b"\x16has spaces in the token!!".to_vec(),
            vec![22, 0xFF, 0xFE, 0xFD],
        ] {
            assert!(
                matches!(decode_packet(&payload).unwrap(), Packet::Unknown(22, _)),
                "{payload:?}"
            );
        }
        // The token packet is not a stream message for the OBS socket.
        assert!(!starts_message(&encode_message(&Packet::PairingToken(
            "AbC-123_xYzAbC-123_xYz".into()
        ))));
    }

    #[test]
    fn rejects_empty_and_truncated_packets() {
        let mut empty = MessageDecoder::new();
        empty.feed(&0u32.to_be_bytes());
        assert!(matches!(
            empty.next_packet(),
            Err(ProtocolError::PacketTooLarge(0))
        ));

        assert_eq!(
            decode_packet(&[PACKET_CONFIG, 0, 1]),
            Err(ProtocolError::Truncated)
        );
        assert_eq!(
            decode_packet(&[PACKET_KEY_FRAME, 0, 0, 0]),
            Err(ProtocolError::Truncated)
        );
        assert_eq!(
            decode_packet(&[PACKET_SET_BITRATE, 0]),
            Err(ProtocolError::Truncated)
        );
        assert_eq!(
            decode_packet(&[PACKET_AUDIO_CONFIG, 0, 0]),
            Err(ProtocolError::Truncated)
        );
        assert_eq!(
            decode_packet(&[PACKET_AUDIO_FRAME, 0, 0]),
            Err(ProtocolError::Truncated)
        );
        assert_eq!(
            decode_packet(&[PACKET_SET_AUDIO_ENABLED]),
            Err(ProtocolError::Truncated)
        );
    }
}
