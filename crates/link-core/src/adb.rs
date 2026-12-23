//! ADB fallback transport.
//!
//! Runs `adb reverse tcp:<port> tcp:<port>` and connects to the phone's
//! loopback companion WebSocket (`/companion`, no token: the server binds
//! 127.0.0.1 only and is reachable solely through the cable). Requires USB
//! debugging, which is exactly why this is the fallback and not the default.

use crate::{LinkEvent, LinkSession, TransportKind};
use link_protocol::{decode_packet, Packet};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

pub fn adb_program() -> std::ffi::OsString {
    std::env::var_os("CAMERA_LINK_ADB").unwrap_or_else(|| "adb".into())
}

pub fn adb_available() -> bool {
    Command::new(adb_program())
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn connect(port: u16) -> Result<LinkSession, String> {
    let (event_tx, event_rx) = mpsc::channel();
    let (control_tx, control_rx) = mpsc::channel::<Packet>();
    let worker = std::thread::spawn(move || {
        if let Err(error) = run(port, &event_tx, &control_rx) {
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
    events: &mpsc::Sender<LinkEvent>,
    control: &mpsc::Receiver<Packet>,
) -> Result<(), String> {
    let reverse = Command::new(adb_program())
        .args(["reverse", &format!("tcp:{port}"), &format!("tcp:{port}")])
        .output()
        .map_err(|e| format!("cannot run adb: {e}"))?;
    if !reverse.status.success() {
        return Err(format!(
            "adb reverse failed: {}",
            String::from_utf8_lossy(&reverse.stderr).trim()
        ));
    }

    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|e| format!("cannot reach phone companion endpoint: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok();
    // Minimal WebSocket client handshake. The phone's server is a small
    // RFC 6455 implementation; frames from the phone are unmasked binary.
    let handshake = format!(
        "GET /companion HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: Y2FtZXJhLWxpbms=\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(handshake.as_bytes())
        .map_err(|e| e.to_string())?;

    let mut buffer: Vec<u8> = Vec::new();
    let mut fragmented = Vec::new();
    let mut fragment_open = false;
    let mut chunk = [0u8; 64 * 1024];
    // Read the handshake response headers first.
    loop {
        let read = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if read == 0 {
            return Err("phone closed the companion connection".into());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(pos) = find(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..pos]).into_owned();
            let status_line = head.lines().next().unwrap_or("");
            if !status_line
                .split_whitespace()
                .nth(1)
                .is_some_and(|code| code == "101")
            {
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
            if accept != Some("jy+oRP+p5QVdRg86W6UziozPQVo=") {
                return Err("companion returned an invalid WebSocket handshake accept key".into());
            }
            buffer.drain(..pos + 4);
            break;
        }
    }

    let _ = events.send(LinkEvent::Connected {
        kind: TransportKind::Adb,
        device_name: "Android phone (ADB)".into(),
    });

    loop {
        loop {
            match control.try_recv() {
                Ok(packet) => {
                    // Client frames must be masked; a zero mask key keeps this simple
                    // while staying RFC-compliant.
                    let payload = link_protocol::encode_packet(&packet);
                    let frame = encode_client_frame(&payload);
                    if stream.write_all(&frame).is_err() {
                        let _ = events.send(LinkEvent::Disconnected("ADB write failed".into()));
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
        while let Some((opcode_fin, payload, consumed)) = decode_server_frame(&buffer) {
            buffer.drain(..consumed);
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
                    let pong = encode_client_control_frame(0xA, &payload);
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
                        match decode_packet(&payload) {
                            Ok(packet) => {
                                if events.send(LinkEvent::Packet(packet)).is_err() {
                                    return Ok(());
                                }
                            }
                            Err(error) => return Err(format!("invalid ADB packet: {error}")),
                        }
                    } else {
                        // The Android companion currently sends complete messages,
                        // but preserve RFC 6455 compatibility for fragmented frames.
                        fragmented.clear();
                        fragmented.extend_from_slice(&payload);
                        if fragmented.len() > link_protocol::MAX_PACKET_BYTES {
                            return Err(
                                "fragmented WebSocket message exceeds the packet limit".into()
                            );
                        }
                        fragment_open = true;
                    }
                }
                0x0 if fragment_open => {
                    fragmented.extend_from_slice(&payload);
                    if fragmented.len() > link_protocol::MAX_PACKET_BYTES {
                        return Err("fragmented WebSocket message exceeds the packet limit".into());
                    }
                    if fin {
                        fragment_open = false;
                        match decode_packet(&fragmented) {
                            Ok(packet) => {
                                if events.send(LinkEvent::Packet(packet)).is_err() {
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
    }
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
/// Returns the opcode, payload, and consumed byte count. The caller handles
/// fragmented binary messages and control frames separately.
fn decode_server_frame(buffer: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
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
        return Some((0xFF, Vec::new(), buffer.len()));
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
                return Some((0xFF, Vec::new(), buffer.len()));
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
                return Some((0xFF, Vec::new(), buffer.len()));
            }
            value
        }
        value => value,
    };

    let control = opcode & 0x08 != 0;
    if control && (!fin || len > 125) {
        return Some((0xFF, Vec::new(), buffer.len()));
    }
    let Ok(payload_len) = usize::try_from(len) else {
        return Some((0xFF, Vec::new(), buffer.len()));
    };
    // H.264 packets are capped by the shared wire protocol. A frame itself
    // can include the 4-byte prefix and packet payload.
    if payload_len > link_protocol::MAX_PACKET_BYTES + 4 {
        return Some((0xFF, Vec::new(), buffer.len()));
    }
    if buffer.len() < offset + payload_len {
        return None;
    }
    let payload = buffer[offset..offset + payload_len].to_vec();
    Some((
        opcode | if fin { 0x80 } else { 0 },
        payload,
        offset + payload_len,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_binary_server_frame() {
        let frame = [0x82, 0x03, 1, 2, 3];
        assert_eq!(decode_server_frame(&frame), Some((0x82, vec![1, 2, 3], 5)));
    }

    #[test]
    fn waits_for_a_complete_extended_length_frame() {
        let header = [0x82, 126, 0, 126];
        assert_eq!(decode_server_frame(&header), None);
        let mut complete = header.to_vec();
        complete.extend(std::iter::repeat(7).take(126));
        let parsed = decode_server_frame(&complete).unwrap();
        assert_eq!(parsed.0, 0x82);
        assert_eq!(parsed.1.len(), 126);
        assert_eq!(parsed.2, complete.len());
    }

    #[test]
    fn parses_ping_and_close_control_frames() {
        assert_eq!(
            decode_server_frame(&[0x89, 0x01, b'P']),
            Some((0x89, vec![b'P'], 3))
        );
        assert_eq!(decode_server_frame(&[0x88, 0x00]), Some((0x88, vec![], 2)));
    }

    #[test]
    fn rejects_masked_server_frames() {
        assert_eq!(
            decode_server_frame(&[0x82, 0x81, 0, 0, 0, 0, 1]),
            Some((0xFF, vec![], 7))
        );
    }

    #[test]
    fn rejects_non_canonical_lengths_and_invalid_control_frames() {
        assert_eq!(
            decode_server_frame(&[0x82, 126, 0, 1, 7]),
            Some((0xFF, vec![], 5))
        );
        assert_eq!(
            decode_server_frame(&[0x09, 126, 0, 126]),
            Some((0xFF, vec![], 4))
        );
        assert_eq!(decode_server_frame(&[0x83, 0x00]), Some((0xFF, vec![], 2)));
    }

    #[test]
    fn preserves_non_final_and_final_continuation_flags() {
        assert_eq!(
            decode_server_frame(&[0x02, 0x01, b'a']),
            Some((0x02, vec![b'a'], 3))
        );
        assert_eq!(
            decode_server_frame(&[0x80, 0x01, b'b']),
            Some((0x80, vec![b'b'], 3))
        );
        assert_eq!(
            decode_server_frame(&[0x00, 0x01, b'c']),
            Some((0x00, vec![b'c'], 3))
        );
    }

    #[test]
    fn client_control_frames_are_masked() {
        let frame = encode_client_control_frame(0xA, b"ping");
        assert_eq!(frame[0], 0x8A);
        assert_eq!(frame[1] & 0x80, 0x80);
        assert_eq!(&frame[2..6], &[0, 0, 0, 0]);
        assert_eq!(&frame[6..], b"ping");
    }
}
