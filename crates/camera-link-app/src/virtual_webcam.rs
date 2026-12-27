//! Virtual webcam output: the decoded phone stream as a camera other
//! apps can select.
//!
//! Per platform, honestly:
//! - Linux: real output to a v4l2loopback device (`/dev/videoN`, YU12).
//!   The kernel module is not bundled; when no loopback device exists
//!   the status explains the one-time `modprobe` setup. The app never
//!   runs sudo silently.
//! - Windows: a real DirectShow source filter ("Camera Link", softcam
//!   based, in `crates/virtual-camera-windows`). The filter DLL is
//!   compiled by `build.rs` and embedded in this executable.
//!   Registration must be machine-wide (`HKLM\Software\Classes`, via
//!   the DLL's own `DllRegisterServer`, exactly like upstream
//!   softcam's elevated installer): the DirectShow system device
//!   enumerator that Meet/OBS use does not list devices registered
//!   only per-user under `HKCU`, which is why the 0.3.1 per-user
//!   registration never appeared in other apps. So the first enable
//!   (or the explicit register button) relaunches this executable
//!   elevated once (UAC) to extract the DLL to
//!   `%ProgramData%\Camera Link\vcam\` and register it system-wide;
//!   later enables reuse that registration without a prompt. If the
//!   user declines elevation, a per-user `HKCU` registration is kept
//!   as a fallback and the diagnostics say plainly that most apps
//!   will not list it. The app then loads the registered DLL and
//!   pushes BGR24 frames through its sender exports
//!   (`scCreateCamera` / `scSendFrame`). DirectShow apps (Google Meet
//!   in Chrome, OBS, Zoom, ...) can select "Camera Link"; the Windows
//!   Camera app uses Media Foundation and does not list DirectShow
//!   filters, so it never shows there. Disabling stops the frames
//!   but keeps the registration (the device stays listed and shows a
//!   dark/black picture); `unregister()` removes it (elevated when a
//!   machine registration exists).
//! - macOS: not available. A CoreMediaIO system extension would need
//!   Apple Developer ID signing/notarization, which this project does
//!   not use; the status points to the OBS Virtual Camera fallback.
//!   No fake device is claimed.

// Only the Linux v4l2loopback writer needs `Write::write_all`.
#[cfg(target_os = "linux")]
use std::io::Write;

/// PLACEHOLDER CLSID of the "Camera Link" DirectShow filter.
///
/// filter DLL (`crates/virtual-camera-windows`) before release; the
/// registration below is only useful when both sides agree.
pub const VCAM_CLSID: &str = "{3249368C-F3F3-432A-B32F-454EFDC94FF4}";

/// CLSID_VideoInputDeviceCategory: the DirectShow category under
/// which video capture devices are enumerated.
pub const VIDEO_INPUT_CATEGORY_CLSID: &str = "{860BB310-5D01-11D0-BD3B-00A0C911CE86}";

/// Friendly name shown in other apps' camera pickers. Also written
/// as the category instance's `DevicePath` value, matching what
/// `IFilterMapper2::RegisterFilter` stores for a device filter
/// (the instance name passed in `camera_link_vcam.cpp`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const VCAM_FRIENDLY_NAME: &str = "Camera Link";

/// `MERIT_DO_NOT_USE`: the merit in the filter's `s_reg_filter2`
/// (`camera_link_vcam.cpp`). Written as the category instance's
/// `Merit` DWORD so device enumeration sorts/qualifies this filter
/// exactly as a `DllRegisterServer` registration would; capture
/// devices are picked explicitly, never by merit-based graph
/// building, so "do not use" is the correct value here.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const VCAM_MERIT: u32 = 0x0020_0000;

/// Registry subkey (relative to HKCU) holding the filter's COM
/// registration: `Software\Classes\CLSID\{clsid}`.
#[allow(dead_code)] // Windows runtime + tests
fn clsid_key() -> String {
    format!(r"Software\Classes\CLSID\{VCAM_CLSID}")
}

/// `...\CLSID\{clsid}\InprocServer32`: default value is the DLL path.
#[allow(dead_code)] // Windows runtime + tests
fn inproc_server_key() -> String {
    format!(r"{}\InprocServer32", clsid_key())
}

/// `Software\Classes\CLSID\{category}\Instance\{clsid}`: the entry
/// DirectShow device enumeration reads (values `CLSID`,
/// `FriendlyName`, `DevicePath`, `Merit` and, best-effort,
/// `FilterData`).
#[allow(dead_code)] // Windows runtime + tests
fn category_instance_key() -> String {
    format!(r"Software\Classes\CLSID\{VIDEO_INPUT_CATEGORY_CLSID}\Instance\{VCAM_CLSID}")
}

/// Caps a frame size for the Windows sender: at most 1920x1080, aspect
/// ratio preserved, never upscaled. The softcam sender rejects sizes
/// that are not multiples of four (`checkDimensions` in its
/// FrameBuffer), so both dimensions are rounded down to a multiple
/// of four (minimum 4).
#[allow(dead_code)] // Windows runtime + tests
fn capped_dims(width: usize, height: usize) -> (usize, usize) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let scale = (1920.0 / width as f64).min(1080.0 / height as f64).min(1.0);
    let round4 = |value: f64| ((value as usize) / 4 * 4).max(4);
    (round4(width as f64 * scale), round4(height as f64 * scale))
}

/// Fixed virtual-webcam canvas. The device format NEVER changes
/// while enabled: rotating the phone swaps the stream dimensions,
/// and recreating the softcam camera at the new size made consumer
/// apps drop the device until the user reselected it. Portrait
/// content is pillarboxed into this landscape canvas instead, so
/// rotation only changes the picture inside a stable 1920x1080
/// format (same for the Linux v4l2loopback output).
pub const VCAM_CANVAS: (usize, usize) = (1920, 1080);

/// Rectangle (x, y, width, height) a `width`x`height` picture
/// occupies inside the fixed canvas, aspect preserved, centered.
/// Multiples of four (softcam rule), at least 4x4.
#[allow(dead_code)] // Windows/Linux runtime + tests
fn canvas_fit_rect(width: usize, height: usize) -> (usize, usize, usize, usize) {
    let (canvas_w, canvas_h) = VCAM_CANVAS;
    if width == 0 || height == 0 {
        return (0, 0, canvas_w, canvas_h);
    }
    let scale = (canvas_w as f64 / width as f64).min(canvas_h as f64 / height as f64);
    let round4 = |value: f64| ((value as usize) / 4 * 4).clamp(4, canvas_w.max(canvas_h));
    let fit_w = round4(width as f64 * scale).min(canvas_w);
    let fit_h = round4(height as f64 * scale).min(canvas_h);
    ((canvas_w - fit_w) / 2, (canvas_h - fit_h) / 2, fit_w, fit_h)
}

/// One DirectShow category instance found in a registry hive.
#[allow(dead_code)] // Windows runtime + tests
#[derive(Debug, PartialEq, Eq)]
struct CategoryInstance {
    /// "HKLM" or "HKCU".
    hive: &'static str,
    /// Instance subkey name under `...\Instance\`.
    name: String,
    clsid: Option<String>,
    friendly_name: Option<String>,
}

/// Which category instances to delete so "Camera Link" is listed
/// exactly once. Enumeration merges HKCU and HKLM, so the 0.3.1
/// per-user instance plus the 0.3.2 machine instance listed the
/// camera twice. Keep only the canonical machine instance
/// (`HKLM ...\Instance\{VCAM_CLSID}`); delete every other instance
/// that is ours (matching CLSID value or friendly name), in either
/// hive. Other vendors' instances are never touched. When no
/// machine instance exists yet (per-user fallback), the per-user
/// canonical instance is kept so the fallback still lists once.
#[allow(dead_code)] // Windows runtime + tests
fn instances_to_delete(instances: &[CategoryInstance]) -> Vec<(&'static str, String)> {
    let ours = |instance: &CategoryInstance| {
        instance.clsid.as_deref() == Some(VCAM_CLSID)
            || instance.friendly_name.as_deref() == Some(VCAM_FRIENDLY_NAME)
            || instance.name == VCAM_CLSID
    };
    let machine_canonical = instances
        .iter()
        .any(|i| i.hive == "HKLM" && i.name == VCAM_CLSID && ours(i));
    instances
        .iter()
        .filter(|instance| ours(instance))
        .filter(|instance| {
            let canonical =
                instance.name == VCAM_CLSID && (instance.hive == "HKLM" || !machine_canonical);
            !canonical
        })
        .map(|instance| (instance.hive, instance.name.clone()))
        .collect()
}

/// Display size for a decoded frame, given the size the phone
/// announced in its Config packet. Normally the decoded size. When
/// the announced and decoded orientations disagree (one landscape,
/// one portrait) the phone rotated but its encoder kept sending
/// frames squeezed into the old orientation (seen over Wi-Fi, where
/// the Live encoder is not restarted on rotation the way the ADB
/// path restarts it): displaying at the announced aspect ratio
/// unsqueezes the picture instead of showing it stretched. Same-
/// orientation size differences (e.g. announced 4K, decoded 1080p)
/// keep the decoded size.
#[allow(dead_code)] // Windows sender + preview + tests
pub fn display_dims(announced: (usize, usize), decoded: (usize, usize)) -> (usize, usize) {
    let (aw, ah) = announced;
    let (dw, dh) = decoded;
    if aw == 0 || ah == 0 || dw == 0 || dh == 0 {
        return decoded;
    }
    let announced_landscape = aw > ah;
    let decoded_landscape = dw > dh;
    if announced_landscape != decoded_landscape && aw != ah && dw != dh {
        announced
    } else {
        decoded
    }
}

/// Converts one I420 frame to the packed BGR24 the softcam sender
/// expects: blue first, top row first, tightly packed
/// (`dst_width * dst_height * 3` bytes, no row padding; the filter
/// flips to the bottom-up DIB DirectShow wants). BT.601 limited
/// range, nearest-neighbour scaling from the source size to
/// `dst_width`x`dst_height`.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // Windows runtime + tests
fn i420_to_bgr24(
    width: usize,
    height: usize,
    y: &[u8],
    y_stride: usize,
    u: &[u8],
    u_stride: usize,
    v: &[u8],
    v_stride: usize,
    dst_width: usize,
    dst_height: usize,
    out: &mut Vec<u8>,
) {
    i420_to_bgr24_rect(
        width, height, y, y_stride, u, u_stride, v, v_stride, dst_width, dst_height, 0, 0,
        dst_width, dst_height, out,
    );
}

