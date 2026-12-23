//! Android Open Accessory host implementation.
//!
//! Handshake (AOA 1.0): GET_PROTOCOL (51), SEND_STRING (52) for manufacturer,
//! model, description, version, URI and serial, then START (53). The phone
//! re-enumerates as Google VID 0x18D1, PID 0x2D00 (accessory) or 0x2D01
//! (accessory + ADB), and the app receives a `UsbAccessory` stream. The
//! manufacturer/model strings must match the accessory filter declared in
//! the Android app (`res/xml/accessory_filter.xml`).

use crate::{LinkEvent, LinkSession, TransportKind};
use link_protocol::{encode_message, starts_message, MessageDecoder, Packet};
use rusb::{
    Context, Device, DeviceHandle, Direction, Recipient, RequestType, TransferType, UsbContext,
};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Bytes read from the phone during the current AOA session (diagnostics).
pub static RX_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub const GOOGLE_VID: u16 = 0x18D1;

/// USB vendor IDs of common Android manufacturers (Motorola, Samsung,
/// Google, Xiaomi, OnePlus, Huawei, Sony, LG, HTC, ASUS, Nokia/HMD, OPPO,
/// vivo, realme, Nothing, Fairphone, Lenovo, ZTE, TCL, Honor).
const ANDROID_VENDOR_IDS: &[u16] = &[
    0x22B8, 0x04E8, 0x18D1, 0x2717, 0x2A70, 0x12D1, 0x0FCE, 0x1004, 0x0BB4, 0x0B05, 0x0421, 0x22D9,
    0x2D95, 0x2E04, 0x17EF, 0x19D2, 0x1BBB, 0x339B, 0x0E8D, 0x05C6, 0x2A70,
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

/// Creates a libusb context, preferring the UsbDk backend on Windows when
/// installed so phones can be accessed without replacing MTP/ADB drivers.
fn create_context() -> Result<(Context, bool), String> {
    let context = Context::new().map_err(|e| e.to_string())?;
    #[cfg(target_os = "windows")]
    {
        let res = unsafe {
            rusb::ffi::libusb_set_option(
                context.as_raw(),
                rusb::ffi::constants::LIBUSB_OPTION_USE_USBDK,
            )
        };
        return Ok((context, res == rusb::ffi::constants::LIBUSB_SUCCESS));
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok((context, false))
    }
}

/// Returns true when the UsbDk filter driver backend is active on Windows.
pub fn is_usbdk_available() -> bool {
    create_context().map(|(_, usbdk)| usbdk).unwrap_or(false)
}

/// Lists USB devices that could be an Android phone: already in accessory
/// mode, or answering the AOA GET_PROTOCOL request. Probing sends a single
/// vendor control transfer; non-Android devices simply do not answer it.
pub fn scan() -> Result<Vec<UsbCandidate>, String> {
    let (context, usbdk_active) = create_context()?;
    let mut candidates = Vec::new();
    for device in context.devices().map_err(|e| e.to_string())?.iter() {
        let descriptor = match device.device_descriptor() {
            Ok(d) => d,
            Err(_) => continue,
        };
        let (vid, pid) = (descriptor.vendor_id(), descriptor.product_id());
        let already_accessory =
            vid == GOOGLE_VID && (pid == ACCESSORY_PID || pid == ACCESSORY_ADB_PID);
        let known_android = ANDROID_VENDOR_IDS.contains(&vid);
        // Only probe known Android vendors: sending vendor requests to every
        // hub/HID/storage device on the bus is noise at best.
        let aoa_capable = already_accessory || (known_android && probe_aoa(&device).is_some());
        // On Windows without UsbDk the phone is usually bound to the MTP driver,
        // so opening it for the probe fails even though it is right there. Still
        // list known Android vendors so clicking Connect can install UsbDk first.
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
            needs_driver_setup: if already_accessory {
                !accessory_claimable(&device)
            } else {
                cfg!(target_os = "windows") && !usbdk_active && !aoa_capable
            },
        });
    }
    Ok(candidates)
}

fn accessory_claimable<T: UsbContext>(device: &Device<T>) -> bool {
    let Ok(endpoints) = bulk_endpoints(device) else {
        return false;
    };
    let Ok(handle) = device.open() else {
        return false;
    };
    let _ = handle.set_auto_detach_kernel_driver(true);
    handle.claim_interface(endpoints.interface).is_ok()
}

