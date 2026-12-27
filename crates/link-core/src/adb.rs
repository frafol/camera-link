//! ADB transport (the only transport).
//!
//! Runs `adb forward tcp:<port> tcp:<port>` (the companion server lives on
//! the phone) and connects to the phone's loopback companion WebSocket
//! (`/companion`). The handshake authenticates this computer (see
//! [`crate::pairing`]): the 6-digit code shown on the phone in LIVE
//! USB mode on first pairing, then the trusted token the phone
//! issued for this device id. Older phones ignore the pairing
//! headers and connect with no code, as before. Requires USB
//! debugging enabled on the phone and the debugging prompt accepted.

use crate::pairing::{self, PairingIdentity};
use crate::{LinkEvent, LinkSession, TransportKind};
use link_protocol::{decode_packet, Packet};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

static DOWNLOADED_ADB: std::sync::RwLock<Option<std::path::PathBuf>> = std::sync::RwLock::new(None);

/// Uses the given executable from now on, unless the user set
/// `CAMERA_LINK_ADB`.
pub fn set_adb_path(path: std::path::PathBuf) {
    if let Ok(mut slot) = DOWNLOADED_ADB.write() {
        *slot = Some(path);
    }
}

pub fn adb_program() -> std::ffi::OsString {
    std::env::var_os("CAMERA_LINK_ADB")
        .or_else(|| {
            let slot = DOWNLOADED_ADB.read().ok()?;
            slot.clone().map(Into::into)
        })
        .unwrap_or_else(|| "adb".into())
}

