//! Wi-Fi transport: connects directly to the phone's integrated Live
//! Wi-Fi server (LAN, same companion WebSocket protocol as ADB). No ADB
//! wireless pairing: the phone shows a 6-digit pairing code in LIVE
//! Wi-Fi mode and the desktop sends it as `X-Pairing-Code` (kept for
//! older phones) and as `X-Camera-Link-Code` with the device id/name
//! headers (see [`crate::pairing`]).

use crate::pairing::{PairingAuth, PairingIdentity};
use crate::{adb, LinkEvent, LinkSession, TransportKind};
use link_protocol::Packet;
use std::sync::mpsc;

/// Validates user input before any network attempt: host must be a plain
/// IPv4/hostname without spaces or header injection, code exactly 6 digits.
/// Host-only validation, for saving a recent connection before the
/// pairing code is known.
pub fn validate_host(host: &str) -> Result<(), String> {
    let host = host.trim();
    if host.is_empty()
        || host.len() > 253
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err("enter the phone IP address shown in LIVE Wi-Fi mode".into());
    }
    Ok(())
}

pub fn validate(host: &str, code: &str) -> Result<(), String> {
    validate_host(host)?;
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err("enter the 6-digit pairing code shown on the phone".into());
    }
    Ok(())
}

pub fn connect(host: &str, port: u16, code: &str, device_id: &str) -> Result<LinkSession, String> {
    validate(host, code)?;
    let host = host.trim().to_string();
    let code = code.to_string();
    let identity = PairingIdentity::new(device_id.to_string(), PairingAuth::Code(code.clone()));
    let (event_tx, event_rx) = mpsc::sync_channel(adb::EVENT_QUEUE_CAPACITY);
    let (control_tx, control_rx) = mpsc::channel::<Packet>();
    let worker = std::thread::spawn(move || {
        let name = format!("Android phone (Wi-Fi {host})");
        if let Err(error) = adb::run_companion(
            &host,
            port,
            &identity,
            Some(&code),
            TransportKind::Wifi,
            &name,
            &event_tx,
            &control_rx,
        ) {
            let _ = event_tx.send(LinkEvent::Error(error));
        }
    });
    Ok(LinkSession {
        events: event_rx,
        control: control_tx,
        _worker: worker,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_host_and_code() {
        assert!(validate("192.168.1.20", "123456").is_ok());
        assert!(validate("phone.local", "000001").is_ok());
        assert!(validate("", "123456").is_err());
        assert!(validate("192.168.1.20\r\nX: y", "123456").is_err());
        assert!(validate("192.168.1.20", "12345").is_err());
        assert!(validate("192.168.1.20", "12345a").is_err());
        assert!(validate_host("192.168.1.20").is_ok());
        assert!(validate_host("").is_err());
        assert!(validate_host("192.168.1.20:8765").is_err());
    }
}
