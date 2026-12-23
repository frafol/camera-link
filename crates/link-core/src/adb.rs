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
            if !head.contains("101") {
                return Err(format!(
                    "companion handshake rejected: {}",
                    head.lines().next().unwrap_or("")
                ));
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
        while let Ok(packet) = control.try_recv() {
            // Client frames must be masked; a zero mask key keeps this simple
            // while staying RFC-compliant.
            let payload = link_protocol::encode_packet(&packet);
            let frame = encode_client_frame(&payload);
            if stream.write_all(&frame).is_err() {
                let _ = events.send(LinkEvent::Disconnected("ADB write failed".into()));
                return Ok(());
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
        while let Some((payload, consumed)) = decode_server_frame(&buffer) {
            buffer.drain(..consumed);
            if let Ok(packet) = decode_packet(&payload) {
                if events.send(LinkEvent::Packet(packet)).is_err() {
                    return Ok(());
                }
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn encode_client_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x82];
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

/// Decodes one unmasked server frame; returns payload and bytes consumed.
fn decode_server_frame(buffer: &[u8]) -> Option<(Vec<u8>, usize)> {
    if buffer.len() < 2 {
        return None;
    }
    let opcode = buffer[0] & 0x0F;
    let mut offset = 2;
    let mut len = (buffer[1] & 0x7F) as usize;
    if len == 126 {
        if buffer.len() < offset + 2 {
            return None;
        }
        len = u16::from_be_bytes([buffer[offset], buffer[offset + 1]]) as usize;
        offset += 2;
    } else if len == 127 {
        if buffer.len() < offset + 8 {
            return None;
        }
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&buffer[offset..offset + 8]);
        len = u64::from_be_bytes(bytes) as usize;
        offset += 8;
    }
    if buffer.len() < offset + len {
        return None;
    }
    let payload = buffer[offset..offset + len].to_vec();
    // Only binary frames carry packets; ping/close payloads are dropped by
    // returning an empty payload the caller cannot decode.
    let payload = if opcode == 0x2 { payload } else { Vec::new() };
    Some((payload, offset + len))
}