pub fn adb_command() -> Command {
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut command = Command::new(adb_program());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

pub fn adb_available() -> bool {
    adb_command()
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Bounded packet queue between the ADB reader thread and the consumer.
/// Unbounded, a slow consumer turned into unbounded RAM and seconds of
/// latency; bounded, excess delta frames are dropped instead and the
/// stream resynchronises on the next keyframe. The consumer only
/// forwards (decode runs on its own thread), so this depth absorbs
/// bursts and keyframe spikes at 4K60 without dropping deltas in
/// normal operation.
pub const EVENT_QUEUE_CAPACITY: usize = 180;

pub fn connect(port: u16, identity: PairingIdentity) -> Result<LinkSession, String> {
    let (event_tx, event_rx) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
    let (control_tx, control_rx) = mpsc::channel::<Packet>();
    let worker = std::thread::spawn(move || {
        if let Err(error) = run(port, &identity, &event_tx, &control_rx) {
            let _ = event_tx.send(LinkEvent::Error(error));
        }
    });
    Ok(LinkSession {
        events: event_rx,
        control: control_tx,
        _worker: worker,
    })
}

fn run(
    port: u16,
    identity: &PairingIdentity,
    events: &mpsc::SyncSender<LinkEvent>,
    control: &mpsc::Receiver<Packet>,
) -> Result<(), String> {
    let serial = pick_device()?;
    let forward = adb_command()
        .args([
            "-s",
            &serial,
            "forward",
            &format!("tcp:{port}"),
            &format!("tcp:{port}"),
        ])
        .output()
        .map_err(|e| format!("cannot run adb: {e}"))?;
    if !forward.status.success() {
        return Err(format!(
            "adb forward failed: {}",
            String::from_utf8_lossy(&forward.stderr).trim()
        ));
    }
    let result = run_companion(
        "127.0.0.1",
        port,
        identity,
        None,
        TransportKind::Adb,
        "Android phone (ADB)",
        events,
        control,
    );
    // Always drop the forward again, whatever happened to the session.
    let _ = adb_command()
        .args(["-s", &serial, "forward", "--remove", &format!("tcp:{port}")])
        .output();
    result
}

/// Picks the first authorized device; explains unauthorized / missing ones.
fn pick_device() -> Result<String, String> {
    let output = adb_command()
        .arg("devices")
        .output()
        .map_err(|e| format!("cannot run adb: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "adb devices failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_devices(&String::from_utf8_lossy(&output.stdout))
}

fn parse_devices(text: &str) -> Result<String, String> {
    let mut unauthorized = false;
    let mut authorized = Vec::new();
    for line in text.lines().skip(1) {
        let mut parts = line.split_whitespace();
        let (Some(serial), Some(state)) = (parts.next(), parts.next()) else {
            continue;
        };
        match state {
            "device" => authorized.push(serial.to_string()),
            "unauthorized" => unauthorized = true,
            _ => {}
        }
    }
    if let Some(serial) = authorized.into_iter().next() {
        return Ok(serial);
    }
    if unauthorized {
        return Err(
            "phone is unauthorized for USB debugging: unlock it and accept the debugging prompt, then retry"
                .into(),
        );
    }
    Err(
        "no Android device found by adb: connect the phone, enable USB debugging, then retry"
            .into(),
    )
}

/// Sends one packet without ever blocking the reader thread on a slow
/// consumer: when the bounded queue is full, delta video frames and audio
/// frames are dropped (the consumer detects the gap and requests a
/// keyframe). Configs and keyframes are rare and always delivered.
/// Returns false when the consumer is gone.
fn send_packet(events: &mpsc::SyncSender<LinkEvent>, packet: Packet) -> bool {
    let droppable = matches!(
        packet,
        Packet::Frame { key: false, .. } | Packet::AudioFrame { .. }
    );
    if droppable {
        match events.try_send(LinkEvent::Packet(packet)) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => true, // dropped on purpose
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    } else {
        events.send(LinkEvent::Packet(packet)).is_ok()
    }
}

/// Routes one decoded phone packet: a pairing token becomes its own
/// event for the app to store (it is never forwarded as a stream
/// packet, so it cannot leak towards OBS), everything else goes
/// through the bounded packet queue. Returns false when the
/// consumer is gone.
fn dispatch_packet(events: &mpsc::SyncSender<LinkEvent>, packet: Packet) -> bool {
    match packet {
        Packet::PairingToken(token) => {
            crate::log("pairing token received from phone");
            events.send(LinkEvent::PairingToken(token)).is_ok()
        }
        Packet::Unknown(link_protocol::PACKET_PAIRING_TOKEN, _) => {
            // Malformed token payload (see link-protocol): ignore it
            // and keep streaming; the next connect asks for the code.
            crate::log("ignored malformed pairing token packet from phone");
            true
        }
        packet => send_packet(events, packet),
    }
}

/// Shared companion WebSocket client for ADB (loopback, pairing
/// code/token headers) and Wi-Fi (LAN address of the phone's
/// integrated Live server, pairing code headers). Same packet
/// protocol either way. No `Origin` header is ever sent.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_companion(
    host: &str,
    port: u16,
    identity: &PairingIdentity,
    legacy_wifi_code: Option<&str>,
    kind: TransportKind,
    device_name: &str,
    events: &mpsc::SyncSender<LinkEvent>,
    control: &mpsc::Receiver<Packet>,
) -> Result<(), String> {
    let mut stream = TcpStream::connect((host, port))
        .map_err(|e| format!("cannot reach phone companion endpoint at {host}:{port}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok();
    let _ = stream.set_nodelay(true);
    // Minimal WebSocket client handshake. The phone's server is a small
    // RFC 6455 implementation; frames from the phone are unmasked binary.
    let key_bytes = websocket_key_bytes();
    let key = base64_encode(&key_bytes);
    let expected_accept = websocket_accept(&key);
    let pairing_headers = pairing::handshake_headers(identity, legacy_wifi_code);
    let handshake = format!(
        "GET /companion HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n{pairing_headers}\r\n"
    );
    stream
        .write_all(handshake.as_bytes())
        .map_err(|e| e.to_string())?;

    let mut buffer: Vec<u8> = Vec::new();
    let mut fragmented = Vec::new();
    let mut fragment_open = false;
    let mut chunk = [0u8; 256 * 1024];
    // Read the handshake response headers first. The phone may take a
    // moment to answer, so retry on read timeouts for up to 5 seconds and
    // cap the header size.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let read = match stream.read(&mut chunk) {
            Ok(read) => read,
            Err(e)
                if (e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut)
                    && Instant::now() < deadline =>
            {
                continue;
            }
            Err(e) => return Err(format!("companion handshake failed: {e}")),
        };
        if read == 0 {
            return Err(match kind {
                TransportKind::Wifi => "phone closed the companion connection: on the phone, start LIVE in Wi-Fi mode first, then connect from Camera Link".into(),
                TransportKind::Adb => "phone closed the companion connection: on the phone, start Live in USB (ADB) mode first, then connect from Camera Link".into(),
            });
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > 16 * 1024 && find(&buffer, b"\r\n\r\n").is_none() {
            return Err("companion handshake headers are too large".into());
        }
        if let Some(pos) = find(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..pos]).into_owned();
            let status_line = head.lines().next().unwrap_or("");
            let status: Option<u16> = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok());
            if status != Some(101) {
                // Read the rejection body: pairing failures carry
                // their reason there (pairing_required /
                // pairing_wrong_code / pairing_locked).
                let body = read_rejection_body(&mut stream, &head, &buffer[pos + 4..], deadline);
                if kind == TransportKind::Wifi
                    && matches!(status, Some(401) | Some(403))
                    && !body.contains("pairing_locked")
                {
                    return Err(
                        "Pairing code rejected by the phone: check the 6-digit code shown in LIVE Wi-Fi mode."
                            .into(),
                    );
                }
                if let Some(message) =
                    status.and_then(|code| pairing::handshake_rejection_message(code, &body))
                {
                    return Err(message.into());
                }
                return Err(format!("companion handshake rejected: {status_line}"));
            }
            let headers = head.to_ascii_lowercase();
            if !headers.contains("upgrade: websocket") {
                return Err("companion handshake is missing the WebSocket Upgrade header".into());
            }
            let accept = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-accept")
                    .then(|| value.trim())
            });
            if accept != Some(expected_accept.as_str()) {
                return Err("companion returned an invalid WebSocket handshake accept key".into());
            }
            buffer.drain(..pos + 4);
            break;
        }
    }

    let _ = events.send(LinkEvent::Connected {
        kind,
        device_name: device_name.into(),
    });

    loop {
        // Frames already buffered are dispatched before blocking on
        // the next read: the pairing token (and possibly the first
        // config) can arrive in the same TCP segment as the 101
        // response, and must not wait for further traffic that may
        // not come until transmission starts.
        // Offset-based consumption: draining the front memmoved the whole
        // remaining backlog for every frame.
        let mut offset = 0usize;
        while let Some((opcode_fin, payload_range, consumed)) =
            decode_server_frame(&buffer[offset..])
        {
            let payload = &buffer[offset + payload_range.start..offset + payload_range.end];
            offset += consumed;
            let fin = opcode_fin & 0x80 != 0;
            let opcode = opcode_fin & 0x0F;
            match opcode {
                0xFF => return Err("invalid WebSocket frame from phone".into()),
                0x8 => {
                    let _ = events.send(LinkEvent::Disconnected(
                        "phone closed the WebSocket stream".into(),
                    ));
                    return Ok(());
                }
                0x9 => {
                    // Respond to ping with a masked pong (client frames are masked).
                    let pong = encode_client_control_frame(0xA, payload);
                    if stream.write_all(&pong).is_err() {
                        return Ok(());
                    }
                }
                0xA => {} // pong
                0x2 => {
                    if fragment_open {
                        return Err(
                            "new WebSocket data frame before fragmented message ended".into()
                        );
                    }
                    if fin {
                        if payload.is_empty() {
                            continue;
                        }
                        match decode_packet(payload) {
                            Ok(packet) => {
                                if !dispatch_packet(events, packet) {
                                    return Ok(());
                                }
                            }
                            Err(error) => return Err(format!("invalid ADB packet: {error}")),
                        }
                    } else {
                        // The Android companion currently sends complete messages,
                        // but preserve RFC 6455 compatibility for fragmented frames.
                        fragmented.clear();
                        fragmented.extend_from_slice(payload);
                        if fragmented.len() > link_protocol::MAX_PACKET_BYTES {
                            return Err(
                                "fragmented WebSocket message exceeds the packet limit".into()
                            );
                        }
                        fragment_open = true;
                    }
                }
                0x0 if fragment_open => {
                    fragmented.extend_from_slice(payload);
                    if fragmented.len() > link_protocol::MAX_PACKET_BYTES {
                        return Err("fragmented WebSocket message exceeds the packet limit".into());
                    }
                    if fin {
                        fragment_open = false;
                        match decode_packet(&fragmented) {
                            Ok(packet) => {
                                if !dispatch_packet(events, packet) {
                                    return Ok(());
                                }
                            }
                            Err(error) => {
                                return Err(format!("invalid fragmented ADB packet: {error}"))
                            }
                        }
                        fragmented.clear();
                    }
                }
                0x0 => return Err("unexpected WebSocket continuation frame".into()),
                0x1 => return Err("unexpected text frame from phone".into()),
                _ => {}
            }
        }
        if offset > 0 {
            buffer.drain(..offset);
        }
        loop {
            match control.try_recv() {
                Ok(packet) => {
                    // Client frames must be masked; a zero mask key keeps this simple
                    // while staying RFC-compliant.
                    let payload = link_protocol::encode_packet(&packet);
                    let frame = encode_client_frame(&payload);
                    if stream.write_all(&frame).is_err() {
                        let _ =
                            events.send(LinkEvent::Disconnected("connection write failed".into()));
                        return Ok(());
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                let _ = events.send(LinkEvent::Disconnected("phone closed the stream".into()));
                return Ok(());
            }
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => {
                let _ = events.send(LinkEvent::Disconnected(format!("ADB read failed: {e}")));
                return Ok(());
            }
        }
    }
}

/// Reads the body of a rejected handshake response (already-buffered
/// bytes first, then the socket) up to its `Content-Length`, capped
/// at 16 KiB. Without a content length only the buffered bytes are
/// used, so a keep-alive phone cannot stall the error path. The
/// body is only scanned for the known pairing reason strings; it is
/// never shown to the user or logged.
fn read_rejection_body(
    stream: &mut TcpStream,
    head: &str,
    buffered: &[u8],
    deadline: Instant,
) -> String {
    let content_length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())?
    });
    let wanted = content_length.unwrap_or(0).min(16 * 1024);
    let mut body: Vec<u8> = buffered.iter().copied().take(16 * 1024).collect();
    let mut chunk = [0u8; 4096];
    while body.len() < wanted && Instant::now() < deadline {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// 16 random bytes for Sec-WebSocket-Key (RFC 6455), from time/pid entropy.
fn websocket_key_bytes() -> [u8; 16] {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos ^ ((std::process::id() as u64) << 32) ^ 0x9E37_79B9_7F4A_7C15;
    let mut bytes = [0u8; 16];
    for byte in &mut bytes {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        *byte = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
    }
    bytes
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b[1] & 0xF) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b[2] & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Sec-WebSocket-Accept = base64(sha1(key + RFC 6455 GUID)).
fn websocket_accept(key: &str) -> String {
    let mut data = key.as_bytes().to_vec();
    data.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64_encode(&sha1(&data))
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.as_chunks::<64>().0.iter() {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, value) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&value.to_be_bytes());
    }
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn encode_client_frame(payload: &[u8]) -> Vec<u8> {
    encode_client_control_frame(0x2, payload)
}

