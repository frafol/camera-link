//! Android Open Accessory host implementation.
//!
//! Handshake (AOA 1.0): GET_PROTOCOL (51), SEND_STRING (52) for manufacturer,
//! model, description, version, URI and serial, then START (53). The phone
//! re-enumerates as Google VID 0x18D1, PID 0x2D00 (accessory) or 0x2D01
//! (accessory + ADB), and the app receives a `UsbAccessory` stream. The
//! manufacturer/model strings must match the accessory filter declared in
//! the Android app (`res/xml/accessory_filter.xml`).

use crate::{LinkEvent, LinkSession, TransportKind};
use link_protocol::{encode_message, MessageDecoder, Packet};
use rusb::{
    Context, Device, DeviceHandle, Direction, Recipient, RequestType, TransferType, UsbContext,
};
use std::sync::mpsc;
use std::time::Duration;

pub const GOOGLE_VID: u16 = 0x18D1;

/// USB vendor IDs of common Android manufacturers (Motorola, Samsung,
/// Google, Xiaomi, OnePlus, Huawei, Sony, LG, HTC, ASUS, Nokia/HMD, OPPO,
/// vivo, realme, Nothing, Fairphone, Lenovo, ZTE, TCL, Honor).
const ANDROID_VENDOR_IDS: &[u16] = &[
    0x22B8, 0x04E8, 0x18D1, 0x2717, 0x2A70, 0x12D1, 0x0FCE, 0x1004, 0x0BB4, 0x0B05, 0x0421, 0x22D9,
    0x2D95, 0x2E04, 0x17EF, 0x19D2, 0x1BBB, 0x339B,
];
pub const ACCESSORY_PID: u16 = 0x2D00;
pub const ACCESSORY_ADB_PID: u16 = 0x2D01;

const MANUFACTURER: &str = "frafol";
const MODEL: &str = "Camera Link";
const DESCRIPTION: &str = "Camera live view over USB";
const VERSION: &str = "1.0";
const URI: &str = "https://github.com/frafol/camera-link";
const SERIAL: &str = "camera-link-1";

#[derive(Debug, Clone)]
pub struct UsbCandidate {
    pub vid: u16,
    pub pid: u16,
    pub bus: u8,
    pub address: u8,
    pub already_accessory: bool,
    pub name: String,
    /// True when the device looks like an Android phone but the AOA probe
    /// could not run, typically because Windows bound it to the MTP driver
    /// instead of WinUSB. Connecting may still work after driver setup.
    pub needs_driver_setup: bool,
}

/// Lists USB devices that could be an Android phone: already in accessory
/// mode, or answering the AOA GET_PROTOCOL request. Probing sends a single
/// vendor control transfer; non-Android devices simply do not answer it.
pub fn scan() -> Result<Vec<UsbCandidate>, String> {
    let context = Context::new().map_err(|e| e.to_string())?;
    let mut candidates = Vec::new();
    for device in context.devices().map_err(|e| e.to_string())?.iter() {
        let descriptor = match device.device_descriptor() {
            Ok(d) => d,
            Err(_) => continue,
        };
        let (vid, pid) = (descriptor.vendor_id(), descriptor.product_id());
        let already_accessory =
            vid == GOOGLE_VID && (pid == ACCESSORY_PID || pid == ACCESSORY_ADB_PID);
        let aoa_capable = already_accessory || probe_aoa(&device).is_some();
        // On Windows the phone is usually bound to the MTP driver, so opening
        // it for the probe fails even though it is right there. Still list
        // known Android vendors so the UI can explain the driver step instead
        // of claiming no phone exists.
        let known_android = ANDROID_VENDOR_IDS.contains(&vid);
        if !aoa_capable && !known_android {
            continue;
        }
        let name = device
            .open()
            .ok()
            .and_then(|handle| handle.read_product_string_ascii(&descriptor).ok())
            .unwrap_or_else(|| format!("Android device {vid:04x}:{pid:04x}"));
        candidates.push(UsbCandidate {
            vid,
            pid,
            bus: device.bus_number(),
            address: device.address(),
            already_accessory,
            name,
            needs_driver_setup: !aoa_capable,
        });
    }
    Ok(candidates)
}

fn probe_aoa<T: UsbContext>(device: &Device<T>) -> Option<u16> {
    let handle = device.open().ok()?;
    let mut buffer = [0u8; 2];
    let read = handle
        .read_control(
            rusb::request_type(Direction::In, RequestType::Vendor, Recipient::Device),
            51, // GET_PROTOCOL
            0,
            0,
            &mut buffer,
            Duration::from_millis(300),
        )
        .ok()?;
    if read != 2 {
        return None;
    }
    let version = u16::from_le_bytes(buffer);
    (version >= 1).then_some(version)
}

fn send_string<T: UsbContext>(
    handle: &DeviceHandle<T>,
    index: u16,
    value: &str,
) -> Result<(), String> {
    let mut data = value.as_bytes().to_vec();
    data.push(0);
    handle
        .write_control(
            rusb::request_type(Direction::Out, RequestType::Vendor, Recipient::Device),
            52, // SEND_STRING
            0,
            index,
            &data,
            Duration::from_millis(500),
        )
        .map_err(|e| {
            format!(
                "USB accessory handshake failed ({e}) at AOA SEND_STRING {index}. On Windows, install the WinUSB driver once and reconnect the cable."
            )
        })?;
    Ok(())
}