/// Like `i420_to_bgr24`, but the picture is scaled into the
/// rectangle (`rect_x`, `rect_y`, `rect_width`, `rect_height`)
/// inside a `dst_width`x`dst_height` canvas pre-filled with the
/// dark placeholder colour: pillarbox/letterbox bars, never a
/// stretched picture and never a format change.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // Windows runtime + tests
fn i420_to_bgr24_rect(
    width: usize,
    height: usize,
    y: &[u8],
    y_stride: usize,
    u: &[u8],
    u_stride: usize,
    v: &[u8],
    v_stride: usize,
    dst_width: usize,
    dst_height: usize,
    rect_x: usize,
    rect_y: usize,
    rect_width: usize,
    rect_height: usize,
    out: &mut Vec<u8>,
) {
    out.clear();
    out.resize(dst_width * dst_height * 3, 24);
    if width == 0 || height == 0 || rect_width == 0 || rect_height == 0 {
        return;
    }
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let sample = |plane: &[u8], stride: usize, x: usize, row: usize, fallback: u8| -> i32 {
        plane.get(row * stride + x).copied().unwrap_or(fallback) as i32
    };
    for rect_row in 0..rect_height {
        let dst_row = rect_y + rect_row;
        if dst_row >= dst_height {
            break;
        }
        let src_row = (rect_row * height / rect_height).min(height - 1);
        let chroma_row = (src_row / 2).min(ch - 1);
        for rect_col in 0..rect_width {
            let dst_col = rect_x + rect_col;
            if dst_col >= dst_width {
                break;
            }
            let src_col = (rect_col * width / rect_width).min(width - 1);
            let chroma_col = (src_col / 2).min(cw - 1);
            let luma = sample(y, y_stride, src_col, src_row, 16);
            let cb = sample(u, u_stride, chroma_col, chroma_row, 128) - 128;
            let cr = sample(v, v_stride, chroma_col, chroma_row, 128) - 128;
            // BT.601 limited range, fixed point (x256).
            let yy = 298 * (luma - 16);
            let r = (yy + 409 * cr + 128) >> 8;
            let g = (yy - 100 * cb - 208 * cr + 128) >> 8;
            let b = (yy + 516 * cb + 128) >> 8;
            let offset = (dst_row * dst_width + dst_col) * 3;
            out[offset] = b.clamp(0, 255) as u8;
            out[offset + 1] = g.clamp(0, 255) as u8;
            out[offset + 2] = r.clamp(0, 255) as u8;
        }
    }
}

/// Dark placeholder frame (packed BGR24) sent when the webcam is
/// enabled but no phone frame has arrived yet, so other apps show a
/// deliberate dark picture instead of stale content.
#[allow(dead_code)] // Windows runtime + tests
fn placeholder_bgr24(width: usize, height: usize) -> Vec<u8> {
    vec![24u8; width * height * 3]
}

pub struct VirtualWebcam {
    enabled: bool,
    /// Size announced by the phone's Config packet, for the
    /// rotation aspect correction in `display_dims`.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    announced: (usize, usize),
    // Live per-frame status, owned by the decoder thread. The UI shows
    // `platform_status()` next to the toggle; surfacing this live value
    // would need a channel back to the UI thread, so it is write-only
    // for now (kept for diagnostics and that future channel).
    #[allow(dead_code)]
    status: String,
    // Packed I420 for the Linux/macOS path; Windows converts to BGR.
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    buffer: Vec<u8>,
    #[cfg(target_os = "linux")]
    device: Option<std::fs::File>,
    #[cfg(target_os = "linux")]
    device_format: (usize, usize),
    #[cfg(target_os = "windows")]
    sender: Option<windows_vcam::Sender>,
    #[cfg(target_os = "windows")]
    bgr: Vec<u8>,
    /// Last canvas frame sent (Windows BGR / Linux packed I420) and
    /// when, so `tick()` can keep frames flowing while the phone
    /// encoder restarts on rotation instead of the consumer seeing
    /// the device stall and dropping it.
    #[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
    last_frame: Vec<u8>,
    last_sent: Option<std::time::Instant>,
}

