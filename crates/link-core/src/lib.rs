//! Transports between Camera Link desktop and the Camera Android app.
//!
//! Primary: Android Open Accessory (AOA) over USB bulk endpoints. No USB
//! debugging, no tethering, no network. Fallback: ADB reverse to the phone's
//! loopback WebSocket server, for the rare device/driver combination where
//! AOA cannot be claimed (notably Windows before the one-time WinUSB binding).

pub mod adb;
pub mod aoa;
pub mod update;

/// Path of the diagnostic log, in the system temporary directory.
pub fn log_path() -> std::path::PathBuf {
    std::env::temp_dir().join("camera-link.log")
}

/// Appends one timestamped line (seconds since the process started logging)
/// to the diagnostic log. The file restarts once it passes 1 MB.
pub fn log(message: &str) {
    use std::io::Write;
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let elapsed = START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f32();
    let path = log_path();
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1_000_000) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "[{}] {elapsed:8.3} {message}", std::process::id());
    }
}

use link_protocol::Packet;
use std::sync::mpsc::{Receiver, Sender};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Aoa,
    Adb,
}

impl TransportKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Aoa => "USB (Camera Link)",
            Self::Adb => "USB (ADB fallback)",
        }
    }
}

#[derive(Debug)]
pub enum LinkEvent {
    Connected {
        kind: TransportKind,
        device_name: String,
    },
    Packet(Packet),
    Disconnected(String),
    Error(String),
}

/// A running transport: packets arrive on `events`, control packets are sent
/// through `control`. Dropping the handle stops the worker thread.
pub struct LinkSession {
    pub events: Receiver<LinkEvent>,
    pub control: Sender<Packet>,
    _worker: std::thread::JoinHandle<()>,
}