fn start_accessory_mode<T: UsbContext>(device: &Device<T>) -> Result<(), String> {
    let handle = device
        .open()
        .map_err(|e| format!("cannot open phone: {e}"))?;
    for (index, value) in [MANUFACTURER, MODEL, DESCRIPTION, VERSION, URI, SERIAL]
        .iter()
        .enumerate()
    {
        send_string(&handle, index as u16, value)?;
    }
    handle
        .write_control(
            rusb::request_type(Direction::Out, RequestType::Vendor, Recipient::Device),
            53, // START
            0,
            0,
            &[],
            Duration::from_millis(500),
        )
        .map_err(|e| format!("AOA START failed: {e}"))?;
    Ok(())
}

struct BulkEndpoints {
    interface: u8,
    read: u8,
    write: u8,
}

fn bulk_endpoints<T: UsbContext>(device: &Device<T>) -> Result<BulkEndpoints, String> {
    let config = device
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    for interface in config.interfaces() {
        for descriptor in interface.descriptors() {
            let mut read = None;
            let mut write = None;
            for endpoint in descriptor.endpoint_descriptors() {
                if endpoint.transfer_type() != TransferType::Bulk {
                    continue;
                }
                match endpoint.direction() {
                    Direction::In => read = Some(endpoint.address()),
                    Direction::Out => write = Some(endpoint.address()),
                }
            }
            if let (Some(read), Some(write)) = (read, write) {
                return Ok(BulkEndpoints {
                    interface: interface.number(),
                    read,
                    write,
                });
            }
        }
    }
    Err("accessory bulk endpoints not found".into())
}

/// Connects to the candidate: switches it into accessory mode when needed,
/// waits for re-enumeration, then streams packets on a worker thread.
pub fn connect(candidate: UsbCandidate) -> Result<LinkSession, String> {
    let (event_tx, event_rx) = mpsc::channel();
    let (control_tx, control_rx) = mpsc::channel::<Packet>();
    let worker = std::thread::spawn(move || {
        if let Err(error) = run(candidate, &event_tx, &control_rx) {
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
    candidate: UsbCandidate,
    events: &mpsc::Sender<LinkEvent>,
    control: &mpsc::Receiver<Packet>,
) -> Result<(), String> {
    let context = Context::new().map_err(|e| e.to_string())?;
    if !candidate.already_accessory {
        let device = find_device(&context, candidate.bus, candidate.address)
            .ok_or("phone disappeared before accessory switch")?;
        start_accessory_mode(&device)?;
    }

    // The phone re-enumerates as 18d1:2d00/2d01; poll for it.
    let mut accessory = None;
    for _ in 0..50 {
        for device in context.devices().map_err(|e| e.to_string())?.iter() {
            if let Ok(d) = device.device_descriptor() {
                if d.vendor_id() == GOOGLE_VID
                    && (d.product_id() == ACCESSORY_PID || d.product_id() == ACCESSORY_ADB_PID)
                {
                    accessory = Some(device);
                    break;
                }
            }
        }
        if accessory.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let device = accessory.ok_or(
        "phone did not enter accessory mode. On Windows this usually means the one-time \
         WinUSB driver binding is still missing; use the ADB fallback or run the driver setup.",
    )?;
    let endpoints = bulk_endpoints(&device)?;
    let handle = device
        .open()
        .map_err(|e| format!("cannot open accessory: {e}"))?;
    // Linux/macOS: detach kernel drivers (MTP etc.) holding the interface.
    let _ = handle.set_auto_detach_kernel_driver(true);
    handle
        .claim_interface(endpoints.interface)
        .map_err(|e| format!("cannot claim accessory interface: {e}"))?;

    let _ = events.send(LinkEvent::Connected {
        kind: TransportKind::Aoa,
        device_name: candidate.name.clone(),
    });
    let hello = encode_message(&Packet::Hello(format!(
        "{{\"app\":\"camera-link\",\"version\":\"{}\"}}",
        env!("CARGO_PKG_VERSION")
    )));
    handle
        .write_bulk(endpoints.write, &hello, Duration::from_secs(2))
        .map_err(|error| format!("could not initialize USB accessory: {error}"))?;

    let mut decoder = MessageDecoder::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        loop {
            match control.try_recv() {
                Ok(packet) => {
                    if handle
                        .write_bulk(
                            endpoints.write,
                            &encode_message(&packet),
                            Duration::from_secs(2),
                        )
                        .is_err()
                    {
                        let _ = events.send(LinkEvent::Disconnected("USB write failed".into()));
                        return Ok(());
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        match handle.read_bulk(endpoints.read, &mut buffer, Duration::from_millis(250)) {
            Ok(read) if read > 0 => {
                decoder.feed(&buffer[..read]);
                loop {
                    match decoder.next_packet() {
                        Ok(Some(packet)) => {
                            if events.send(LinkEvent::Packet(packet)).is_err() {
                                return Ok(());
                            }
                        }
                        Ok(None) => break,
                        Err(error) => return Err(format!("protocol error: {error}")),
                    }
                }
            }
            Ok(_) => {}
            Err(rusb::Error::Timeout) => {}
            Err(error) => {
                let _ = events.send(LinkEvent::Disconnected(format!("USB read failed: {error}")));
                return Ok(());
            }
        }
    }
}

fn find_device(context: &Context, bus: u8, address: u8) -> Option<Device<Context>> {
    context
        .devices()
        .ok()?
        .iter()
        .find(|d| d.bus_number() == bus && d.address() == address)
}