fn encode_client_control_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x80 | (opcode & 0x0F)];
    match payload.len() {
        len if len < 126 => frame.push(0x80 | len as u8),
        len if len <= u16::MAX as usize => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(&[0, 0, 0, 0]); // mask key
    frame.extend_from_slice(payload);
    frame
}

/// Decodes one unmasked server WebSocket frame.
/// Returns the opcode, the payload range inside `buffer`, and the consumed
/// byte count. Returning a range avoids copying every frame payload (a 4K
/// keyframe is hundreds of KB) before it is copied once into the packet.
/// The caller handles fragmented binary messages and control frames.
fn decode_server_frame(buffer: &[u8]) -> Option<(u8, std::ops::Range<usize>, usize)> {
    if buffer.len() < 2 {
        return None;
    }
    let first = buffer[0];
    let second = buffer[1];
    let fin = first & 0x80 != 0;
    let rsv = first & 0x70;
    let opcode = first & 0x0F;
    let masked = second & 0x80 != 0;

    // This companion is the WebSocket server: server-to-client frames must
    // be unmasked. Reject extensions/reserved opcodes and fragmented control
    // frames instead of silently consuming malformed bytes.
    if rsv != 0 || masked || !matches!(opcode, 0x0 | 0x1 | 0x2 | 0x8 | 0x9 | 0xA) {
        return Some((0xFF, 0..0, buffer.len()));
    }

    let mut offset = 2;
    let marker = (second & 0x7F) as u64;
    let len = match marker {
        126 => {
            if buffer.len() < offset + 2 {
                return None;
            }
            let value = u16::from_be_bytes([buffer[offset], buffer[offset + 1]]) as u64;
            offset += 2;
            if value < 126 {
                return Some((0xFF, 0..0, buffer.len()));
            }
            value
        }
        127 => {
            if buffer.len() < offset + 8 {
                return None;
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&buffer[offset..offset + 8]);
            offset += 8;
            let value = u64::from_be_bytes(bytes);
            if value < 65_536 || value >> 63 != 0 {
                return Some((0xFF, 0..0, buffer.len()));
            }
            value
        }
        value => value,
    };

    let control = opcode & 0x08 != 0;
    if control && (!fin || len > 125) {
        return Some((0xFF, 0..0, buffer.len()));
    }
    let Ok(payload_len) = usize::try_from(len) else {
        return Some((0xFF, 0..0, buffer.len()));
    };
    // H.264 packets are capped by the shared wire protocol. A frame itself
    // can include the 4-byte prefix and packet payload.
    if payload_len > link_protocol::MAX_PACKET_BYTES + 4 {
        return Some((0xFF, 0..0, buffer.len()));
    }
    if buffer.len() < offset + payload_len {
        return None;
    }
    Some((
        opcode | if fin { 0x80 } else { 0 },
        offset..offset + payload_len,
        offset + payload_len,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_binary_server_frame() {
        let frame = [0x82, 0x03, 1, 2, 3];
        assert_eq!(decode_server_frame(&frame), Some((0x82, 2..5, 5)));
    }

    #[test]
    fn waits_for_a_complete_extended_length_frame() {
        let header = [0x82, 126, 0, 126];
        assert_eq!(decode_server_frame(&header), None);
        let mut complete = header.to_vec();
        complete.extend(std::iter::repeat_n(7, 126));
        let parsed = decode_server_frame(&complete).unwrap();
        assert_eq!(parsed.0, 0x82);
        assert_eq!(parsed.1.len(), 126);
        assert_eq!(parsed.2, complete.len());
    }

    #[test]
    fn parses_ping_and_close_control_frames() {
        assert_eq!(
            decode_server_frame(&[0x89, 0x01, b'P']),
            Some((0x89, 2..3, 3))
        );
        assert_eq!(decode_server_frame(&[0x88, 0x00]), Some((0x88, 2..2, 2)));
    }

    #[test]
    fn rejects_masked_server_frames() {
        assert_eq!(
            decode_server_frame(&[0x82, 0x81, 0, 0, 0, 0, 1]),
            Some((0xFF, 0..0, 7))
        );
    }

    #[test]
    fn rejects_non_canonical_lengths_and_invalid_control_frames() {
        assert_eq!(
            decode_server_frame(&[0x82, 126, 0, 1, 7]),
            Some((0xFF, 0..0, 5))
        );
        assert_eq!(
            decode_server_frame(&[0x09, 126, 0, 126]),
            Some((0xFF, 0..0, 4))
        );
        assert_eq!(decode_server_frame(&[0x83, 0x00]), Some((0xFF, 0..0, 2)));
    }

    #[test]
    fn preserves_non_final_and_final_continuation_flags() {
        assert_eq!(
            decode_server_frame(&[0x02, 0x01, b'a']),
            Some((0x02, 2..3, 3))
        );
        assert_eq!(
            decode_server_frame(&[0x80, 0x01, b'b']),
            Some((0x80, 2..3, 3))
        );
        assert_eq!(
            decode_server_frame(&[0x00, 0x01, b'c']),
            Some((0x00, 2..3, 3))
        );
    }

    #[test]
    fn websocket_accept_matches_rfc6455_example() {
        assert_eq!(
            websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        assert_eq!(base64_encode(&[0u8; 16]).len(), 24);
    }

    #[test]
    fn device_parsing_handles_unauthorized_and_multiple() {
        assert_eq!(
            parse_devices("List of devices attached\nabc123\tdevice\ndef456\tdevice\n").unwrap(),
            "abc123"
        );
        assert!(
            parse_devices("List of devices attached\nabc123\tunauthorized\n")
                .unwrap_err()
                .contains("unauthorized")
        );
        assert!(parse_devices("List of devices attached\n").is_err());
    }

    #[test]
    fn client_control_frames_are_masked() {
        let frame = encode_client_control_frame(0xA, b"ping");
        assert_eq!(frame[0], 0x8A);
        assert_eq!(frame[1] & 0x80, 0x80);
        assert_eq!(&frame[2..6], &[0, 0, 0, 0]);
        assert_eq!(&frame[6..], b"ping");
    }

    #[test]
    fn pairing_token_packet_becomes_its_own_event() {
        let (tx, rx) = mpsc::sync_channel(4);
        let token = "AbC-123_xYzAbC-123_xYz";
        assert!(dispatch_packet(&tx, Packet::PairingToken(token.into())));
        match rx.try_recv().unwrap() {
            LinkEvent::PairingToken(received) => assert_eq!(received, token),
            other => panic!("expected PairingToken event, got {other:?}"),
        }
        // Malformed token packet: ignored, no event, stream continues.
        assert!(dispatch_packet(
            &tx,
            Packet::Unknown(link_protocol::PACKET_PAIRING_TOKEN, vec![1, 2])
        ));
        assert!(rx.try_recv().is_err());
    }

    /// One-shot mock phone: reads the handshake request, hands it to
    /// the test through the returned receiver, then writes `reply`
    /// (computed from the request, e.g. for the accept key).
    fn mock_phone(
        reply: impl FnOnce(&str) -> Vec<u8> + Send + 'static,
    ) -> (u16, mpsc::Receiver<String>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            while find(&request, b"\r\n\r\n").is_none() {
                let read = socket.read(&mut chunk).unwrap();
                assert!(read > 0, "client closed during handshake");
                request.extend_from_slice(&chunk[..read]);
            }
            let request = String::from_utf8(request).unwrap();
            let _ = tx.send(request.clone());
            let _ = socket.write_all(&reply(&request));
            // Give the client a moment to read before closing.
            std::thread::sleep(Duration::from_millis(200));
        });
        (port, rx)
    }

    fn test_identity(auth: crate::pairing::PairingAuth) -> PairingIdentity {
        PairingIdentity {
            device_id: "123e4567-e89b-42d3-a456-426614174000".into(),
            device_name: "Test-PC".into(),
            auth,
        }
    }

    #[test]
    fn handshake_sends_pairing_headers_and_maps_401_body() {
        // Body split across the header boundary: the reason must
        // still be read (Content-Length) and mapped.
        let (port, request_rx) = mock_phone(|_| {
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 18\r\n\r\npairing_wrong_code".to_vec()
        });
        let (event_tx, _event_rx) = mpsc::sync_channel(4);
        let (_control_tx, control_rx) = mpsc::channel::<Packet>();
        let error = run_companion(
            "127.0.0.1",
            port,
            &test_identity(crate::pairing::PairingAuth::Code("123456".into())),
            None,
            TransportKind::Adb,
            "Android phone (ADB)",
            &event_tx,
            &control_rx,
        )
        .unwrap_err();
        assert_eq!(error, crate::pairing::PAIRING_WRONG_CODE_MESSAGE);
        let request = request_rx.recv().unwrap();
        assert!(
            request.starts_with("GET /companion HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(
            request.contains("X-Camera-Link-Code: 123456\r\n"),
            "{request}"
        );
        assert!(
            request.contains("X-Camera-Link-Device: 123e4567-e89b-42d3-a456-426614174000\r\n"),
            "{request}"
        );
        assert!(
            request.contains("X-Camera-Link-Device-Name: Test-PC\r\n"),
            "{request}"
        );
        assert!(
            !request.to_ascii_lowercase().contains("origin:"),
            "Origin must never be sent: {request}"
        );
    }

    #[test]
    fn successful_code_handshake_receives_the_token_packet() {
        let token = "AbC-123_xYzAbC-123_xYz";
        let (port, _request_rx) = mock_phone(move |request| {
            let key = request
                .lines()
                .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap()
                .trim();
            let mut reply = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                websocket_accept(key)
            )
            .into_bytes();
            // First binary packet: [22][token UTF-8].
            let mut payload = vec![link_protocol::PACKET_PAIRING_TOKEN];
            payload.extend_from_slice(token.as_bytes());
            reply.push(0x82);
            reply.push(payload.len() as u8);
            reply.extend_from_slice(&payload);
            reply
        });
        let (event_tx, event_rx) = mpsc::sync_channel(4);
        let (_control_tx, control_rx) = mpsc::channel::<Packet>();
        run_companion(
            "127.0.0.1",
            port,
            &test_identity(crate::pairing::PairingAuth::Code("123456".into())),
            None,
            TransportKind::Adb,
            "Android phone (ADB)",
            &event_tx,
            &control_rx,
        )
        .unwrap();
        match event_rx.recv().unwrap() {
            LinkEvent::Connected { .. } => {}
            other => panic!("expected Connected first, got {other:?}"),
        }
        match event_rx.recv().unwrap() {
            LinkEvent::PairingToken(received) => assert_eq!(received, token),
            other => panic!("expected PairingToken, got {other:?}"),
        }
    }
}
