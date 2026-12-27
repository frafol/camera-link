//! Transport between Camera Link desktop and the Camera Android app.
//!
//! Two transports to the phone companion WebSocket server: ADB
//! (`adb forward` to loopback, USB debugging required, pairing code
//! on first connect and a trusted token after that - see
//! [`pairing`]) and Wi-Fi (the phone's integrated Live Wi-Fi server
//! on the LAN, pairing code required, no ADB pairing involved).

pub mod adb;
pub mod pairing;
pub mod update;
pub mod wifi;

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
    Adb,
    Wifi,
}

impl TransportKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Adb => "USB (ADB)",
            Self::Wifi => "Wi-Fi",
        }
    }
}

pub enum LinkEvent {
    Connected {
        kind: TransportKind,
        device_name: String,
    },
    Packet(Packet),
    /// Trusted-device token issued by the phone after a successful
    /// pairing-code handshake. The app stores it in its local config
    /// and authenticates with it from then on. Never logged, never
    /// republished towards OBS.
    PairingToken(String),
    Disconnected(String),
    Error(String),
}

// Manual Debug: the pairing token must never reach a log line.
impl std::fmt::Debug for LinkEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connected { kind, device_name } => f
                .debug_struct("Connected")
                .field("kind", kind)
                .field("device_name", device_name)
                .finish(),
            Self::Packet(packet) => f.debug_tuple("Packet").field(packet).finish(),
            Self::PairingToken(_) => f.write_str("PairingToken(<redacted>)"),
            Self::Disconnected(reason) => f.debug_tuple("Disconnected").field(reason).finish(),
            Self::Error(error) => f.debug_tuple("Error").field(error).finish(),
        }
    }
}

/// A running transport: packets arrive on `events`, control packets are sent
/// through `control`. Dropping the handle stops the worker thread.
pub struct LinkSession {
    pub events: Receiver<LinkEvent>,
    pub control: Sender<Packet>,
    _worker: std::thread::JoinHandle<()>,
}