/// Distinct, platform-correct messages for the common libusb failures.
fn aoa_error(context: &str, error: rusb::Error) -> String {
    match error {
        rusb::Error::NotFound => {
            #[cfg(target_os = "windows")]
            {
                format!("{context}: USB device could not be opened (Entity not found). Make sure the UsbDk driver is installed and reconnect the cable.")
            }
            #[cfg(not(target_os = "windows"))]
            {
                format!("{context}: the phone did not answer the accessory handshake (Entity not found). Reconnect the cable and make sure Camera is open in LIVE USB mode.")
            }
        }
        rusb::Error::NotSupported => format!(
            "{context}: this phone does not support Android Open Accessory mode. Use the ADB fallback instead."
        ),
        rusb::Error::Access => {
            #[cfg(target_os = "linux")]
            {
                format!("{context}: permission denied opening the phone. Install the udev rule (51-camera-link.rules), reconnect the cable, then scan again.")
            }
            #[cfg(not(target_os = "linux"))]
            {
                format!("{context}: permission denied opening the phone. Unlock it, approve the accessory prompt, then retry.")
            }
        }
        rusb::Error::Other => {
            #[cfg(target_os = "windows")]
            {
                format!("{context}: USB driver error (Other). If you just installed UsbDk, restart your computer once, then reconnect the cable. Alternatively, use the ADB fallback.")
            }
            #[cfg(not(target_os = "windows"))]
            {
                format!("{context}: USB error (Other). Reconnect the cable and retry.")
            }
        }
        other => format!("{context}: {other}"),
    }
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
            aoa_error(
                &format!("USB accessory handshake failed at AOA SEND_STRING {index}"),
                e,
            )
        })?;
    Ok(())
}

fn start_accessory_mode<T: UsbContext>(device: &Device<T>) -> Result<(), String> {
    let handle = device
        .open()
        .map_err(|e| aoa_error("cannot open phone", e))?;
    // AOA 1.0 requires GET_PROTOCOL (51) before SEND_STRING/START on some
    // Android devices to initialize the accessory state machine.
    let mut proto = [0u8; 2];
    let read = handle
        .read_control(
            rusb::request_type(Direction::In, RequestType::Vendor, Recipient::Device),
            51,
            0,
            0,
            &mut proto,
            Duration::from_millis(500),
        )
        .map_err(|e| aoa_error("AOA GET_PROTOCOL failed", e))?;
    if read != 2 || u16::from_le_bytes(proto) < 1 {
        return Err(
            "this phone does not support Android Open Accessory mode. Use the ADB fallback instead."
                .into(),
        );
    }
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
        .map_err(|e| aoa_error("AOA START failed", e))?;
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
        crate::log(&format!(
            "connect v{} {:04x}:{:04x} accessory={} usbdk={}",
            env!("CARGO_PKG_VERSION"),
            candidate.vid,
            candidate.pid,
            candidate.already_accessory,
            is_usbdk_available(),
        ));
        if let Err(error) = run(candidate, &event_tx, &control_rx) {
            crate::log(&format!("error: {error}"));
            let _ = event_tx.send(LinkEvent::Error(error));
        }
    });
    Ok(LinkSession {
        events: event_rx,
        control: control_tx,
        _worker: worker,
    })
}

fn find_existing_accessory(context: &Context) -> Option<Device<Context>> {
    context.devices().ok()?.iter().find(|device| {
        device
            .device_descriptor()
            .map(|d| {
                d.vendor_id() == GOOGLE_VID
                    && (d.product_id() == ACCESSORY_PID || d.product_id() == ACCESSORY_ADB_PID)
            })
            .unwrap_or(false)
    })
}

/// Guards against sending AOA START (53) repeatedly within a short window,
/// which causes Android to fire USB_ACCESSORY_ATTACHED and re-open the Camera
/// app multiple times. Only a START that succeeded arms the cooldown, so a
/// failed attempt can be retried immediately.
static LAST_START: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

fn start_recently_sent() -> bool {
    LAST_START
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|sent| sent.elapsed() < Duration::from_secs(15))
}

fn mark_start_sent() {
    *LAST_START.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}

