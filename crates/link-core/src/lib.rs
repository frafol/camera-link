//! Transports between Camera Link desktop and the Camera Android app.
//!
//! Primary: Android Open Accessory (AOA) over USB bulk endpoints. No USB
//! debugging, no tethering, no network. Fallback: ADB reverse to the phone's
//! loopback WebSocket server, for the rare device/driver combination where
//! AOA cannot be claimed (notably Windows before the one-time WinUSB binding).

pub mod adb;
pub mod aoa;
pub mod update;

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