impl Default for VirtualWebcam {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualWebcam {
    pub fn new() -> Self {
        Self {
            enabled: false,
            announced: (0, 0),
            status: String::new(),
            buffer: Vec::new(),
            #[cfg(target_os = "linux")]
            device: None,
            #[cfg(target_os = "linux")]
            device_format: (0, 0),
            #[cfg(target_os = "windows")]
            sender: None,
            #[cfg(target_os = "windows")]
            bgr: Vec::new(),
            last_frame: Vec::new(),
            last_sent: None,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Records the size from the phone's Config packet.
    pub fn set_announced_dims(&mut self, width: usize, height: usize) {
        self.announced = (width, height);
    }

    /// Platform status shown next to the toggle, before/without frames.
    /// The Windows text doubles as an i18n key in `main.rs`.
    pub fn platform_status() -> &'static str {
        #[cfg(target_os = "linux")]
        {
            "Linux: outputs to a v4l2loopback device. If none exists, load it once with: sudo modprobe v4l2loopback devices=1 card_label=\"Camera Link\" exclusive_caps=1"
        }
        #[cfg(target_os = "windows")]
        {
            "Windows: \"Camera Link\" is registered system-wide so DirectShow apps such as Google Meet in Chrome and OBS list it as a webcam; Windows asks for administrator approval once, when it is first registered (or after an update). While enabled but not streaming, other apps see a dark placeholder. The Windows Camera app uses Media Foundation and does not list DirectShow cameras, so it will not appear there. Turning the toggle off stops the frames but keeps the device registered."
        }
        #[cfg(target_os = "macos")]
        {
            "macOS: virtual webcam output is not available (it would need a signed CoreMediaIO system extension). Use OBS Virtual Camera with the Camera Link source instead."
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            "Virtual webcam is not supported on this platform."
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            #[cfg(target_os = "linux")]
            {
                self.device = None;
                self.device_format = (0, 0);
            }
            // Windows: dropping the sender deletes the camera instance
            // and stops the frames. The registration stays,
            // so the device remains listed (dark/black picture) until
            // the user removes it with the unregister button.
            #[cfg(target_os = "windows")]
            {
                self.sender = None;
            }
            self.last_frame.clear();
            self.last_sent = None;
            self.status.clear();
            return;
        }
        self.status = Self::platform_status().into();
        #[cfg(target_os = "linux")]
        {
            match linux::open_loopback() {
                Ok((file, path)) => {
                    self.device = Some(file);
                    self.status = format!("Virtual webcam on {path} (v4l2loopback).");
                }
                Err(error) => {
                    self.status = format!("{error} {}", Self::platform_status());
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            match windows_vcam::Sender::start() {
                Ok((sender, note)) => {
                    self.sender = Some(sender);
                    self.status = note;
                }
                Err(error) => {
                    self.sender = None;
                    self.status =
                        format!("Virtual webcam failed: {error} {}", Self::platform_status());
                }
            }
        }
    }

    /// Writes one decoded I420 frame. No-op (and no cost) when disabled.
    #[allow(clippy::too_many_arguments)]
    pub fn write_i420(
        &mut self,
        width: usize,
        height: usize,
        y: &[u8],
        y_stride: usize,
        u: &[u8],
        u_stride: usize,
        v: &[u8],
        v_stride: usize,
    ) {
        if !self.enabled || width == 0 || height == 0 {
            return;
        }
        #[cfg(target_os = "windows")]
        {
            let Some(sender) = &mut self.sender else {
                // Enable failed (status says why); toggling off/on
                // retries. Do not retry registry/DLL work per frame.
                return;
            };
            // Rotation correction: if the phone announced the other
            // orientation, scale to the announced aspect so the
            // picture is not squeezed (see display_dims).
            // Fixed canvas: rotation changes only the fitted
            // rectangle inside 1920x1080, never the device format,
            // so consumer apps keep the selected camera across a
            // phone rotation (ADB and Wi-Fi alike).
            let (disp_w, disp_h) = display_dims(self.announced, (width, height));
            let (rect_x, rect_y, rect_w, rect_h) = canvas_fit_rect(disp_w, disp_h);
            if let Err(error) = sender.ensure_camera(VCAM_CANVAS.0, VCAM_CANVAS.1) {
                self.status = format!("Virtual webcam failed: {error}");
                self.sender = None;
                return;
            }
            i420_to_bgr24_rect(
                width,
                height,
                y,
                y_stride,
                u,
                u_stride,
                v,
                v_stride,
                VCAM_CANVAS.0,
                VCAM_CANVAS.1,
                rect_x,
                rect_y,
                rect_w,
                rect_h,
                &mut self.bgr,
            );
            sender.send_frame(&self.bgr);
            self.last_frame.clone_from(&self.bgr);
            self.last_sent = Some(std::time::Instant::now());
        }
        #[cfg(not(target_os = "windows"))]
        {
            // Same fixed canvas as Windows: v4l2loopback consumers
            // also drop the device when its format changes.
            let (disp_w, disp_h) = display_dims(self.announced, (width, height));
            let rect = canvas_fit_rect(disp_w, disp_h);
            i420_canvas(
                width,
                height,
                y,
                y_stride,
                u,
                u_stride,
                v,
                v_stride,
                rect,
                &mut self.buffer,
            );
            self.last_frame.clone_from(&self.buffer);
            self.last_sent = Some(std::time::Instant::now());
        }
        #[cfg(target_os = "linux")]
        {
            if self.device.is_none() {
                if let Ok((file, path)) = linux::open_loopback() {
                    self.device = Some(file);
                    self.status = format!("Virtual webcam on {path} (v4l2loopback).");
                }
            }
            if let Some(device) = &mut self.device {
                if self.device_format != VCAM_CANVAS {
                    match linux::set_format(device, VCAM_CANVAS.0, VCAM_CANVAS.1) {
                        Ok(()) => self.device_format = VCAM_CANVAS,
                        Err(error) => {
                            self.status = format!("v4l2loopback format failed: {error}");
                            self.device = None;
                            return;
                        }
                    }
                }
                if let Err(error) = device.write_all(&self.buffer) {
                    self.status = format!("v4l2loopback write failed: {error}");
                    self.device = None;
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = &self.buffer;
        }
    }
}

impl VirtualWebcam {
    /// Keeps frames flowing while no phone frame arrives (encoder
    /// restart on rotation, reconnect): resends the last canvas
    /// frame, or the dark placeholder before the first frame, at
    /// most every 200 ms. The format never changes, so consumers
    /// see a brief freeze/placeholder instead of a dropped device.
    pub fn tick(&mut self) {
        if !self.enabled {
            return;
        }
        let due = self
            .last_sent
            .is_none_or(|sent| sent.elapsed() >= std::time::Duration::from_millis(200));
        if !due {
            // Not due yet; the cfg blocks below are the whole body
            // on Windows/Linux and empty elsewhere, so this cannot
            // be an early return (clippy::needless_return on macOS).
        } else {
            #[cfg(target_os = "windows")]
            {
                if self.last_frame.is_empty() {
                    self.last_frame = placeholder_bgr24(VCAM_CANVAS.0, VCAM_CANVAS.1);
                }
                if let Some(sender) = &mut self.sender {
                    if sender.ensure_camera(VCAM_CANVAS.0, VCAM_CANVAS.1).is_ok() {
                        sender.send_frame(&self.last_frame.clone());
                        self.last_sent = Some(std::time::Instant::now());
                    }
                }
            }
            #[cfg(target_os = "linux")]
            {
                if self.last_frame.is_empty() {
                    let (w, h) = VCAM_CANVAS;
                    let mut frame = vec![24u8; w * h];
                    frame.resize(w * h * 3 / 2, 128);
                    self.last_frame = frame;
                }
                if let Some(device) = &mut self.device {
                    if self.device_format == VCAM_CANVAS
                        && device.write_all(&self.last_frame.clone()).is_ok()
                    {
                        self.last_sent = Some(std::time::Instant::now());
                    }
                }
            }
        }
    }
}

/// Scales one I420 frame into the fixed canvas (packed YU12,
/// pillarbox/letterbox bars Y=24, neutral chroma), nearest
/// neighbour. Output size is always `VCAM_CANVAS`.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // Linux runtime + tests
fn i420_canvas(
    width: usize,
    height: usize,
    y: &[u8],
    y_stride: usize,
    u: &[u8],
    u_stride: usize,
    v: &[u8],
    v_stride: usize,
    rect: (usize, usize, usize, usize),
    out: &mut Vec<u8>,
) {
    let (canvas_w, canvas_h) = VCAM_CANVAS;
    let (rect_x, rect_y, rect_w, rect_h) = rect;
    out.clear();
    out.resize(canvas_w * canvas_h, 24);
    out.resize(canvas_w * canvas_h * 3 / 2, 128);
    if width == 0 || height == 0 || rect_w == 0 || rect_h == 0 {
        return;
    }
    let sample = |plane: &[u8], stride: usize, x: usize, row: usize, fallback: u8| -> u8 {
        plane.get(row * stride + x).copied().unwrap_or(fallback)
    };
    for row in 0..rect_h {
        let src_row = (row * height / rect_h).min(height - 1);
        for col in 0..rect_w {
            let src_col = (col * width / rect_w).min(width - 1);
            out[(rect_y + row) * canvas_w + rect_x + col] =
                sample(y, y_stride, src_col, src_row, 16);
        }
    }
    let (cw, ch) = (canvas_w / 2, canvas_h / 2);
    let u_offset = canvas_w * canvas_h;
    let v_offset = u_offset + cw * ch;
    for row in 0..rect_h / 2 {
        let src_row = ((row * 2) * height / rect_h / 2).min(height.div_ceil(2) - 1);
        for col in 0..rect_w / 2 {
            let src_col = ((col * 2) * width / rect_w / 2).min(width.div_ceil(2) - 1);
            let index = (rect_y / 2 + row) * cw + rect_x / 2 + col;
            out[u_offset + index] = sample(u, u_stride, src_col, src_row, 128);
            out[v_offset + index] = sample(v, v_stride, src_col, src_row, 128);
        }
    }
}

/// Registers the Windows virtual webcam system-wide (elevated helper,
/// one UAC prompt) when the machine registration is missing or stale,
/// and verifies the result by reading `HKLM` back: that hive, not
/// `HKCU`, is what other apps enumerate, so a per-user read-back
/// alone must never be reported as success. Safe to call when
/// already registered (no prompt then). Returns a status note.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn ensure_registered() -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        windows_vcam::ensure_registered(true).map(|(_path, note)| note)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("virtual webcam registration only exists on Windows".into())
    }
}

/// Human-readable registration diagnostics for the UI: which hives
/// hold the registration, the registered DLL path and whether it
/// exists, this build's architecture, and the category instance
/// values enumeration reads. Read fresh from the registry, never
/// from what the app intended to write.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn diagnostics() -> String {
    #[cfg(target_os = "windows")]
    {
        windows_vcam::diagnostics()
    }
    #[cfg(not(target_os = "windows"))]
    {
        String::new()
    }
}

/// Entry point for the elevated helper instance of this executable
/// (`--vcam-register-system` / `--vcam-unregister-system`): performs
/// the machine-wide registration change and returns the process exit
/// code. `None` for a normal GUI launch.
pub fn helper_exit_code() -> Option<i32> {
    #[cfg(target_os = "windows")]
    {
        windows_vcam::helper_exit_code()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Removes the Windows registration (machine-wide via the elevated
/// helper when present, plus any per-user registration) and tries to
/// delete the extracted DLLs, so other apps stop listing
/// "Camera Link". Safe to call when nothing is registered. A DLL
/// file may stay behind if another app currently has it loaded; the
/// registry removal is what unlists the device.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn unregister() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        windows_vcam::unregister()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("virtual webcam registration only exists on Windows".into())
    }
}

#[cfg_attr(not(test), allow(dead_code))] // tests only now
fn pack(out: &mut Vec<u8>, plane: &[u8], stride: usize, width: usize, height: usize) {
    for row in plane.chunks(stride).take(height) {
        out.extend_from_slice(&row[..width.min(row.len())]);
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::OpenOptions;
    use std::os::unix::io::AsRawFd;

    /// Finds a v4l2loopback device by its sysfs name and opens it for
    /// writing. Real cameras are never opened.
    pub fn open_loopback() -> Result<(std::fs::File, String), String> {
        for index in 0..64 {
            let name = std::fs::read_to_string(format!("/sys/class/video4linux/video{index}/name"))
                .unwrap_or_default();
            // v4l2loopback names itself or takes card_label; the module
            // also exposes /sys/devices/virtual/video4linux/videoN.
            let virtual_device =
                std::path::Path::new(&format!("/sys/devices/virtual/video4linux/video{index}"))
                    .exists();
            if virtual_device || name.to_lowercase().contains("loopback") {
                let path = format!("/dev/video{index}");
                let file = OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map_err(|e| format!("cannot open {path}: {e}."))?;
                return Ok((file, path));
            }
        }
        Err("No v4l2loopback device found.".into())
    }

    /// VIDIOC_S_FMT with YU12 (planar I420) output format.
    pub fn set_format(file: &std::fs::File, width: usize, height: usize) -> Result<(), String> {
        // struct v4l2_format is 208 bytes; pix format fields at fixed
        // offsets (type u32, then v4l2_pix_format).
        let mut fmt = [0u8; 208];
        let put_u32 = |fmt: &mut [u8], offset: usize, value: u32| {
            fmt[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
        };
        put_u32(&mut fmt, 0, 2); // V4L2_BUF_TYPE_VIDEO_OUTPUT
        put_u32(&mut fmt, 8, width as u32);
        put_u32(&mut fmt, 12, height as u32);
        put_u32(&mut fmt, 16, u32::from_le_bytes(*b"YU12"));
        put_u32(&mut fmt, 20, 1); // V4L2_FIELD_NONE
        put_u32(&mut fmt, 24, width as u32); // bytesperline
        put_u32(&mut fmt, 28, (width * height * 3 / 2) as u32); // sizeimage
        const VIDIOC_S_FMT: libc::c_ulong = 0xC0D0_5605;
        let result = unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_S_FMT, fmt.as_mut_ptr()) };
        if result != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod windows_vcam {
    //! Windows runtime: extract the embedded DirectShow filter DLL,
    //! register it system-wide (elevated helper; per-user fallback),
    //! load it and push frames through the softcam sender exports.
    //! Raw advapi32/kernel32/shell32 FFI, no extra dependencies
    //! (same style as the tray/platform code).
    use std::ffi::c_void;
    use std::path::PathBuf;

    use super::{
        category_instance_key, clsid_key, inproc_server_key, instances_to_delete,
        placeholder_bgr24, CategoryInstance, VCAM_CANVAS, VCAM_CLSID, VCAM_FRIENDLY_NAME,
        VCAM_MERIT,
    };

    /// Filter DLL compiled by `build.rs` (MSVC) and embedded in the
    /// executable. On Windows builds this must be the real DLL; an
    /// empty placeholder means the build did not produce it and
    /// enabling reports that instead of registering a broken file.
    const EMBEDDED_DLL: &[u8] = include_bytes!(env!("CAMERA_LINK_VCAM_DLL"));

    /// Size of the camera created on enable, before the first phone
    /// frame fixes the real (capped) size.
    /// The camera is created once at the fixed canvas size and
    /// never recreated at another size (see `VCAM_CANVAS`).
    const PLACEHOLDER_DIMS: (usize, usize) = VCAM_CANVAS;

    type CreateCameraFn = unsafe extern "C" fn(i32, i32, f32) -> *mut c_void;
    type DeleteCameraFn = unsafe extern "C" fn(*mut c_void);
    type SendFrameFn = unsafe extern "C" fn(*mut c_void, *const c_void);
    type WaitForConnectionFn = unsafe extern "C" fn(*mut c_void, f32) -> bool;
    type IsConnectedFn = unsafe extern "C" fn(*mut c_void) -> bool;

    pub struct Sender {
        module: *mut c_void,
        create_camera: CreateCameraFn,
        delete_camera: DeleteCameraFn,
        send_frame: SendFrameFn,
        #[allow(dead_code)] // resolved to verify the DLL is the expected one
        wait_for_connection: WaitForConnectionFn,
        #[allow(dead_code)]
        is_connected: IsConnectedFn,
        camera: *mut c_void,
        dims: (usize, usize),
    }

    // The sender is only touched from the decoder thread that owns it.
    unsafe impl Send for Sender {}

    impl Sender {
        /// Extracts + registers the DLL, loads it, creates the camera
        /// at placeholder size and sends a dark placeholder frame.
        /// Returns the sender and an honest status note.
        pub fn start() -> Result<(Self, String), String> {
            // No elevation from here: the UI toggle / register button
            // runs the elevated registration in context. This path
            // reuses the machine registration when present and falls
            // back to per-user (with a warning in the note) when not,
            // so frames still flow to any app that does list it.
            let (dll_path, note) = ensure_registered(false)?;
            let mut sender = Self::load(&dll_path)?;
            sender.ensure_camera(PLACEHOLDER_DIMS.0, PLACEHOLDER_DIMS.1)?;
            sender.send_placeholder();
            Ok((sender, note))
        }

        fn load(dll_path: &std::path::Path) -> Result<Self, String> {
            #[link(name = "kernel32")]
            extern "system" {
                fn LoadLibraryW(name: *const u16) -> *mut c_void;
                fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
                fn FreeLibrary(module: *mut c_void) -> i32;
                fn GetLastError() -> u32;
            }
            let wide = wide(&dll_path.to_string_lossy());
            unsafe {
                let module = LoadLibraryW(wide.as_ptr());
                if module.is_null() {
                    return Err(format!(
                        "loading {} failed (error {}).",
                        dll_path.display(),
                        GetLastError()
                    ));
                }
                macro_rules! resolve {
                    ($name:literal, $ty:ty) => {{
                        let symbol = GetProcAddress(module, concat!($name, "\0").as_ptr());
                        if symbol.is_null() {
                            FreeLibrary(module);
                            return Err(format!(
                                "{} does not export {}; it is not the Camera Link filter DLL.",
                                dll_path.display(),
                                $name
                            ));
                        }
                        std::mem::transmute::<*mut c_void, $ty>(symbol)
                    }};
                }
                Ok(Self {
                    module,
                    create_camera: resolve!("scCreateCamera", CreateCameraFn),
                    delete_camera: resolve!("scDeleteCamera", DeleteCameraFn),
                    send_frame: resolve!("scSendFrame", SendFrameFn),
                    wait_for_connection: resolve!("scWaitForConnection", WaitForConnectionFn),
                    is_connected: resolve!("scIsConnected", IsConnectedFn),
                    camera: std::ptr::null_mut(),
                    dims: (0, 0),
                })
            }
        }

        /// Creates the camera once at the fixed canvas size.
        /// Callers always pass `VCAM_CANVAS`, so the camera is
        /// never recreated on rotation: recreating it at swapped
        /// dimensions made consumer apps drop the device until
        /// reselection.
        pub fn ensure_camera(&mut self, width: usize, height: usize) -> Result<(), String> {
            if !self.camera.is_null() && self.dims == (width, height) {
                return Ok(());
            }
            self.delete_camera();
            // Framerate 0: deliver every frame immediately, the
            // phone stream already paces them.
            let camera = unsafe { (self.create_camera)(width as i32, height as i32, 0.0) };
            if camera.is_null() {
                return Err(
                    "scCreateCamera failed (another Camera Link instance may already \
                     be sending to the virtual webcam)."
                        .into(),
                );
            }
            self.camera = camera;
            self.dims = (width, height);
            Ok(())
        }

        pub fn send_frame(&mut self, bgr24: &[u8]) {
            if self.camera.is_null() || bgr24.len() != self.dims.0 * self.dims.1 * 3 {
                return;
            }
            unsafe {
                (self.send_frame)(self.camera, bgr24.as_ptr() as *const c_void);
            }
        }

        fn send_placeholder(&mut self) {
            let frame = placeholder_bgr24(self.dims.0, self.dims.1);
            self.send_frame(&frame);
        }

        fn delete_camera(&mut self) {
            if !self.camera.is_null() {
                unsafe {
                    (self.delete_camera)(self.camera);
                }
                self.camera = std::ptr::null_mut();
                self.dims = (0, 0);
            }
        }
    }

    impl Drop for Sender {
        fn drop(&mut self) {
            #[link(name = "kernel32")]
            extern "system" {
                fn FreeLibrary(module: *mut c_void) -> i32;
            }
            self.delete_camera();
            unsafe {
                FreeLibrary(self.module);
            }
        }
    }

    /// `%LOCALAPPDATA%\Camera Link\vcam\camera_link_vcam.dll`
    /// (per-user fallback registration).
    fn dll_path() -> Result<PathBuf, String> {
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .ok_or("LOCALAPPDATA is not set, cannot place the virtual webcam DLL.")?;
        Ok(PathBuf::from(local_app_data)
            .join("Camera Link")
            .join("vcam")
            .join("camera_link_vcam.dll"))
    }

    /// `%ProgramData%\Camera Link\vcam\camera_link_vcam.dll`
    /// (machine registration). A machine-registered DLL must live
    /// somewhere every consumer process can read, including sandboxed
    /// browser capture processes that cannot read another profile
    /// directory; ProgramData is that place, and only the elevated
    /// helper writes there.
    fn system_dll_path() -> Result<PathBuf, String> {
        let program_data = std::env::var_os("ProgramData")
            .ok_or("ProgramData is not set, cannot place the virtual webcam DLL.")?;
        Ok(PathBuf::from(program_data)
            .join("Camera Link")
            .join("vcam")
            .join("camera_link_vcam.dll"))
    }

    /// Writes the embedded DLL to disk when the file on disk differs
    /// (exact byte comparison; the DLL is small). Returns the path
    /// and an optional warning when an in-use old DLL could not be
    /// replaced and is kept instead.
    fn extract_dll_to(path: PathBuf) -> Result<(PathBuf, Option<String>), String> {
        if EMBEDDED_DLL.is_empty() {
            return Err("this build does not embed the virtual webcam filter DLL \
                 (CAMERA_LINK_VCAM_DLL was an empty placeholder)."
                .into());
        }
        if let Ok(existing) = std::fs::read(&path) {
            if existing == EMBEDDED_DLL {
                return Ok((path, None));
            }
        }
        let dir = path.parent().expect("dll path has a parent");
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("creating {} failed: {e}.", dir.display()))?;
        // Write next to the target, then rename over it, so a crash
        // never leaves a truncated DLL registered.
        let tmp = path.with_extension("dll.tmp");
        std::fs::write(&tmp, EMBEDDED_DLL)
            .map_err(|e| format!("writing {} failed: {e}.", tmp.display()))?;
        match std::fs::rename(&tmp, &path) {
            Ok(()) => Ok((path, None)),
            Err(error) => {
                let _ = std::fs::remove_file(&tmp);
                if path.exists() {
                    // Almost certainly loaded by another app right now;
                    // keep using the previous DLL and say so.
                    Ok((
                        path,
                        Some(format!(
                            "Could not update the virtual webcam DLL ({error}); \
                             it is probably in use, keeping the previous version."
                        )),
                    ))
                } else {
                    Err(format!("installing {} failed: {error}.", path.display()))
                }
            }
        }
    }

    // --- Registry (advapi32). HKLM is the hive device enumeration
    // reads; writing it needs the elevated helper. HKCU is only a
    // fallback. ---

    const HKEY_CURRENT_USER: *mut c_void = 0x8000_0001usize as *mut c_void;
    const HKEY_LOCAL_MACHINE: *mut c_void = 0x8000_0002usize as *mut c_void;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const KEY_CREATE_SUB_KEY: u32 = 0x0004;
    const KEY_ALL_ACCESS: u32 = 0x000F_003F;
    const REG_SZ: u32 = 1;
    const REG_BINARY: u32 = 3;
    const REG_DWORD: u32 = 4;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            key: *mut c_void,
            sub_key: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            access: u32,
            security: *mut c_void,
            result: *mut *mut c_void,
            disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            key: *mut c_void,
            sub_key: *const u16,
            options: u32,
            access: u32,
            result: *mut *mut c_void,
        ) -> i32;
        fn RegSetValueExW(
            key: *mut c_void,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            data_len: u32,
        ) -> i32;
        fn RegQueryValueExW(
            key: *mut c_void,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegDeleteTreeW(key: *mut c_void, sub_key: *const u16) -> i32;
        fn RegEnumKeyExW(
            key: *mut c_void,
            index: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            last_write: *mut c_void,
        ) -> i32;
        fn RegCloseKey(key: *mut c_void) -> i32;
    }

    struct RegKey(*mut c_void);

    impl Drop for RegKey {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn hive_name(hive: *mut c_void) -> &'static str {
        if hive == HKEY_LOCAL_MACHINE {
            "HKLM"
        } else {
            "HKCU"
        }
    }

    fn create_key(hive: *mut c_void, sub_key: &str) -> Result<RegKey, String> {
        let wide = wide(sub_key);
        let mut key: *mut c_void = std::ptr::null_mut();
        let status = unsafe {
            RegCreateKeyExW(
                hive,
                wide.as_ptr(),
                0,
                std::ptr::null_mut(),
                0, // REG_OPTION_NON_VOLATILE
                KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
                std::ptr::null_mut(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "creating registry key {}\\{sub_key} failed (error {status}).",
                hive_name(hive)
            ));
        }
        Ok(RegKey(key))
    }

    fn set_string(key: &RegKey, name: Option<&str>, value: &str) -> Result<(), String> {
        let wide_name = name.map(wide);
        let wide_value = wide(value);
        let status = unsafe {
            RegSetValueExW(
                key.0,
                wide_name
                    .as_ref()
                    .map_or(std::ptr::null(), |name| name.as_ptr()),
                0,
                REG_SZ,
                wide_value.as_ptr() as *const u8,
                (wide_value.len() * 2) as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "writing registry value {} failed (error {status}).",
                name.unwrap_or("(default)")
            ));
        }
        Ok(())
    }

    fn set_dword(key: &RegKey, name: &str, value: u32) -> Result<(), String> {
        let wide_name = wide(name);
        let status = unsafe {
            RegSetValueExW(
                key.0,
                wide_name.as_ptr(),
                0,
                REG_DWORD,
                value.to_ne_bytes().as_ptr(),
                4,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "writing registry value {name} failed (error {status})."
            ));
        }
        Ok(())
    }

    fn set_binary(key: &RegKey, name: &str, value: &[u8]) -> Result<(), String> {
        let wide_name = wide(name);
        let status = unsafe {
            RegSetValueExW(
                key.0,
                wide_name.as_ptr(),
                0,
                REG_BINARY,
                value.as_ptr(),
                value.len() as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "writing registry value {name} failed (error {status})."
            ));
        }
        Ok(())
    }