fn run(
    candidate: UsbCandidate,
    events: &mpsc::Sender<LinkEvent>,
    control: &mpsc::Receiver<Packet>,
) -> Result<(), String> {
    let (context, _) = create_context()?;
    // Never send AOA START if an accessory device is already present on the bus:
    // re-sending START fires USB_ACCESSORY_ATTACHED again on Android and opens
    // the Camera app repeatedly.
    let mut accessory = find_existing_accessory(&context);
    if accessory.is_none() && !candidate.already_accessory && !start_recently_sent() {
        let device = find_device(
            &context,
            candidate.bus,
            candidate.address,
            candidate.vid,
            candidate.pid,
        )
        .ok_or("phone disappeared before accessory switch")?;
        start_accessory_mode(&device)?;
        mark_start_sent();
        crate::log("AOA START sent");
        drop(device);
        // Give the phone a moment to detach and re-enumerate in accessory mode.
        std::thread::sleep(Duration::from_millis(400));
    }

    // The phone re-enumerates as 18d1:2d00/2d01; poll for it.
    if accessory.is_none() {
        for _ in 0..60 {
            if matches!(control.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                return Ok(());
            }
            if let Some(found) = find_existing_accessory(&context) {
                accessory = Some(found);
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let device = accessory.ok_or_else(|| {
        #[cfg(target_os = "windows")]
        {
            "phone did not enter accessory mode. Make sure the phone is unlocked and try again, or use the ADB fallback.".to_string()
        }
        #[cfg(not(target_os = "windows"))]
        {
            "phone did not enter accessory mode. Reconnect the cable, unlock the phone, and approve the accessory prompt.".to_string()
        }
    })?;
    crate::log("accessory device found");
    let endpoints = bulk_endpoints(&device)?;
    // On Windows, PnP/UsbDk can take a few hundred milliseconds after the new
    // 18d1:2d00/2d01 device node appears before open/claim succeeds.
    let handle = {
        let mut last_err = None;
        let mut opened = None;
        for _ in 0..15 {
            match device.open() {
                Ok(h) => {
                    let _ = h.set_auto_detach_kernel_driver(true);
                    match h.claim_interface(endpoints.interface) {
                        Ok(()) => {
                            opened = Some(h);
                            break;
                        }
                        Err(
                            e @ (rusb::Error::NotFound | rusb::Error::Access | rusb::Error::Busy),
                        ) => {
                            last_err = Some(("cannot claim accessory interface", e));
                        }
                        Err(e) => return Err(aoa_error("cannot claim accessory interface", e)),
                    }
                }
                Err(e @ (rusb::Error::NotFound | rusb::Error::Access | rusb::Error::Busy)) => {
                    last_err = Some(("cannot open accessory", e));
                }
                Err(e) => return Err(aoa_error("cannot open accessory", e)),
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        match opened {
            Some(h) => h,
            None => {
                let (ctx_msg, err) =
                    last_err.unwrap_or(("cannot open accessory", rusb::Error::NotFound));
                return Err(aoa_error(ctx_msg, err));
            }
        }
    };

    let hello = encode_message(&Packet::Hello(format!(
        "{{\"app\":\"camera-link\",\"version\":\"{}\"}}",
        env!("CARGO_PKG_VERSION")
    )));
    // The Android app may not have opened the accessory stream yet (first
    // connection waits on the user's prompt). Retry Hello until the user
    // approves the prompt or disconnects.
    crate::log("interface claimed, sending hello");
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut last_logged = None;
    loop {
        match handle.write_bulk(endpoints.write, &hello, Duration::from_millis(500)) {
            Ok(_) => break,
            Err(error @ (rusb::Error::Timeout | rusb::Error::Io | rusb::Error::Pipe))
                if Instant::now() < deadline =>
            {
                // The phone only opens the accessory stream once LIVE is
                // started in USB (Camera Link) mode; until then bulk writes
                // stall or fail with I/O errors. Keep waiting for the user,
                // clearing the endpoint only when it is really halted: a
                // clear on a healthy pipe resets its data toggle.
                if last_logged != Some(error) {
                    crate::log(&format!("hello not accepted yet: {error}"));
                    last_logged = Some(error);
                }
                if error == rusb::Error::Pipe {
                    let _ = handle.clear_halt(endpoints.write);
                }
                match control.try_recv() {
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    _ => std::thread::sleep(Duration::from_millis(250)),
                }
            }
            Err(error) => {
                return Err(aoa_error(
                    "could not initialize USB accessory: approve the prompt on the phone and start LIVE in USB (Camera Link) mode, then retry",
                    error,
                ));
            }
        }
    }
    crate::log("hello accepted, waiting for video");
    let _ = events.send(LinkEvent::Connected {
        kind: TransportKind::Aoa,
        device_name: candidate.name.clone(),
    });

    let mut decoder = MessageDecoder::new();
    RX_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
    // Same size as the chunks the Android accessory driver sends.
    let mut buffer = vec![0u8; 16 * 1024];
    let mut read_failures = 0u32;
    // Reconnecting while the phone is already transmitting can start reading
    // in the middle of a message: skip until a read begins on a header.
    let mut synced = false;
    let mut sync_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        loop {
            match control.try_recv() {
                Ok(packet) => {
                    match handle.write_bulk(
                        endpoints.write,
                        &encode_message(&packet),
                        Duration::from_secs(2),
                    ) {
                        Ok(_) => {}
                        // A busy phone may not read in time: losing one control
                        // packet is no reason to drop the video.
                        Err(rusb::Error::Timeout) => {
                            crate::log("control packet timed out");
                        }
                        Err(error) => {
                            crate::log(&format!("USB write failed: {error}"));
                            let _ = events.send(LinkEvent::Disconnected(format!(
                                "USB write failed: {error}"
                            )));
                            return Ok(());
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        // A longer timeout means fewer cancelled transfers while the phone is
        // idle, which some Windows USB drivers report as errors.
        match handle.read_bulk(endpoints.read, &mut buffer, Duration::from_secs(1)) {
            Ok(read) if read > 0 => {
                read_failures = 0;
                if RX_BYTES.fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed) == 0 {
                    crate::log(&format!(
                        "first USB read: {read} bytes, starts {:02x?}",
                        &buffer[..read.min(8)]
                    ));
                }
                if !synced {
                    if !starts_message(&buffer[..read]) {
                        if Instant::now() > sync_deadline {
                            return Err("protocol error: no valid data from the phone".into());
                        }
                        continue;
                    }
                    synced = true;
                    crate::log("first video data received");
                }
                decoder.feed(&buffer[..read]);
                loop {
                    match decoder.next_packet() {
                        Ok(Some(packet)) => {
                            if events.send(LinkEvent::Packet(packet)).is_err() {
                                return Ok(());
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            decoder = MessageDecoder::new();
                            synced = false;
                            let _ = handle.write_bulk(
                                endpoints.write,
                                &encode_message(&Packet::RequestKeyframe),
                                Duration::from_millis(500),
                            );
                            break;
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(rusb::Error::Timeout) => {}
            Err(error) => {
                read_failures += 1;
                crate::log(&format!("USB read error {read_failures}: {error}"));
                if error == rusb::Error::NoDevice || read_failures >= 20 {
                    let _ =
                        events.send(LinkEvent::Disconnected(format!("USB read failed: {error}")));
                    return Ok(());
                }
                // A single failed transfer is recoverable: clear the pipe,
                // then resynchronise, since bytes may have been lost.
                let _ = handle.clear_halt(endpoints.read);
                std::thread::sleep(Duration::from_millis(200));
                decoder = MessageDecoder::new();
                synced = false;
                sync_deadline = Instant::now() + Duration::from_secs(10);
                let _ = handle.write_bulk(
                    endpoints.write,
                    &encode_message(&Packet::RequestKeyframe),
                    Duration::from_millis(500),
                );
            }
        }
    }
}

fn find_device(
    context: &Context,
    bus: u8,
    address: u8,
    vid: u16,
    pid: u16,
) -> Option<Device<Context>> {
    let devices = context.devices().ok()?;
    let list = devices.iter().collect::<Vec<_>>();
    if let Some(exact) = list
        .iter()
        .find(|d| d.bus_number() == bus && d.address() == address)
    {
        return Some(exact.clone());
    }
    list.into_iter().find(|d| {
        d.device_descriptor()
            .map(|desc| desc.vendor_id() == vid && desc.product_id() == pid)
            .unwrap_or(false)
    })
}
