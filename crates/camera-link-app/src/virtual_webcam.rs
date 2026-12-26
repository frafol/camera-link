//! Virtual webcam output: the decoded phone stream as a camera other
//! apps can select.
//!
//! Per platform, honestly:
//! - Linux: real output to a v4l2loopback device (`/dev/videoN`, YU12).
//!   The kernel module is not bundled; when no loopback device exists
//!   the status explains the one-time `modprobe` setup. The app never
//!   runs sudo silently.
//! - Windows: frames are published to the `CameraLinkVirtualWebcam`
//!   named shared-memory ring read by the DirectShow filter in
//!   `crates/virtual-camera-windows`. The filter DLL must be built with
//!   MSVC and registered once (per-user); until then apps cannot see
//!   the camera. Status says so.
//! - macOS: not available. A CoreMediaIO system extension would need
//!   Apple Developer ID signing/notarization, which this project does
//!   not use; the status points to the OBS Virtual Camera fallback.
//!   No fake device is claimed.

// Only the Linux v4l2loopback writer needs `Write::write_all`.
#[cfg(target_os = "linux")]
use std::io::Write;

pub struct VirtualWebcam {
    enabled: bool,
    // Live per-frame status, owned by the decoder thread. The UI shows
    // `platform_status()` next to the toggle; surfacing this live value
    // would need a channel back to the UI thread, so it is write-only
    // for now (kept for diagnostics and that future channel).
    #[allow(dead_code)]
    status: String,
    buffer: Vec<u8>,
    #[cfg(target_os = "linux")]
    device: Option<std::fs::File>,
    #[cfg(target_os = "linux")]
    device_format: (usize, usize),
    #[cfg(target_os = "windows")]
    mapping: Option<windows_shm::Mapping>,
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
            status: String::new(),
            buffer: Vec::new(),
            #[cfg(target_os = "linux")]
            device: None,
            #[cfg(target_os = "linux")]
            device_format: (0, 0),
            #[cfg(target_os = "windows")]
            mapping: None,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Platform status shown next to the toggle, before/without frames.
    pub fn platform_status() -> &'static str {
        #[cfg(target_os = "linux")]
        {
            "Linux: outputs to a v4l2loopback device. If none exists, load it once with: sudo modprobe v4l2loopback devices=1 card_label=\"Camera Link\" exclusive_caps=1"
        }
        #[cfg(target_os = "windows")]
        {
            "Windows: frames go to shared memory for the Camera Link DirectShow filter (crates/virtual-camera-windows). The filter DLL must be built and registered once before apps can select \"Camera Link\" as a webcam."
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
            match windows_shm::Mapping::create() {
                Ok(mapping) => self.mapping = Some(mapping),
                Err(error) => {
                    self.status =
                        format!("Shared memory failed: {error}. {}", Self::platform_status())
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
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        self.buffer.clear();
        self.buffer.reserve(width * height + 2 * cw * ch);
        pack(&mut self.buffer, y, y_stride, width, height);
        pack(&mut self.buffer, u, u_stride, cw, ch);
        pack(&mut self.buffer, v, v_stride, cw, ch);
        #[cfg(target_os = "linux")]
        {
            if self.device.is_none() {
                if let Ok((file, path)) = linux::open_loopback() {
                    self.device = Some(file);
                    self.status = format!("Virtual webcam on {path} (v4l2loopback).");
                }
            }
            if let Some(device) = &mut self.device {
                if self.device_format != (width, height) {
                    match linux::set_format(device, width, height) {
                        Ok(()) => self.device_format = (width, height),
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
        #[cfg(target_os = "windows")]
        {
            if let Some(mapping) = &mut self.mapping {
                mapping.write(width, height, &self.buffer);
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = &self.buffer;
        }
    }
}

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
mod windows_shm {
    //! Named shared memory read by the DirectShow filter:
    //! header {magic u32 'CLVC', width u32, height u32, sequence u32}
    //! followed by packed I420, max 3840x2160.
    use std::ffi::c_void;

    const MAX_BYTES: usize = 16 + 3840 * 2160 * 3 / 2;

    pub struct Mapping {
        handle: *mut c_void,
        view: *mut u8,
        sequence: u32,
    }

    // The mapping is only touched from the decoder thread that owns it.
    unsafe impl Send for Mapping {}

    impl Mapping {
        pub fn create() -> Result<Self, String> {
            #[link(name = "kernel32")]
            extern "system" {
                fn CreateFileMappingW(
                    file: *mut c_void,
                    attrs: *mut c_void,
                    protect: u32,
                    size_high: u32,
                    size_low: u32,
                    name: *const u16,
                ) -> *mut c_void;
                fn MapViewOfFile(
                    handle: *mut c_void,
                    access: u32,
                    offset_high: u32,
                    offset_low: u32,
                    bytes: usize,
                ) -> *mut c_void;
            }
            let name: Vec<u16> = "Local\\CameraLinkVirtualWebcam\0".encode_utf16().collect();
            unsafe {
                let handle = CreateFileMappingW(
                    usize::MAX as *mut c_void, // INVALID_HANDLE_VALUE
                    std::ptr::null_mut(),
                    0x04, // PAGE_READWRITE
                    0,
                    MAX_BYTES as u32,
                    name.as_ptr(),
                );
                if handle.is_null() {
                    return Err("CreateFileMappingW failed".into());
                }
                let view = MapViewOfFile(handle, 0x0002, 0, 0, MAX_BYTES) as *mut u8;
                if view.is_null() {
                    return Err("MapViewOfFile failed".into());
                }
                Ok(Self {
                    handle,
                    view,
                    sequence: 0,
                })
            }
        }

        pub fn write(&mut self, width: usize, height: usize, i420: &[u8]) {
            if i420.len() + 16 > MAX_BYTES {
                return;
            }
            self.sequence = self.sequence.wrapping_add(1);
            unsafe {
                let header = std::slice::from_raw_parts_mut(self.view, 16);
                header[0..4].copy_from_slice(b"CLVC");
                header[4..8].copy_from_slice(&(width as u32).to_le_bytes());
                header[8..12].copy_from_slice(&(height as u32).to_le_bytes());
                // Sequence last: readers treat a changed sequence as a
                // complete new frame.
                std::ptr::copy_nonoverlapping(i420.as_ptr(), self.view.add(16), i420.len());
                header[12..16].copy_from_slice(&self.sequence.to_le_bytes());
            }
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            #[link(name = "kernel32")]
            extern "system" {
                fn UnmapViewOfFile(view: *const c_void) -> i32;
                fn CloseHandle(handle: *mut c_void) -> i32;
            }
            unsafe {
                UnmapViewOfFile(self.view as *const c_void);
                CloseHandle(self.handle);
            }
        }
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
}