    fn query_dword(key: &RegKey, name: &str) -> Option<u32> {
        let wide_name = wide(name);
        let mut value_type = 0u32;
        let mut value = 0u32;
        let mut len = 4u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                &mut value as *mut u32 as *mut u8,
                &mut len,
            )
        };
        if status != ERROR_SUCCESS || value_type != REG_DWORD || len != 4 {
            return None;
        }
        Some(value)
    }

    fn query_string(key: &RegKey, name: Option<&str>) -> Option<String> {
        let wide_name = name.map(wide);
        let name_ptr = wide_name
            .as_ref()
            .map_or(std::ptr::null(), |name| name.as_ptr());
        let mut value_type = 0u32;
        let mut len = 0u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_ptr,
                std::ptr::null_mut(),
                &mut value_type,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if status != ERROR_SUCCESS || len == 0 {
            return None;
        }
        let mut buffer = vec![0u16; (len as usize).div_ceil(2)];
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_ptr,
                std::ptr::null_mut(),
                &mut value_type,
                buffer.as_mut_ptr() as *mut u8,
                &mut len,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        while buffer.last() == Some(&0) {
            buffer.pop();
        }
        Some(String::from_utf16_lossy(&buffer))
    }

    fn open_key(hive: *mut c_void, sub_key: &str) -> Option<RegKey> {
        let wide = wide(sub_key);
        let mut key: *mut c_void = std::ptr::null_mut();
        let status = unsafe { RegOpenKeyExW(hive, wide.as_ptr(), 0, KEY_QUERY_VALUE, &mut key) };
        if status != ERROR_SUCCESS {
            return None;
        }
        Some(RegKey(key))
    }

    /// Length of a binary value, without reading it (diagnostics).
    fn query_binary_len(key: &RegKey, name: &str) -> Option<u32> {
        let wide_name = wide(name);
        let mut value_type = 0u32;
        let mut len = 0u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if status != ERROR_SUCCESS || value_type != REG_BINARY {
            return None;
        }
        Some(len)
    }

    // --- FilterData via COM (ole32, raw FFI) ---
    //
    // A `DllRegisterServer` registration also stores a binary
    // `FilterData` value in the category instance key: the
    // REGFILTER2 (merit + pin/media types) serialized by the filter
    // mapper's IAMFilterData::CreateFilterData. Device enumeration
    // works without it, but some consumers (filter-graph building,
    // EnumMatchingFilters) read the pin types from there, so write
    // the real thing. Best-effort only: any failure here is a
    // warning in the status note, never a registration failure.

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// CLSID_FilterMapper2.
    const CLSID_FILTER_MAPPER2: Guid = Guid {
        data1: 0xCDA4_2200,
        data2: 0x43E3,
        data3: 0x11D1,
        data4: [0x8E, 0xDF, 0x00, 0xA0, 0xC9, 0x11, 0x89, 0xC7],
    };
    /// IID_IAMFilterData.
    const IID_IAM_FILTER_DATA: Guid = Guid {
        data1: 0x97F7_C4D4,
        data2: 0x547B,
        data3: 0x4A5F,
        data4: [0x83, 0x32, 0x53, 0x64, 0x30, 0xAD, 0x2E, 0x4D],
    };
    /// MEDIATYPE_Video.
    const MEDIATYPE_VIDEO: Guid = Guid {
        data1: 0x7364_6976,
        data2: 0x0000,
        data3: 0x0010,
        data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
    };
    /// MEDIASUBTYPE_NULL and CLSID_NULL are both the null GUID.
    const GUID_NULL: Guid = Guid {
        data1: 0,
        data2: 0,
        data3: 0,
        data4: [0; 8],
    };

    /// REGPINTYPES.
    #[repr(C)]
    struct RegPinTypes {
        cls_major_type: *const Guid,
        cls_minor_type: *const Guid,
    }

    /// REGFILTERPINS (BOOL is i32, UINT is u32).
    #[repr(C)]
    struct RegFilterPins {
        str_name: *const u16,
        b_rendered: i32,
        b_output: i32,
        b_zero: i32,
        b_many: i32,
        cls_connects_to_filter: *const Guid,
        str_connects_to_pin: *const u16,
        n_media_types: u32,
        lp_media_type: *const RegPinTypes,
    }

    /// REGFILTER2, version 1 layout. `c_pins` is a ULONG (u32 even
    /// on 64-bit Windows); `repr(C)` inserts the pointer padding.
    #[repr(C)]
    struct RegFilter2 {
        dw_version: u32,
        dw_merit: u32,
        c_pins: u32,
        rg_pins: *const RegFilterPins,
    }

    /// IAMFilterData vtable: IUnknown, then ParseFilterData and
    /// CreateFilterData (in IDL order). Only release and
    /// create_filter_data are called; the rest fix the layout.
    #[allow(dead_code)]
    #[repr(C)]
    struct IamFilterDataVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        parse_filter_data:
            unsafe extern "system" fn(*mut c_void, *const u8, u32, *mut *mut u8) -> i32,
        create_filter_data: unsafe extern "system" fn(
            *mut c_void,
            *const RegFilter2,
            *mut *mut u8,
            *mut u32,
        ) -> i32,
    }

    #[repr(C)]
    struct IamFilterData {
        vtbl: *const IamFilterDataVtbl,
    }

    // x86_64 layouts the COM call depends on.
    const _: () = assert!(std::mem::size_of::<Guid>() == 16);
    const _: () = assert!(std::mem::size_of::<RegFilter2>() == 24);
    const _: () = assert!(std::mem::size_of::<RegFilterPins>() == 56);

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const CLSCTX_INPROC_SERVER: u32 = 0x1;
    /// COM already initialized on this thread in another mode; the
    /// in-process filter mapper is still callable, we just must not
    /// CoUninitialize someone else's initialization.
    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, co_init: u32) -> i32;
        fn CoCreateInstance(
            clsid: *const Guid,
            outer: *mut c_void,
            cls_context: u32,
            iid: *const Guid,
            object: *mut *mut c_void,
        ) -> i32;
        fn CoTaskMemFree(memory: *mut c_void);
        fn CoUninitialize();
    }

    /// Serializes the same REGFILTER2 as `s_reg_filter2` in
    /// `camera_link_vcam.cpp` (version 1, MERIT_DO_NOT_USE, one
    /// output pin "Output" offering MEDIATYPE_Video /
    /// MEDIASUBTYPE_NULL) through IAMFilterData::CreateFilterData.
    fn create_filter_data() -> Result<Vec<u8>, String> {
        // Pin description kept alive for the COM call below.
        let pin_name = wide("Output");
        let pin_types = [RegPinTypes {
            cls_major_type: &MEDIATYPE_VIDEO,
            cls_minor_type: &GUID_NULL,
        }];
        let pins = [RegFilterPins {
            str_name: pin_name.as_ptr(),
            b_rendered: 0,
            b_output: 1,
            b_zero: 0,
            b_many: 0,
            cls_connects_to_filter: &GUID_NULL,
            str_connects_to_pin: std::ptr::null(),
            n_media_types: pin_types.len() as u32,
            lp_media_type: pin_types.as_ptr(),
        }];
        let reg_filter2 = RegFilter2 {
            dw_version: 1,
            dw_merit: VCAM_MERIT,
            c_pins: pins.len() as u32,
            rg_pins: pins.as_ptr(),
        };

        unsafe {
            let hr = CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED);
            // S_OK/S_FALSE both balance with one CoUninitialize.
            let uninitialize = hr >= 0;
            if !uninitialize && hr != RPC_E_CHANGED_MODE {
                return Err(format!("CoInitializeEx failed (HRESULT 0x{hr:08X})."));
            }
            let result = create_filter_data_inner(&reg_filter2);
            if uninitialize {
                CoUninitialize();
            }
            result
        }
    }

    /// The CoCreateInstance + CreateFilterData half, with COM
    /// already initialized by the caller.
    unsafe fn create_filter_data_inner(reg_filter2: &RegFilter2) -> Result<Vec<u8>, String> {
        let mut object: *mut c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_FILTER_MAPPER2,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IAM_FILTER_DATA,
            &mut object,
        );
        if hr < 0 || object.is_null() {
            return Err(format!(
                "creating the filter mapper (IAMFilterData) failed (HRESULT 0x{hr:08X})."
            ));
        }
        let filter_data = object as *mut IamFilterData;
        let mut data: *mut u8 = std::ptr::null_mut();
        let mut size: u32 = 0;
        let hr =
            ((*(*filter_data).vtbl).create_filter_data)(object, reg_filter2, &mut data, &mut size);
        ((*(*filter_data).vtbl).release)(object);
        if hr < 0 || data.is_null() || size == 0 {
            if !data.is_null() {
                CoTaskMemFree(data as *mut c_void);
            }
            return Err(format!(
                "IAMFilterData::CreateFilterData failed (HRESULT 0x{hr:08X})."
            ));
        }
        let bytes = std::slice::from_raw_parts(data, size as usize).to_vec();
        CoTaskMemFree(data as *mut c_void);
        Ok(bytes)
    }

    /// Registration in one hive, then read-back verification of
    /// every value written. Equivalent to what the filter's
    /// `DllRegisterServer` + device-category registration writes;
    /// used directly for the per-user fallback and as the elevated
    /// helper's fallback when `DllRegisterServer` itself fails. The
    /// binary `FilterData` value is best-effort: failing to generate
    /// or write it returns a warning string instead of failing the
    /// registration.
    fn register_in_hive(
        hive: *mut c_void,
        dll_path: &std::path::Path,
    ) -> Result<Option<String>, String> {
        let dll = dll_path.to_string_lossy().into_owned();

        let clsid = create_key(hive, &clsid_key())?;
        set_string(&clsid, None, VCAM_FRIENDLY_NAME)?;

        let inproc = create_key(hive, &inproc_server_key())?;
        set_string(&inproc, None, &dll)?;
        set_string(&inproc, Some("ThreadingModel"), "Both")?;

        let instance = create_key(hive, &category_instance_key())?;
        set_string(&instance, Some("CLSID"), VCAM_CLSID)?;
        set_string(&instance, Some("FriendlyName"), VCAM_FRIENDLY_NAME)?;
        set_string(&instance, Some("DevicePath"), VCAM_FRIENDLY_NAME)?;
        set_dword(&instance, "Merit", VCAM_MERIT)?;
        // Best-effort FilterData (see create_filter_data): proceed
        // without it rather than failing the whole registration.
        let filter_data_warning = match create_filter_data() {
            Ok(data) => set_binary(&instance, "FilterData", &data).err().map(|error| {
                format!("Virtual webcam FilterData was not written ({error}); continuing without it.")
            }),
            Err(error) => Some(format!(
                "Virtual webcam FilterData was not generated ({error}); continuing without it."
            )),
        };

        // Verify by reading back from the same hive: a half-written
        // registration would list a device that fails to open in
        // every other app.
        let checks = [
            (query_string(&inproc, None), dll.clone(), "InprocServer32"),
            (
                query_string(&inproc, Some("ThreadingModel")),
                "Both".into(),
                "ThreadingModel",
            ),
            (
                query_string(&instance, Some("CLSID")),
                VCAM_CLSID.into(),
                "category instance CLSID",
            ),
            (
                query_string(&instance, Some("FriendlyName")),
                VCAM_FRIENDLY_NAME.into(),
                "FriendlyName",
            ),
            (
                query_string(&instance, Some("DevicePath")),
                VCAM_FRIENDLY_NAME.into(),
                "DevicePath",
            ),
        ];
        for (actual, expected, what) in checks {
            if actual.as_deref() != Some(expected.as_str()) {
                return Err(format!(
                    "registry verification failed for {what} in {}: expected {expected:?}, \
                     read back {actual:?}.",
                    hive_name(hive)
                ));
            }
        }
        let merit = query_dword(&instance, "Merit");
        if merit != Some(VCAM_MERIT) {
            return Err(format!(
                "registry verification failed for Merit in {}: expected {VCAM_MERIT:#010X}, \
                 read back {merit:?}.",
                hive_name(hive)
            ));
        }
        Ok(filter_data_warning)
    }

    /// What one hive currently holds for this filter, read fresh.
    struct Registration {
        dll_path: Option<String>,
        friendly_name: Option<String>,
        device_path: Option<String>,
        merit: Option<u32>,
        filter_data_len: Option<u32>,
    }

    fn read_registration(hive: *mut c_void) -> Registration {
        let inproc = open_key(hive, &inproc_server_key());
        let instance = open_key(hive, &category_instance_key());
        Registration {
            dll_path: inproc.as_ref().and_then(|key| query_string(key, None)),
            friendly_name: instance
                .as_ref()
                .and_then(|key| query_string(key, Some("FriendlyName"))),
            device_path: instance
                .as_ref()
                .and_then(|key| query_string(key, Some("DevicePath"))),
            merit: instance.as_ref().and_then(|key| query_dword(key, "Merit")),
            filter_data_len: instance
                .as_ref()
                .and_then(|key| query_binary_len(key, "FilterData")),
        }
    }

    impl Registration {
        /// True when this hive lists the device pointing at `dll`
        /// (the exact path this build registers).
        fn points_at(&self, dll: &std::path::Path) -> bool {
            self.dll_path.as_deref() == Some(dll.to_string_lossy().as_ref())
                && self.friendly_name.as_deref() == Some(VCAM_FRIENDLY_NAME)
        }

        fn describe(&self, hive: &str) -> String {
            match &self.dll_path {
                None => format!("{hive}: not registered"),
                Some(path) => format!(
                    "{hive}: DLL {path} ({}), FriendlyName {:?}, DevicePath {:?}, \
                     Merit {}, FilterData {}",
                    if std::path::Path::new(path).is_file() {
                        "exists"
                    } else {
                        "MISSING FILE"
                    },
                    self.friendly_name.as_deref().unwrap_or("-"),
                    self.device_path.as_deref().unwrap_or("-"),
                    self.merit
                        .map(|merit| format!("{merit:#010X}"))
                        .unwrap_or_else(|| "-".into()),
                    self.filter_data_len
                        .map(|len| format!("{len} bytes"))
                        .unwrap_or_else(|| "absent".into()),
                ),
            }
        }
    }

    /// Every DirectShow video-input category instance in one hive.
    fn list_category_instances(hive: *mut c_void) -> Vec<CategoryInstance> {
        let parent = format!(
            r"Software\Classes\CLSID\{}\Instance",
            super::VIDEO_INPUT_CATEGORY_CLSID
        );
        let Some(key) = open_key(hive, &parent) else {
            return Vec::new();
        };
        let mut instances = Vec::new();
        for index in 0..1024u32 {
            let mut name = vec![0u16; 512];
            let mut name_len = name.len() as u32;
            let status = unsafe {
                RegEnumKeyExW(
                    key.0,
                    index,
                    name.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if status != ERROR_SUCCESS {
                break; // ERROR_NO_MORE_ITEMS or unreadable: stop.
            }
            let name = String::from_utf16_lossy(&name[..name_len as usize]);
            let instance = open_key(hive, &format!(r"{parent}\{name}"));
            instances.push(CategoryInstance {
                hive: hive_name(hive),
                clsid: instance
                    .as_ref()
                    .and_then(|key| query_string(key, Some("CLSID"))),
                friendly_name: instance
                    .as_ref()
                    .and_then(|key| query_string(key, Some("FriendlyName"))),
                name,
            });
        }
        instances
    }

    /// Deletes every duplicate "Camera Link" category instance so
    /// the camera is listed exactly once (see
    /// `instances_to_delete`), plus the per-user COM registration
    /// and DLL when a machine registration exists. Verified by
    /// re-enumerating: returns a warning when a duplicate could
    /// not be removed instead of silently leaving it listed twice.
    /// HKLM duplicates need the elevated helper, so from the
    /// unelevated app they are reported, not hidden.
    fn dedupe_registrations() -> Option<String> {
        let mut instances = list_category_instances(HKEY_LOCAL_MACHINE);
        instances.extend(list_category_instances(HKEY_CURRENT_USER));
        let machine = instances
            .iter()
            .any(|i| i.hive == "HKLM" && i.name == VCAM_CLSID);
        for (hive_name_str, name) in instances_to_delete(&instances) {
            let hive = if hive_name_str == "HKLM" {
                HKEY_LOCAL_MACHINE
            } else {
                HKEY_CURRENT_USER
            };
            let parent = format!(
                r"Software\Classes\CLSID\{}\Instance",
                super::VIDEO_INPUT_CATEGORY_CLSID
            );
            if let Err(error) = delete_tree(hive, &parent, &name) {
                link_core::log(&format!("vcam dedupe: {error}"));
            }
        }
        if machine {
            // Per-user COM registration/DLL would shadow nothing
            // once HKLM is canonical, but leaving them invites the
            // duplicate listing back; remove both.
            let _ = delete_tree(HKEY_CURRENT_USER, r"Software\Classes\CLSID", VCAM_CLSID);
            if let Ok(path) = dll_path() {
                let _ = std::fs::remove_file(path);
            }
        }
        let mut remaining = list_category_instances(HKEY_LOCAL_MACHINE);
        remaining.extend(list_category_instances(HKEY_CURRENT_USER));
        let duplicates = instances_to_delete(&remaining);
        if duplicates.is_empty() {
            None
        } else {
            Some(format!(
                "A duplicate Camera Link registration could not be removed ({});                  use \"Register virtual webcam for all apps\" and approve the                  administrator prompt so it can be cleaned up.",
                duplicates
                    .iter()
                    .map(|(hive, name)| format!("{hive} Instance\\{name}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
    }

    /// Diagnostics for the UI, read from the registry as it is now.
    pub fn diagnostics() -> String {
        let system = read_registration(HKEY_LOCAL_MACHINE);
        let user = read_registration(HKEY_CURRENT_USER);
        let mut instances = list_category_instances(HKEY_LOCAL_MACHINE);
        instances.extend(list_category_instances(HKEY_CURRENT_USER));
        let listed = instances
            .iter()
            .filter(|i| {
                i.clsid.as_deref() == Some(VCAM_CLSID)
                    || i.friendly_name.as_deref() == Some(VCAM_FRIENDLY_NAME)
            })
            .count();
        format!(
            "{}\n{}\nCategory {} Instance\\{}; listed {listed} time(s) \
             (must be exactly 1); DLL architecture {} \
             ({}-bit apps only; 32-bit apps cannot use it).",
            system.describe("System (HKLM, enumerated by Meet/OBS)"),
            user.describe("Per-user (HKCU, fallback only)"),
            super::VIDEO_INPUT_CATEGORY_CLSID,
            VCAM_CLSID,
            std::env::consts::ARCH,
            if cfg!(target_pointer_width = "64") {
                64
            } else {
                32
            },
        )
    }

    /// True when the machine registration already points at the
    /// current embedded DLL in ProgramData, byte for byte: no
    /// elevation needed on this enable.
    fn system_registration_current() -> Option<std::path::PathBuf> {
        let dll = system_dll_path().ok()?;
        if !read_registration(HKEY_LOCAL_MACHINE).points_at(&dll) {
            return None;
        }
        match std::fs::read(&dll) {
            Ok(existing) if existing == EMBEDDED_DLL => Some(dll),
            _ => None,
        }
    }

    /// Makes sure other apps can enumerate "Camera Link" and returns
    /// the DLL to load for the sender plus a status note. With
    /// `elevate`, a missing/stale machine registration is fixed via
    /// the elevated helper (one UAC prompt) and verified in HKLM;
    /// declining elevation falls back to per-user registration with
    /// a plain warning instead of a false success. Without
    /// `elevate` (decoder thread) no prompt is shown.
    pub fn ensure_registered(elevate: bool) -> Result<(std::path::PathBuf, String), String> {
        // Serialize the UI registration action and the decoder
        // thread's Sender::start: without this, the decoder could
        // write the per-user fallback after the elevated cleanup
        // deleted it (its system check ran before HKLM existed),
        // leaving HKCU + HKLM instances and the camera listed
        // twice. The check is re-done inside the lock.
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        ensure_registered_locked(elevate)
    }

    fn ensure_registered_locked(elevate: bool) -> Result<(std::path::PathBuf, String), String> {
        if EMBEDDED_DLL.is_empty() {
            return Err("this build does not embed the virtual webcam filter DLL \
                 (CAMERA_LINK_VCAM_DLL was an empty placeholder)."
                .into());
        }
        if let Some(dll) = system_registration_current() {
            let warning = dedupe_registrations().unwrap_or_default();
            return Ok((
                dll.clone(),
                format!(
                    "Virtual webcam \"{VCAM_FRIENDLY_NAME}\" is registered system-wide ({}); \
                     select it in Meet, OBS or another DirectShow app. {warning}",
                    dll.display()
                ),
            ));
        }
        if elevate {
            match run_elevated_helper("--vcam-register-system") {
                Ok(()) => {
                    // Verify in the hive enumeration actually reads.
                    // The helper reporting success is not enough: a
                    // registration written to the wrong place was
                    // exactly the 0.3.1 failure.
                    if let Some(dll) = system_registration_current() {
                        let warning = dedupe_registrations().unwrap_or_default();
                        return Ok((
                            dll.clone(),
                            format!(
                                "Virtual webcam \"{VCAM_FRIENDLY_NAME}\" registered system-wide ({}); \
                                 select it in Meet, OBS or another DirectShow app. \
                                 If an app was already open, restart it to refresh its camera list. {warning}",
                                dll.display()
                            ),
                        ));
                    }
                    return Err("the elevated registration finished but HKLM does not list \
                         Camera Link with the current DLL; see the diagnostics below."
                        .into());
                }
                Err(error) => {
                    // Declined UAC or helper failure: keep frames
                    // flowing via the per-user fallback, but say
                    // clearly that most apps will not list it.
                    let (dll, warning) = register_per_user()?;
                    return Ok((
                        dll,
                        format!(
                            "System-wide registration did not happen ({error}). \
                             Registered per-user only: most apps (Meet, OBS) enumerate \
                             machine-registered cameras and will NOT list Camera Link. \
                             Use \"Register virtual webcam for all apps\" and approve \
                             the administrator prompt. {warning}"
                        ),
                    ));
                }
            }
        }
        let (dll, warning) = register_per_user()?;
        Ok((
            dll,
            format!(
                "Virtual webcam registered per-user only; Meet/OBS enumerate \
                 machine-registered cameras, so use \"Register virtual webcam \
                 for all apps\" in Camera Link. {warning}"
            ),
        ))
    }

    /// Per-user fallback: extract to LOCALAPPDATA and register HKCU.
    fn register_per_user() -> Result<(std::path::PathBuf, String), String> {
        let (dll, extract_warning) = extract_dll_to(dll_path()?)?;
        let filter_data_warning = register_in_hive(HKEY_CURRENT_USER, &dll)?;
        let mut note = format!(
            "Virtual webcam \"{VCAM_FRIENDLY_NAME}\" registered for this user ({}).",
            dll.display()
        );
        for warning in [extract_warning, filter_data_warning].into_iter().flatten() {
            note = format!("{warning} {note}");
        }
        Ok((dll, note))
    }

    pub fn unregister() -> Result<(), String> {
        // Machine registration first (elevated): if the user declines
        // or it fails, report that instead of claiming removal while
        // other apps still list the device.
        if read_registration(HKEY_LOCAL_MACHINE).dll_path.is_some() {
            run_elevated_helper("--vcam-unregister-system")?;
            if read_registration(HKEY_LOCAL_MACHINE).dll_path.is_some() {
                return Err("the elevated unregistration finished but HKLM still lists \
                     Camera Link; see the diagnostics below."
                    .into());
            }
        }
        unregister_hive(HKEY_CURRENT_USER)?;
        let _ = dedupe_registrations();
        if let Ok(path) = dll_path() {
            // Best effort: the file stays if another app has it
            // loaded, which is harmless once unregistered.
            let _ = std::fs::remove_file(path);
        }
        Ok(())
    }

    fn unregister_hive(hive: *mut c_void) -> Result<(), String> {
        // Delete the category instance first (unlists the device),
        // then the COM registration.
        delete_tree(
            hive,
            &format!(
                r"Software\Classes\CLSID\{}\Instance",
                super::VIDEO_INPUT_CATEGORY_CLSID
            ),
            VCAM_CLSID,
        )?;
        delete_tree(hive, r"Software\Classes\CLSID", VCAM_CLSID)
    }

    fn delete_tree(hive: *mut c_void, parent: &str, sub_key: &str) -> Result<(), String> {
        let wide_parent = wide(parent);
        let mut key: *mut c_void = std::ptr::null_mut();
        let status =
            unsafe { RegOpenKeyExW(hive, wide_parent.as_ptr(), 0, KEY_ALL_ACCESS, &mut key) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(()); // never registered
        }
        if status != ERROR_SUCCESS {
            return Err(format!(
                "opening registry key {}\\{parent} failed (error {status}).",
                hive_name(hive)
            ));
        }
        let key = RegKey(key);
        let wide_sub = wide(sub_key);
        let status = unsafe { RegDeleteTreeW(key.0, wide_sub.as_ptr()) };
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            return Err(format!(
                "deleting registry key {}\\{parent}\\{sub_key} failed (error {status}).",
                hive_name(hive)
            ));
        }
        Ok(())
    }

    // --- Elevated helper (same executable, UAC "runas") ---
    //
    // Upstream softcam registers through an installer that requests
    // administrator rights and calls the DLL's DllRegisterServer,
    // which writes HKLM. This mirrors that: the helper instance
    // extracts the embedded DLL to ProgramData and calls
    // DllRegisterServer / DllUnregisterServer on it, so the registry
    // state is byte-for-byte what regsvr32 would produce (including
    // FilterData from the filter mapper). No paid signing is
    // involved; UAC approval is the only gate.

    pub fn helper_exit_code() -> Option<i32> {
        let arg = std::env::args().nth(1)?;
        let result = match arg.as_str() {
            "--vcam-register-system" => register_system(),
            "--vcam-unregister-system" => unregister_system(),
            _ => return None,
        };
        match result {
            Ok(()) => {
                link_core::log(&format!("vcam helper {arg}: ok"));
                Some(0)
            }
            Err(error) => {
                link_core::log(&format!("vcam helper {arg} failed: {error}"));
                Some(1)
            }
        }
    }

    fn register_system() -> Result<(), String> {
        let (dll, warning) = extract_dll_to(system_dll_path()?)?;
        if let Some(warning) = warning {
            link_core::log(&format!("vcam helper: {warning}"));
        }
        // The real registration path first (AMovieDllRegisterServer2
        // + IFilterMapper2::RegisterFilter into HKLM).
        let result = match call_dll_export(&dll, "DllRegisterServer") {
            Ok(()) if read_registration(HKEY_LOCAL_MACHINE).points_at(&dll) => Ok(()),
            Ok(()) => {
                link_core::log(
                    "vcam helper: DllRegisterServer succeeded but HKLM does not \
                     point at the ProgramData DLL; writing HKLM directly",
                );
                register_in_hive(HKEY_LOCAL_MACHINE, &dll).map(|_| ())
            }
            Err(error) => {
                link_core::log(&format!(
                    "vcam helper: DllRegisterServer failed ({error}); writing HKLM directly"
                ));
                register_in_hive(HKEY_LOCAL_MACHINE, &dll).map(|_| ())
            }
        };
        // Elevated here, so HKLM duplicates can actually be
        // removed; the unelevated app only reports them.
        if result.is_ok() {
            if let Some(warning) = dedupe_registrations() {
                link_core::log(&format!("vcam helper dedupe: {warning}"));
            }
        }
        result
    }

    fn unregister_system() -> Result<(), String> {
        if let Ok(dll) = system_dll_path() {
            if dll.is_file() {
                // Best effort: manual HKLM cleanup below is the
                // guarantee, even if the DLL export fails.
                if let Err(error) = call_dll_export(&dll, "DllUnregisterServer") {
                    link_core::log(&format!(
                        "vcam helper: DllUnregisterServer failed ({error}); \
                         removing HKLM entries directly"
                    ));
                }
            }
        }
        unregister_hive(HKEY_LOCAL_MACHINE)?;
        if let Ok(dll) = system_dll_path() {
            let _ = std::fs::remove_file(dll);
        }
        Ok(())
    }

    /// Loads the filter DLL and calls one of its `STDAPI` exports
    /// (`DllRegisterServer` / `DllUnregisterServer`).
    fn call_dll_export(dll: &std::path::Path, export: &str) -> Result<(), String> {
        #[link(name = "kernel32")]
        extern "system" {
            fn LoadLibraryW(name: *const u16) -> *mut c_void;
            fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
            fn FreeLibrary(module: *mut c_void) -> i32;
            fn GetLastError() -> u32;
        }
        type DllExportFn = unsafe extern "system" fn() -> i32;
        let wide_path = wide(&dll.to_string_lossy());
        let export_z = format!("{export}\0");
        unsafe {
            let module = LoadLibraryW(wide_path.as_ptr());
            if module.is_null() {
                return Err(format!(
                    "loading {} failed (error {})",
                    dll.display(),
                    GetLastError()
                ));
            }
            let symbol = GetProcAddress(module, export_z.as_ptr());
            if symbol.is_null() {
                FreeLibrary(module);
                return Err(format!("{} does not export {export}", dll.display()));
            }
            let function = std::mem::transmute::<*mut c_void, DllExportFn>(symbol);
            let hr = function();
            FreeLibrary(module);
            if hr < 0 {
                return Err(format!("{export} failed (HRESULT 0x{hr:08X})"));
            }
            Ok(())
        }
    }

    /// Relaunches this executable elevated with `arg`, waits for it,
    /// and reports its exit code. Error 1223 is the user declining
    /// the UAC prompt.
    fn run_elevated_helper(arg: &str) -> Result<(), String> {
        #[repr(C)]
        struct ShellExecuteInfoW {
            cb_size: u32,
            mask: u32,
            hwnd: *mut c_void,
            verb: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
            inst_app: *mut c_void,
            id_list: *mut c_void,
            class: *const u16,
            key_class: *mut c_void,
            hot_key: u32,
            icon_or_monitor: *mut c_void,
            process: *mut c_void,
        }
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteExW(info: *mut ShellExecuteInfoW) -> i32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
            fn GetExitCodeProcess(handle: *mut c_void, exit_code: *mut u32) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
            fn GetLastError() -> u32;
        }
        const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
        const SW_SHOWNORMAL: i32 = 1;
        const INFINITE: u32 = 0xFFFF_FFFF;
        const ERROR_CANCELLED: u32 = 1223;

        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot locate the Camera Link executable: {e}"))?;
        let verb = wide("runas");
        let file = wide(&exe.to_string_lossy());
        let parameters = wide(arg);
        let mut info = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            mask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: std::ptr::null_mut(),
            verb: verb.as_ptr(),
            file: file.as_ptr(),
            parameters: parameters.as_ptr(),
            directory: std::ptr::null(),
            show: SW_SHOWNORMAL,
            inst_app: std::ptr::null_mut(),
            id_list: std::ptr::null_mut(),
            class: std::ptr::null(),
            key_class: std::ptr::null_mut(),
            hot_key: 0,
            icon_or_monitor: std::ptr::null_mut(),
            process: std::ptr::null_mut(),
        };
        let launched = unsafe { ShellExecuteExW(&mut info) };
        if launched == 0 {
            let error = unsafe { GetLastError() };
            if error == ERROR_CANCELLED {
                return Err("administrator approval was declined".into());
            }
            return Err(format!(
                "launching the elevated registration helper failed (error {error})"
            ));
        }
        if info.process.is_null() {
            return Err("the elevated registration helper did not start".into());
        }
        let mut exit_code = 1u32;
        unsafe {
            WaitForSingleObject(info.process, INFINITE);
            GetExitCodeProcess(info.process, &mut exit_code);
            CloseHandle(info.process);
        }
        if exit_code != 0 {
            return Err(format!(
                "the elevated registration helper failed (exit code {exit_code}); \
                 details are in the Camera Link log"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_is_noop_and_pack_drops_padding() {
        let mut vcam = VirtualWebcam::new();
        vcam.write_i420(2, 2, &[1, 2, 9, 3, 4, 9], 3, &[5, 9], 2, &[6, 9], 2);
        assert!(vcam.buffer.is_empty());
        let mut out = Vec::new();
        pack(&mut out, &[1, 2, 9, 3, 4, 9], 3, 2, 2);
        assert_eq!(out, vec![1, 2, 3, 4]);
    }

    #[test]
    fn i420_to_bgr24_known_pixels() {
        // 2x2, one chroma sample. Y=81,U=90,V=240 is BT.601 red;
        // Y=128 neutral chroma is mid gray (130 after range expand).
        let mut out = Vec::new();
        i420_to_bgr24(
            2,
            2,
            &[81, 128, 16, 235],
            2,
            &[90],
            1,
            &[240],
            1,
            2,
            2,
            &mut out,
        );
        // Top row first, BGR order: red pixel, then grayish pixel
        // sharing the red chroma (B and G pulled down, R pushed up).
        assert_eq!(&out[0..3], &[0, 0, 255]);
        assert!(out[3] < out[5] && out[4] < out[5], "chroma shared: {out:?}");
        assert_eq!(out.len(), 2 * 2 * 3);

        // Neutral chroma: R == G == B, black/white at range ends.
        i420_to_bgr24(
            2,
            2,
            &[16, 235, 128, 128],
            2,
            &[128],
            1,
            &[128],
            1,
            2,
            2,
            &mut out,
        );
        assert_eq!(&out[0..3], &[0, 0, 0]);
        assert_eq!(&out[3..6], &[255, 255, 255]);
        assert_eq!(&out[6..9], &[130, 130, 130]);
    }

    #[test]
    fn i420_to_bgr24_scales_and_respects_strides() {
        // 4x4 source with padded strides, scaled down to 2x2: the
        // sampled luma comes from source pixels (0,0),(2,0),(0,2),(2,2).
        let y = [
            16, 0, 235, 0, 99, 99, // row 0 + padding
            0, 0, 0, 0, 99, 99, //
            235, 0, 16, 0, 99, 99, //
            0, 0, 0, 0, 99, 99,
        ];
        let mut out = Vec::new();
        i420_to_bgr24(4, 4, &y, 6, &[128, 128], 2, &[128, 128], 2, 2, 2, &mut out);
        assert_eq!(out, vec![0, 0, 0, 255, 255, 255, 255, 255, 255, 0, 0, 0]);
    }

    #[test]
    fn capped_dims_caps_and_rounds_to_multiple_of_four() {
        assert_eq!(capped_dims(3840, 2160), (1920, 1080));
        assert_eq!(capped_dims(1920, 1080), (1920, 1080));
        assert_eq!(capped_dims(1280, 720), (1280, 720));
        // Portrait phone stream: height is the binding cap.
        assert_eq!(capped_dims(1080, 1920), (604, 1080));
        // Odd sizes round down to a multiple of four (softcam rule).
        assert_eq!(capped_dims(1278, 718), (1276, 716));
        assert_eq!(capped_dims(0, 720), (0, 0));
        for (w, h) in [(4000, 3000), (720, 1280), (640, 480)] {
            let (dw, dh) = capped_dims(w, h);
            assert!(dw <= 1920 && dh <= 1080 && dw % 4 == 0 && dh % 4 == 0);
        }
    }

    #[test]
    fn registry_paths_use_placeholder_clsid_and_category() {
        assert_eq!(clsid_key(), format!(r"Software\Classes\CLSID\{VCAM_CLSID}"));
        assert_eq!(
            inproc_server_key(),
            format!(r"Software\Classes\CLSID\{VCAM_CLSID}\InprocServer32")
        );
        assert_eq!(
            category_instance_key(),
            format!(r"Software\Classes\CLSID\{VIDEO_INPUT_CATEGORY_CLSID}\Instance\{VCAM_CLSID}")
        );
        assert_eq!(
            VIDEO_INPUT_CATEGORY_CLSID,
            "{860BB310-5D01-11D0-BD3B-00A0C911CE86}"
        );
        assert_ne!(VCAM_CLSID, VIDEO_INPUT_CATEGORY_CLSID);
        // MERIT_DO_NOT_USE, as in the filter's s_reg_filter2.
        assert_eq!(VCAM_MERIT, 0x0020_0000);
    }

    #[test]
    fn display_dims_corrects_rotation_squeeze_only() {
        // Announced landscape, decoded portrait (Wi-Fi rotation):
        // display at the announced aspect to unsqueeze.
        assert_eq!(display_dims((1920, 1080), (1080, 1920)), (1920, 1080));
        assert_eq!(display_dims((1080, 1920), (1920, 1080)), (1080, 1920));
        // Matching orientation: decoded size wins, even when the
        // announced size differs (announced 4K, decoded 1080p).
        assert_eq!(display_dims((3840, 2160), (1920, 1080)), (1920, 1080));
        assert_eq!(display_dims((1920, 1080), (1920, 1080)), (1920, 1080));
        // Unknown announced size: decoded size.
        assert_eq!(display_dims((0, 0), (1080, 1920)), (1080, 1920));
    }

    #[test]
    fn canvas_format_is_stable_across_rotation() {
        // Portrait and landscape phone frames fit the same fixed
        // 1920x1080 canvas: the device format never swaps, so
        // consumer apps keep the selected camera on rotation.
        assert_eq!(VCAM_CANVAS, (1920, 1080));
        assert_eq!(canvas_fit_rect(1920, 1080), (0, 0, 1920, 1080));
        // Portrait 1080x1920 pillarboxed, centered, aspect kept.
        let (x, y, w, h) = canvas_fit_rect(1080, 1920);
        assert_eq!((y, h), (0, 1080));
        assert_eq!(w, 604);
        assert_eq!(x, (1920 - 604) / 2);
        // 4K landscape and 720p portrait fit the same canvas.
        assert_eq!(canvas_fit_rect(3840, 2160), (0, 0, 1920, 1080));
        let (_, _, w, h) = canvas_fit_rect(720, 1280);
        assert!(w < 1920 && h == 1080 && w % 4 == 0);
        assert_eq!(canvas_fit_rect(0, 0), (0, 0, 1920, 1080));
    }

    #[test]
    fn letterbox_pillarbox_bars_and_picture() {
        // 2x4 portrait white frame into the canvas: bars dark,
        // fitted rectangle white, output exactly canvas-sized.
        let y = [235u8; 8];
        let chroma = [128u8; 2];
        let rect = canvas_fit_rect(1080, 1920);
        let mut out = Vec::new();
        i420_to_bgr24_rect(
            2,
            4,
            &y,
            2,
            &chroma,
            1,
            &chroma,
            1,
            VCAM_CANVAS.0,
            VCAM_CANVAS.1,
            rect.0,
            rect.1,
            rect.2,
            rect.3,
            &mut out,
        );
        assert_eq!(out.len(), 1920 * 1080 * 3);
        assert_eq!(&out[0..3], &[24, 24, 24], "left bar");
        let center = (540 * 1920 + 960) * 3;
        assert_eq!(&out[center..center + 3], &[255, 255, 255], "picture");
        let right = (540 * 1920 + 1919) * 3;
        assert_eq!(&out[right..right + 3], &[24, 24, 24], "right bar");
    }

    #[test]
    fn i420_canvas_is_always_canvas_sized() {
        for (w, h) in [(1920usize, 1080usize), (1080, 1920), (720, 1280)] {
            let y = vec![100u8; w * h];
            let chroma = vec![128u8; w * h / 4];
            let mut out = Vec::new();
            i420_canvas(
                w,
                h,
                &y,
                w,
                &chroma,
                w / 2,
                &chroma,
                w / 2,
                canvas_fit_rect(w, h),
                &mut out,
            );
            assert_eq!(out.len(), 1920 * 1080 * 3 / 2, "{w}x{h}");
        }
    }

    #[test]
    fn dedupe_keeps_only_canonical_machine_instance() {
        let instance =
            |hive, name: &str, clsid: Option<&str>, friendly: Option<&str>| CategoryInstance {
                hive,
                name: name.into(),
                clsid: clsid.map(str::to_owned),
                friendly_name: friendly.map(str::to_owned),
            };
        // 0.3.1 per-user + 0.3.2 machine: listed twice, delete HKCU.
        let instances = vec![
            instance("HKLM", VCAM_CLSID, Some(VCAM_CLSID), Some("Camera Link")),
            instance("HKCU", VCAM_CLSID, Some(VCAM_CLSID), Some("Camera Link")),
            instance("HKLM", "{OTHER}", Some("{OTHER}"), Some("Other Cam")),
        ];
        assert_eq!(
            instances_to_delete(&instances),
            vec![("HKCU", VCAM_CLSID.to_owned())]
        );
        // Stray named instance of ours in HKLM also goes.
        let instances = vec![
            instance("HKLM", VCAM_CLSID, Some(VCAM_CLSID), Some("Camera Link")),
            instance("HKLM", "Camera Link", Some(VCAM_CLSID), Some("Camera Link")),
        ];
        assert_eq!(
            instances_to_delete(&instances),
            vec![("HKLM", "Camera Link".to_owned())]
        );
        // Per-user fallback alone: kept, listed exactly once.
        let instances = vec![instance(
            "HKCU",
            VCAM_CLSID,
            Some(VCAM_CLSID),
            Some("Camera Link"),
        )];
        assert!(instances_to_delete(&instances).is_empty());
        // Already single machine instance: nothing to delete.
        let instances = vec![instance(
            "HKLM",
            VCAM_CLSID,
            Some(VCAM_CLSID),
            Some("Camera Link"),
        )];
        assert!(instances_to_delete(&instances).is_empty());
    }

    #[test]
    fn placeholder_is_dark_and_packed() {
        let frame = placeholder_bgr24(1280, 720);
        assert_eq!(frame.len(), 1280 * 720 * 3);
        assert!(frame.iter().all(|&byte| byte == 24));
    }
}
