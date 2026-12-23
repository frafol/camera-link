//! Camera Link desktop app.
// No console window on Windows: this is a GUI app, not a terminal tool.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
//!
//! Material You styled egui interface: tonal surfaces, large radii, animated
//! connection states. The phone is reached over Android Open Accessory with
//! an ADB fallback; decoded frames are shown here and republished on a local
//! socket for the OBS plugin.

mod i18n;
mod theme;

use eframe::egui;
use link_core::aoa::UsbCandidate;
use link_core::{adb, aoa, update, LinkEvent, LinkSession, TransportKind};
use link_protocol::{encode_message, Packet};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use std::io::Read;
use std::time::{Duration, Instant};

fn main() -> eframe::Result {
    link_core::log(concat!("app start v", env!("CARGO_PKG_VERSION")));
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Camera Link")
        .with_inner_size([1120.0, 780.0])
        .with_min_inner_size([640.0, 500.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../icons/icon.png")) {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let result = eframe::run_native(
        "Camera Link",
        options,
        Box::new(|cc| {
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    );
    match result {
        Ok(()) => terminate_process(),
        error => error,
    }
}

/// Ends the process without running DLL detach handlers or destructors. On
/// Windows `std::process::exit` can deadlock while a USB thread is inside
/// libusb/UsbDk (scan or connection in progress), leaving a windowless
/// process behind.
fn terminate_process() -> ! {
    link_core::log("process terminating");
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
        }
        // SAFETY: the pseudo handle of the current process is always valid.
        unsafe {
            TerminateProcess(GetCurrentProcess(), 0);
        }
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn _exit(status: i32) -> !;
        }
        // SAFETY: _exit has no preconditions.
        unsafe { _exit(0) }
    }
    #[allow(unreachable_code)]
    {
        std::process::exit(0)
    }
}

/// Armed as soon as the window is asked to close: if the normal shutdown
/// stalls (renderer or USB driver), the process is terminated anyway.
fn arm_exit_watchdog() {
    static ARMED: std::sync::Once = std::sync::Once::new();
    ARMED.call_once(|| {
        link_core::log("window close requested");
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(2));
            terminate_process();
        });
    });
}

#[derive(PartialEq, Clone, Copy)]
enum Section {
    Devices,
    Preview,
    Obs,
    Updates,
    Settings,
}

#[derive(PartialEq)]
enum Phase {
    Idle,
    Scanning,
    Connecting,
    Streaming,
}

struct App {
    section: Section,
    phase: Phase,
    candidates: Vec<UsbCandidate>,
    session: Option<LinkSession>,
    transport: Option<TransportKind>,
    device_name: String,
    status: String,
    error: Option<String>,
    decoder: Option<Decoder>,
    sps_pps: Vec<u8>,
    rgb_buf: Vec<u8>,
    texture: Option<egui::TextureHandle>,
    frame_size: (u32, u32),
    stream_fps: u8,
    frames_decoded: u64,
    frames_received: u64,
    decode_errors: u64,
    fps_window_start: Instant,
    fps_window_frames: u64,
    measured_fps: f32,
    update: Option<update::UpdateInfo>,
    update_checked: bool,
    update_rx: Option<std::sync::mpsc::Receiver<Result<Option<update::UpdateInfo>, String>>>,
    update_download_rx: Option<std::sync::mpsc::Receiver<Result<std::path::PathBuf, String>>>,
    verified_installer: Option<std::path::PathBuf>,
    obs_republisher: std::sync::Arc<std::sync::Mutex<ObsRepublisher>>,
    obs_keyframe_requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
    obs_bind_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    update_error: Option<String>,
    i18n: i18n::I18n,
    obs_status: Option<String>,
    obs_rx: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    adb_rx: Option<std::sync::mpsc::Receiver<Result<std::path::PathBuf, String>>>,
    driver_waiting: bool,
    driver_waiting_since: Option<Instant>,
    driver_rx: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    pending_connect: Option<UsbCandidate>,
    scan_rx: Option<std::sync::mpsc::Receiver<Result<Vec<UsbCandidate>, String>>>,
    connect_rx: Option<std::sync::mpsc::Receiver<Result<LinkSession, String>>>,
    preview_fullscreen: bool,
    video_window_open: bool,
}

impl App {
    fn new() -> Self {
        let (obs_republisher, obs_keyframe_requested, obs_bind_error) = spawn_obs_republisher();
        let i18n = i18n::I18n::new();
        Self {
            section: Section::Devices,
            phase: Phase::Idle,
            candidates: Vec::new(),
            session: None,
            transport: None,
            device_name: String::new(),
            status: i18n
                .t("Connect your phone with a USB cable, then scan.")
                .into(),
            error: None,
            decoder: None,
            sps_pps: Vec::new(),
            rgb_buf: Vec::new(),
            texture: None,
            frame_size: (0, 0),
            stream_fps: 0,
            frames_decoded: 0,
            frames_received: 0,
            decode_errors: 0,
            fps_window_start: Instant::now(),
            fps_window_frames: 0,
            measured_fps: 0.0,
            update: None,
            update_checked: false,
            update_rx: None,
            update_download_rx: None,
            verified_installer: None,
            obs_republisher,
            obs_keyframe_requested,
            obs_bind_error,
            update_error: None,
            i18n,
            obs_status: None,
            obs_rx: None,
            adb_rx: None,
            driver_waiting: false,
            driver_waiting_since: None,
            driver_rx: None,
            pending_connect: None,
            scan_rx: None,
            connect_rx: None,
            preview_fullscreen: false,
            video_window_open: false,
        }
    }

    fn scan(&mut self) {
        if self.scan_rx.is_some()
            || self.phase == Phase::Connecting
            || self.phase == Phase::Streaming
        {
            return;
        }
        self.phase = Phase::Scanning;
        self.error = None;
        self.status = self.i18n.t("Scanning USB devices...").into();
        let (tx, rx) = std::sync::mpsc::channel();
        self.scan_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(aoa::scan());
        });
    }

    fn connect_aoa(&mut self, candidate: UsbCandidate) {
        if self.connect_rx.is_some()
            || self.phase == Phase::Connecting
            || self.phase == Phase::Streaming
        {
            return;
        }
        self.error = None;
        self.phase = Phase::Connecting;
        self.status =
            self.i18n
                .t("Connecting to {} over USB...")
                .replacen("{}", &candidate.name, 1);
        let (tx, rx) = std::sync::mpsc::channel();
        self.connect_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(aoa::connect(candidate));
        });
    }

    fn connect_adb(&mut self) {
        if self.connect_rx.is_some()
            || self.phase == Phase::Connecting
            || self.phase == Phase::Streaming
        {
            return;
        }
        self.error = None;
        self.phase = Phase::Connecting;
        self.status = self.i18n.t("Connecting through ADB fallback...").into();
        let (tx, rx) = std::sync::mpsc::channel();
        self.connect_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(adb::connect(8765));
        });
    }

    fn poll_usb_operations(&mut self) {
        if let Some(rx) = &self.scan_rx {
            match rx.try_recv() {
                Ok(Ok(candidates)) => {
                    self.scan_rx = None;
                    self.candidates = candidates;
                    self.phase = Phase::Idle;
                    self.status = if self.candidates.is_empty() {
                        self.i18n
                            .t("No phone found. Check that the cable supports data and unlock the phone.")
                            .into()
                    } else {
                        self.i18n
                            .t("Found {} USB device(s). Select your phone to connect.")
                            .replacen("{}", &self.candidates.len().to_string(), 1)
                    };
                }
                Ok(Err(error)) => {
                    self.scan_rx = None;
                    self.phase = Phase::Idle;
                    self.error = Some(self.i18n.t("USB scan failed: {}").replacen(
                        "{}",
                        &error.to_string(),
                        1,
                    ));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.scan_rx = None;
                    self.phase = Phase::Idle;
                    self.error = Some(self.i18n.t("USB scan stopped unexpectedly.").into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.connect_rx {
            match rx.try_recv() {
                Ok(Ok(session)) => {
                    self.connect_rx = None;
                    self.session = Some(session);
                }
                Ok(Err(error)) => {
                    self.connect_rx = None;
                    self.phase = Phase::Idle;
                    self.error = Some(error);
                    self.status = self
                        .i18n
                        .t("Connection failed. Check the phone prompt and USB cable, then retry.")
                        .into();
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.connect_rx = None;
                    self.phase = Phase::Idle;
                    self.error = Some(
                        self.i18n
                            .t("Connection attempt stopped unexpectedly.")
                            .into(),
                    );
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn disconnect(&mut self) {
        self.reset_session(self.i18n.t("Disconnected.").into(), None);
    }

    /// Single teardown path for user disconnect, transport drop, errors and
    /// closed channels: clears every piece of per-session state.
    fn reset_session(&mut self, status: String, error: Option<String>) {
        self.session = None;
        self.transport = None;
        self.phase = Phase::Idle;
        self.decoder = None;
        self.texture = None;
        self.sps_pps.clear();
        self.frame_size = (0, 0);
        self.stream_fps = 0;
        self.frames_decoded = 0;
        self.frames_received = 0;
        self.decode_errors = 0;
        self.fps_window_frames = 0;
        self.fps_window_start = Instant::now();
        self.measured_fps = 0.0;
        self.status = status;
        if error.is_some() {
            self.error = error;
        }
        if let Ok(mut republisher) = self.obs_republisher.lock() {
            republisher.last_config = None;
            for client in &mut republisher.clients {
                client.awaiting_keyframe = true;
            }
        }
    }

    fn poll_session(&mut self, ctx: &egui::Context) {
        // Drain first, process after: handling a packet mutates self.
        let mut events = Vec::new();
        let mut channel_closed = false;
        if let Some(session) = &self.session {
            loop {
                match session.events.try_recv() {
                    Ok(event) => events.push(event),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        channel_closed = true;
                        break;
                    }
                }
            }
        }
        let last_packet = events
            .iter()
            .rposition(|e| matches!(e, LinkEvent::Packet(_)));
        for (index, event) in events.into_iter().enumerate() {
            match event {
                LinkEvent::Connected { kind, device_name } => {
                    self.transport = Some(kind);
                    self.device_name = device_name;
                    self.phase = Phase::Streaming;
                    self.section = Section::Preview;
                    self.status = self
                        .i18n
                        .t("Connected. Start LIVE on the phone if the picture is black.")
                        .into();
                    if let Some(session) = &self.session {
                        let _ = session.control.send(Packet::RequestKeyframe);
                    }
                }
                LinkEvent::Packet(packet) => {
                    self.on_packet(ctx, packet, Some(index) == last_packet)
                }
                LinkEvent::Disconnected(reason) => {
                    link_core::log(&format!("disconnected: {reason}"));
                    // Shown as an error too: otherwise the preview just falls
                    // back to its empty state with no visible explanation.
                    self.reset_session(reason.clone(), Some(reason));
                    return;
                }
                LinkEvent::Error(error) => {
                    link_core::log(&format!("session error: {error}"));
                    self.reset_session(
                        self.i18n
                            .t("Connection failed. Check the phone prompt and USB cable, then retry.")
                            .into(),
                        Some(error),
                    );
                    return;
                }
            }
        }
        if channel_closed && self.session.is_some() {
            self.reset_session(self.i18n.t("Connection closed.").into(), None);
        }
        // A late OBS client asked for a fresh keyframe.
        if self
            .obs_keyframe_requested
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            if let Some(session) = &self.session {
                let _ = session.control.send(Packet::RequestKeyframe);
            }
        }
    }

    fn on_packet(&mut self, ctx: &egui::Context, packet: Packet, upload_texture: bool) {
        // Republish for the OBS plugin before decoding for the preview.
        if matches!(packet, Packet::Config { .. } | Packet::Frame { .. }) {
            let message = encode_message(&packet);
            let is_config = matches!(packet, Packet::Config { .. });
            let is_key = matches!(packet, Packet::Frame { key: true, .. });
            if let Ok(mut republisher) = self.obs_republisher.lock() {
                if is_config {
                    // Cached so an OBS source added mid-stream can start.
                    republisher.last_config = Some(message.clone());
                }
                republisher.publish(&message, is_config, is_key);
            }
        }
        match packet {
            Packet::Config {
                width,
                height,
                fps,
                sps_pps,
            } => {
                self.frame_size = (width as u32, height as u32);
                self.stream_fps = fps;
                self.sps_pps = sps_pps;
                self.decoder = Decoder::new().ok();
                link_core::log(&format!("video config {width}x{height}@{fps}"));
            }
            Packet::Frame { key, data, .. } => {
                self.frames_received += 1;
                if self.frames_received == 1 {
                    link_core::log(&format!("first frame: key={key} bytes={}", data.len()));
                }
                let Some(decoder) = &mut self.decoder else {
                    return;
                };
                let mut annexb = Vec::with_capacity(self.sps_pps.len() + data.len());
                if key {
                    annexb.extend_from_slice(&self.sps_pps);
                }
                annexb.extend_from_slice(&data);
                let decoded = decoder.decode(&annexb);
                if let Err(error) = &decoded {
                    self.decode_errors += 1;
                    if self.decode_errors == 1 {
                        link_core::log(&format!("decode error: {error}"));
                    }
                }
                if let Ok(Some(yuv)) = decoded {
                    // Decode every frame (deltas depend on them) but only
                    // convert/upload the newest one in this batch.
                    if !upload_texture {
                        self.frames_decoded += 1;
                        self.fps_window_frames += 1;
                        return;
                    }
                    let (width, height) = yuv.dimensions();
                    // Preview conversion at half resolution for large
                    // frames: full-res CPU RGB conversion every frame is
                    // what made the preview lag despite 50-60 decoded FPS.
                    let step = if width > 1600 { 2 } else { 1 };
                    let (out_w, out_h) = (width / step, height / step);
                    let (ys, us, vs) = yuv.strides();
                    let (yp, up, vp) = (yuv.y(), yuv.u(), yuv.v());
                    self.rgb_buf.resize(out_w * out_h * 3, 0);
                    let rgb = &mut self.rgb_buf;
                    for oy in 0..out_h {
                        let y = oy * step;
                        for ox in 0..out_w {
                            let x = ox * step;
                            let yy = yp[y * ys + x] as f32;
                            let uu = up[(y / 2) * us + x / 2] as f32 - 128.0;
                            let vv = vp[(y / 2) * vs + x / 2] as f32 - 128.0;
                            let i = (oy * out_w + ox) * 3;
                            rgb[i] = (yy + 1.5748 * vv).clamp(0.0, 255.0) as u8;
                            rgb[i + 1] = (yy - 0.1873 * uu - 0.4681 * vv).clamp(0.0, 255.0) as u8;
                            rgb[i + 2] = (yy + 1.8556 * uu).clamp(0.0, 255.0) as u8;
                        }
                    }
                    let image = egui::ColorImage::from_rgb([out_w, out_h], rgb);
                    match &mut self.texture {
                        Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                        None => {
                            self.texture = Some(ctx.load_texture(
                                "live-preview",
                                image,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                    self.frames_decoded += 1;
                    self.fps_window_frames += 1;
                    let elapsed = self.fps_window_start.elapsed();
                    if elapsed >= Duration::from_millis(500) {
                        self.measured_fps = self.fps_window_frames as f32 / elapsed.as_secs_f32();
                        self.fps_window_start = Instant::now();
                        self.fps_window_frames = 0;
                    }
                }
            }
            _ => {}
        }
    }

    fn check_update(&mut self) {
        if self.update_checked {
            return;
        }
        self.update_checked = true;
        let (tx, rx) = std::sync::mpsc::channel();
        self.update_rx = Some(rx);
        std::thread::spawn(move || {
            // Best-effort: a failed check never blocks the app.
            let _ = tx.send(update::check_for_update(env!("CARGO_PKG_VERSION")));
        });
    }

    fn poll_update(&mut self) {
        if let Some(rx) = &self.update_rx {
            match rx.try_recv() {
                Ok(Ok(found)) => {
                    self.update = found;
                    self.update_rx = None;
                }
                Ok(Err(error)) => {
                    // Separate field: an update failure must not overwrite
                    // the main USB status/error.
                    self.update_error =
                        Some(self.i18n.t("Could not check for updates: {}").replacen(
                            "{}",
                            &error.to_string(),
                            1,
                        ));
                    self.update_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.update_rx = None;
                    self.update_error =
                        Some(self.i18n.t("Update check stopped unexpectedly.").into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.update_download_rx {
            match rx.try_recv() {
                Ok(Ok(path)) => {
                    self.status = self
                        .i18n
                        .t("Update downloaded and SHA-256 verified: {}")
                        .replacen("{}", &path.display().to_string(), 1);
                    self.verified_installer = Some(path);
                    self.update_download_rx = None;
                }
                Ok(Err(error)) => {
                    self.update_error = Some(error);
                    self.update_download_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.update_download_rx = None;
                    self.update_error =
                        Some(self.i18n.t("Update download stopped unexpectedly.").into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn download_update(&mut self) {
        let Some(update) = self.update.clone() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        self.update_download_rx = Some(rx);
        self.status = self
            .i18n
            .t("Downloading update and verifying its SHA-256...")
            .into();
        std::thread::spawn(move || {
            let _ = tx.send(update::download_and_verify(&update));
        });
    }
}

impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Ensure background USB/OBS threads never keep the process alive
        // in Task Manager after the window is closed.
        terminate_process();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // eframe reapplies the OS theme; pin ours every frame.
        ctx.set_theme(egui::Theme::Dark);
        if ctx.input(|i| i.viewport().close_requested()) {
            arm_exit_watchdog();
        }
        self.i18n.poll();
        self.poll_obs_plugin();
        self.poll_usb_operations();
        self.poll_driver_result();
        self.poll_adb_download();
        self.check_update();
        self.poll_update();
        self.poll_session(ctx);
        if self.phase == Phase::Streaming
            || self.phase == Phase::Connecting
            || self.phase == Phase::Scanning
            || self.driver_waiting
        {
            ctx.request_repaint(); // smooth animations and 60fps preview
        } else {
            // Gentle ambient animation in idle state without spinning CPU.
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        if self.preview_fullscreen {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
            if ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::F)) {
                self.preview_fullscreen = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            } else {
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().fill(egui::Color32::BLACK))
                    .show(ctx, |ui| {
                        if let Some(texture) = &self.texture {
                            draw_video(ui, texture);
                        }
                    });
                return;
            }
        }
        if self.video_window_open {
            let texture = self.texture.clone();
            let video_title = self.i18n.t("Camera Link - video").to_string();
            let waiting = self.i18n.t("Waiting for video...").to_string();
            let mut open = true;
            ctx.show_viewport_immediate(
                egui::ViewportId::from_hash_of("camera-link-video"),
                egui::ViewportBuilder::default()
                    .with_title(video_title)
                    .with_inner_size([960.0, 540.0]),
                |ctx, _class| {
                    if ctx.input(|i| i.viewport().close_requested()) {
                        open = false;
                    }
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().fill(egui::Color32::BLACK))
                        .show(ctx, |ui| {
                            if let Some(texture) = &texture {
                                draw_video(ui, texture);
                            } else {
                                ui.centered_and_justified(|ui| {
                                    ui.label(&waiting);
                                });
                            }
                        });
                },
            );
            self.video_window_open = open;
        }

        let panel = egui::Frame::new()
            .fill(theme::SURFACE)
            .inner_margin(egui::Margin::same(28));
        egui::CentralPanel::default().frame(panel).show(ctx, |ui| {
            // Centered content column, like a Material You settings surface.
            let content_width = ui.available_width().min(880.0);
            let side = ((ui.available_width() - content_width) / 2.0).max(0.0);
            let mut rect = ui.available_rect_before_wrap();
            rect.min.x += side;
            rect.max.x = rect.min.x + content_width;
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                ui.set_max_width(content_width);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.content(ctx, ui));
            });
        });
    }
}

impl App {
    fn content(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let time = ctx.input(|i| i.time) as f32;
        // Clean two-row header: brand + status pill on top, segmented nav tabs below.
        // Keeping them separate prevents any overlap on translated labels (e.g. Italian).
        ui.horizontal(|ui| {
            let (mark, _) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::hover());
            ui.painter()
                .circle_filled(mark.center(), 12.5, theme::PRIMARY_CONTAINER);
            ui.painter()
                .circle_stroke(mark.center(), 10.0, egui::Stroke::new(2.0, theme::PRIMARY));
            ui.painter()
                .circle_filled(mark.center(), 4.2, theme::PRIMARY);
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new("CAMERA LINK")
                    .strong()
                    .size(18.0)
                    .color(theme::ON_SURFACE),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let streaming = self.phase == Phase::Streaming;
                let busy = self.phase == Phase::Scanning
                    || self.phase == Phase::Connecting
                    || self.driver_waiting;
                let (dot_color, pill_bg, status_label) = if streaming {
                    (theme::SUCCESS, theme::SUCCESS_CONTAINER, "Live")
                } else if busy {
                    (theme::WARNING, theme::SURFACE_CONTAINER_HIGH, "Working...")
                } else {
                    (
                        theme::OUTLINE,
                        theme::SURFACE_CONTAINER_HIGH,
                        "Not connected",
                    )
                };
                egui::Frame::new()
                    .fill(pill_bg)
                    .stroke(egui::Stroke::new(
                        1.0,
                        if streaming {
                            theme::SUCCESS.gamma_multiply(0.45)
                        } else {
                            theme::OUTLINE_VARIANT
                        },
                    ))
                    .corner_radius(egui::CornerRadius::same(99))
                    .inner_margin(egui::Margin::symmetric(14, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            let (dot, _) = ui
                                .allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            let pulse = if streaming || busy {
                                (time * 3.5).sin() * 0.5 + 0.5
                            } else {
                                0.0
                            };
                            if streaming || busy {
                                ui.painter().circle_filled(
                                    dot.center(),
                                    5.0 + pulse * 3.0,
                                    dot_color.gamma_multiply(0.28),
                                );
                            }
                            ui.painter().circle_filled(dot.center(), 4.2, dot_color);
                            ui.label(
                                egui::RichText::new(self.i18n.t(status_label))
                                    .color(if streaming {
                                        theme::SUCCESS
                                    } else {
                                        theme::ON_SURFACE_VARIANT
                                    })
                                    .strong()
                                    .size(14.0),
                            );
                        });
                    });
            });
        });
        ui.add_space(10.0);
        // Full-width segmented pill navigation bar.
        egui::Frame::new()
            .fill(theme::SURFACE_CONTAINER)
            .stroke(egui::Stroke::new(1.0, theme::OUTLINE_VARIANT))
            .corner_radius(egui::CornerRadius::same(16))
            .inner_margin(egui::Margin::same(5))
            .show(ui, |ui| {
                let tabs = [
                    (Section::Devices, "Devices"),
                    (Section::Preview, "Preview"),
                    (Section::Obs, "OBS"),
                    (Section::Updates, "Updates"),
                    (Section::Settings, "Settings"),
                ];
                ui.columns(tabs.len(), |cols| {
                    for (col, (section, label)) in cols.iter_mut().zip(tabs) {
                        let active = self.section == section;
                        let anim =
                            ctx.animate_bool_responsive(egui::Id::new(("nav-tab", label)), active);
                        let bg = theme::PRIMARY_CONTAINER.gamma_multiply(anim);
                        let text_color = if active {
                            theme::PRIMARY
                        } else {
                            theme::ON_SURFACE_VARIANT
                        };
                        let button = egui::Button::new(
                            egui::RichText::new(self.i18n.t(label))
                                .size(15.0)
                                .color(text_color)
                                .strong(),
                        )
                        .fill(bg)
                        .stroke(if active {
                            egui::Stroke::new(1.0, theme::PRIMARY.gamma_multiply(0.4 * anim))
                        } else {
                            egui::Stroke::NONE
                        })
                        .corner_radius(egui::CornerRadius::same(12))
                        .min_size(egui::vec2(col.available_width(), 38.0));
                        if col.add(button).clicked() {
                            self.section = section;
                        }
                    }
                });
            });
        ui.add_space(14.0);
        match self.section {
            Section::Obs => {
                theme::card(ui, |ui| {
                    ui.label(
                        egui::RichText::new(self.i18n.t("Camera Link in OBS"))
                            .strong()
                            .size(18.0),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        self.i18n
                            .t("1. Download and install the plugin with the button below."),
                    );
                    ui.label(
                        self.i18n
                            .t("2. Keep Camera Link open and connected to the phone."),
                    );
                    ui.label(self.i18n.t("3. In OBS: Sources -> + -> Camera Link."));
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(self.i18n.t(
                            "The desktop app owns the USB connection and passes frames to the plugin over a local socket: app and OBS never fight over the phone.",
                        ))
                        .color(theme::ON_SURFACE_VARIANT),
                    );
                    ui.add_space(10.0);
                    if self.obs_rx.is_some() {
                        ui.spinner();
                        ui.label(self.i18n.t("Downloading OBS plugin..."));
                    } else if theme::filled_button(ui, self.i18n.t("Download & install OBS plugin"))
                        .clicked()
                    {
                        self.download_obs_plugin();
                    }
                    if let Some(status) = &self.obs_status {
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new(self.i18n.t(status)).size(15.0));
                    }
                    if let Ok(bind_error) = self.obs_bind_error.lock() {
                        if let Some(error) = &*bind_error {
                            ui.add_space(6.0);
                            ui.colored_label(
                                theme::ERROR,
                                self.i18n
                                    .t("OBS socket 127.0.0.1:8766 unavailable (another Camera Link instance?): {}")
                                    .replacen("{}", error, 1),
                            );
                        }
                    }
                });
                return;
            }
            Section::Updates => {
                theme::card(ui, |ui| {
                    ui.label(
                        egui::RichText::new(self.i18n.t("Updates"))
                            .strong()
                            .size(20.0),
                    );
                    ui.add_space(6.0);
                    ui.label(format!(
                        "{}: {}",
                        self.i18n.t("Installed version"),
                        env!("CARGO_PKG_VERSION")
                    ));
                    ui.label(egui::RichText::new(self.i18n.t(
                        "Camera Link checks GitHub Releases in the background. Downloads are verified against SHA-256 before the installer can be opened."
                    )).color(theme::ON_SURFACE_VARIANT));
                    ui.add_space(12.0);
                    let update_info = self.update.clone();
                    match update_info.as_ref() {
                        Some(update) => {
                            ui.label(
                                egui::RichText::new(
                                    self.i18n.t("Version {} is available").replacen(
                                        "{}",
                                        &update.tag,
                                        1,
                                    ),
                                )
                                .strong()
                                .size(18.0),
                            );
                            if !update.notes.is_empty() {
                                ui.label(&update.notes);
                            }
                            if update.asset_url.is_some() && update.checksums_url.is_some() {
                                if self.update_download_rx.is_some() {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.label(self.i18n.t("Downloading and verifying..."));
                                    });
                                } else if let Some(path) = &self.verified_installer {
                                    ui.label(
                                        egui::RichText::new(
                                            self.i18n.t("Verified installer: {}").replacen(
                                                "{}",
                                                &path.display().to_string(),
                                                1,
                                            ),
                                        )
                                        .size(15.0),
                                    );
                                    if theme::filled_button(
                                        ui,
                                        self.i18n.t("Open verified installer"),
                                    )
                                    .clicked()
                                    {
                                        if let Err(error) = open_url(&path.to_string_lossy()) {
                                            self.error = Some(
                                                self.i18n
                                                    .t("Could not open installer: {}")
                                                    .replacen("{}", &error.to_string(), 1),
                                            );
                                        }
                                    }
                                } else if theme::filled_button(
                                    ui,
                                    self.i18n.t("Download & verify SHA-256"),
                                )
                                .clicked()
                                {
                                    self.download_update();
                                }
                            } else {
                                ui.label(
                                    self.i18n
                                        .t("This release has no installer for your platform."),
                                );
                            }
                            if ui.button(self.i18n.t("Release notes on GitHub")).clicked() {
                                let _ = open_url(&update.url);
                            }
                        }
                        None if self.update_rx.is_some() => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(self.i18n.t("Checking for updates..."));
                            });
                        }
                        None => {
                            if self.update_error.is_none() {
                                ui.label(self.i18n.t("No update available right now."));
                            }
                            if ui.button(self.i18n.t("Open latest release")).clicked() {
                                let _ = open_url(
                                    "https://github.com/frafol/camera-link/releases/latest",
                                );
                            }
                        }
                    }
                    if let Some(error) = &self.update_error {
                        ui.colored_label(theme::ERROR, self.i18n.t(error));
                    }
                });
                return;
            }
            Section::Preview if self.phase != Phase::Streaming => {
                theme::card(ui, |ui| {
                    ui.label(
                        egui::RichText::new(self.i18n.t("Preview"))
                            .strong()
                            .size(20.0),
                    );
                    ui.add_space(6.0);
                    ui.label(self.i18n.t("No live video yet. Connect your phone, open Camera -> LIVE -> USB (Camera Link), then start transmission."));
                    ui.add_space(8.0);
                    if theme::filled_button(ui, self.i18n.t("Go to devices")).clicked() {
                        self.section = Section::Devices;
                    }
                });
                return;
            }
            Section::Settings => {
                theme::card(ui, |ui| {
                    ui.label(
                        egui::RichText::new(self.i18n.t("Settings"))
                            .strong()
                            .size(20.0),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(self.i18n.t("Language")).size(16.5));
                        let current = i18n::LANGUAGES
                            .iter()
                            .find(|(code, _)| *code == self.i18n.code)
                            .map(|(_, name)| *name)
                            .unwrap_or("English");
                        egui::ComboBox::from_id_salt("language")
                            .selected_text(egui::RichText::new(current).size(16.5))
                            .width(220.0)
                            .show_ui(ui, |ui| {
                                for (code, name) in i18n::LANGUAGES {
                                    if ui
                                        .selectable_label(
                                            self.i18n.code == *code,
                                            egui::RichText::new(*name).size(16.5),
                                        )
                                        .clicked()
                                    {
                                        self.i18n.select(code);
                                    }
                                }
                            });
                        if self.i18n.downloading {
                            ui.spinner();
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(self.i18n.t(
                            "English is built in. Other languages are downloaded from the Camera Link repository and cached.",
                        ))
                        .color(theme::ON_SURFACE_VARIANT)
                        .size(15.0),
                    );
                });
                return;
            }
            _ => {}
        }
        // Hero: layered lens mark + orbiting/breathing rings + wordmark.
        let (hero, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 138.0),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(hero);
        painter.rect_filled(hero, 26.0, theme::SURFACE_CONTAINER);
        painter.rect_stroke(
            hero,
            26.0,
            egui::Stroke::new(1.0, theme::OUTLINE_VARIANT),
            egui::StrokeKind::Inside,
        );
        let active_anim =
            self.phase == Phase::Scanning || self.phase == Phase::Connecting || self.driver_waiting;
        let streaming = self.phase == Phase::Streaming;
        let center = egui::pos2(hero.left() + 76.0, hero.center().y);
        // Soft radial ambient glow behind the lens mark.
        let glow_color = if streaming {
            theme::SUCCESS
        } else {
            theme::PRIMARY
        };
        let glow_alpha = if active_anim {
            0.09 + 0.05 * (time * 3.0).sin()
        } else if streaming {
            0.12
        } else {
            0.05 + 0.02 * (time * 1.2).sin()
        };
        painter.circle_filled(center, 56.0, glow_color.gamma_multiply(glow_alpha));
        for (i, color) in [
            theme::PRIMARY,
            egui::Color32::from_rgb(0xD0, 0xBC, 0xFF),
            theme::SUCCESS,
        ]
        .iter()
        .enumerate()
        {
            let speed = if active_anim { 3.2 } else { 1.1 };
            let amp = if active_anim { 5.0 } else { 1.8 };
            let pulse = (time * speed + i as f32 * 0.85).sin() * 0.5 + 0.5;
            let base_alpha = if active_anim { 0.38 } else { 0.22 };
            painter.circle_stroke(
                center,
                22.0 + i as f32 * 13.0 + pulse * amp,
                egui::Stroke::new(
                    if active_anim { 2.8 } else { 2.0 },
                    color.gamma_multiply(base_alpha + pulse * 0.55),
                ),
            );
        }
        // Rotating orbital highlight when scanning, connecting, or installing driver.
        if active_anim {
            let angle = time * 3.8;
            let orbit_r = 35.0;
            let dot_pos = center + egui::vec2(angle.cos() * orbit_r, angle.sin() * orbit_r);
            painter.circle_filled(dot_pos, 4.0, theme::PRIMARY);
        }
        painter.circle_filled(
            center,
            13.5,
            if streaming {
                theme::SUCCESS
            } else {
                theme::PRIMARY
            },
        );
        painter.circle_filled(center, 6.0, theme::ON_PRIMARY);
        let narrow = hero.width() < 640.0;
        painter.text(
            egui::pos2(hero.left() + 150.0, hero.center().y - 20.0),
            egui::Align2::LEFT_CENTER,
            "Camera Link",
            egui::FontId::proportional(if narrow { 29.0 } else { 35.0 }),
            theme::ON_SURFACE,
        );
        painter.text(
            egui::pos2(hero.left() + 151.0, hero.center().y + 20.0),
            egui::Align2::LEFT_CENTER,
            self.i18n.t(if narrow {
                "USB live view"
            } else {
                "USB live view | plug & play | no tethering"
            }),
            egui::FontId::proportional(15.5),
            theme::ON_SURFACE_VARIANT,
        );
        ui.add_space(12.0);

        // Status banner with animated activity indicator when working.
        egui::Frame::new()
            .fill(theme::SURFACE_CONTAINER)
            .stroke(egui::Stroke::new(1.0, theme::OUTLINE_VARIANT))
            .corner_radius(egui::CornerRadius::same(14))
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let busy = self.phase == Phase::Scanning
                        || self.phase == Phase::Connecting
                        || self.driver_waiting;
                    let pulse = ctx.animate_value_with_time(
                        egui::Id::new("status-pulse"),
                        if streaming {
                            1.0
                        } else if busy {
                            0.75
                        } else {
                            0.35
                        },
                        0.35,
                    );
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                    let dot_color = if streaming {
                        theme::SUCCESS
                    } else if busy {
                        theme::WARNING
                    } else {
                        theme::OUTLINE
                    };
                    ui.painter()
                        .circle_filled(rect.center(), 4.5 + pulse * 1.8, dot_color);
                    ui.label(egui::RichText::new(self.i18n.t(&self.status)).size(15.5));
                });
                if self.phase == Phase::Scanning
                    || self.phase == Phase::Connecting
                    || self.driver_waiting
                {
                    ui.add_space(6.0);
                    let (bar_rect, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 4.0),
                        egui::Sense::hover(),
                    );
                    let bp = ui.painter();
                    bp.rect_filled(bar_rect, 2.0, theme::SURFACE_CONTAINER_HIGH);
                    let seg_w = (bar_rect.width() * 0.28).max(40.0);
                    let t = (time * 0.9) % 1.0;
                    let x0 = bar_rect.left() - seg_w + t * (bar_rect.width() + seg_w);
                    let active_rect = egui::Rect::from_min_max(
                        egui::pos2(x0.max(bar_rect.left()), bar_rect.top()),
                        egui::pos2((x0 + seg_w).min(bar_rect.right()), bar_rect.bottom()),
                    );
                    if active_rect.width() > 0.0 {
                        bp.rect_filled(active_rect, 2.0, theme::PRIMARY);
                    }
                }
            });
        if let Some(error) = &self.error {
            ui.add_space(8.0);
            egui::Frame::new()
                .fill(theme::ERROR_CONTAINER)
                .stroke(egui::Stroke::new(1.0, theme::ERROR.gamma_multiply(0.45)))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new("!")
                                .color(theme::ERROR)
                                .strong()
                                .size(18.0),
                        );
                        ui.colored_label(theme::ERROR, self.i18n.t(error));
                    });
                });
        }
        ui.add_space(10.0);

        if self.phase == Phase::Streaming && self.section == Section::Preview {
            if let Some(texture) = &self.texture {
                let available = ui.available_size();
                let max_height = (available.y - 110.0).max(120.0);
                egui::Frame::new()
                    .fill(egui::Color32::BLACK)
                    .corner_radius(egui::CornerRadius::same(18))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(available.x - 16.0, max_height),
                            egui::Layout::top_down(egui::Align::Center),
                            |ui| draw_video(ui, texture),
                        );
                    });
            } else {
                theme::card(ui, |ui| {
                    ui.label(self.i18n.t("Connected - waiting for the first frame. On the phone, open LIVE and start USB transmission."));
                    let kb = aoa::RX_BYTES.load(std::sync::atomic::Ordering::Relaxed) / 1024;
                    let config = if self.frame_size.0 > 0 { "OK" } else { "-" };
                    ui.label(
                        self.i18n
                            .t("USB data {} KB | video config: {} | frames received {} | decode errors {}")
                            .replacen("{}", &kb.to_string(), 1)
                            .replacen("{}", config, 1)
                            .replacen("{}", &self.frames_received.to_string(), 1)
                            .replacen("{}", &self.decode_errors.to_string(), 1),
                    );
                });
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    self.i18n
                        .t("{} | {} | {}x{} | target {} FPS | decoded {:.0} FPS | {} frames")
                        .replacen("{}", &self.device_name, 1)
                        .replacen(
                            "{}",
                            self.i18n
                                .t(self.transport.map(TransportKind::label).unwrap_or("USB")),
                            1,
                        )
                        .replacen("{}", &self.frame_size.0.to_string(), 1)
                        .replacen("{}", &self.frame_size.1.to_string(), 1)
                        .replacen("{}", &self.stream_fps.to_string(), 1)
                        .replacen("{:.0}", &format!("{:.0}", self.measured_fps), 1)
                        .replacen("{}", &self.frames_decoded.to_string(), 1),
                );
                if ui.button(self.i18n.t("Fullscreen")).clicked() {
                    self.preview_fullscreen = true;
                }
                if ui.button(self.i18n.t("Open video window")).clicked() {
                    self.video_window_open = true;
                }
                if ui.button(self.i18n.t("Disconnect")).clicked() {
                    self.disconnect();
                }
            });
            return;
        }
        if self.phase == Phase::Streaming {
            theme::card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let (dot, _) =
                        ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        dot.center(),
                        6.0,
                        egui::Color32::from_rgb(0x80, 0xE6, 0xA2),
                    );
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(self.i18n.t("{} is connected").replacen(
                                "{}",
                                &self.device_name,
                                1,
                            ))
                            .strong(),
                        );
                        ui.label(
                            egui::RichText::new(
                                self.i18n
                                    .t("{} | {}x{} | {:.0} FPS")
                                    .replacen(
                                        "{}",
                                        self.i18n.t(self
                                            .transport
                                            .map(TransportKind::label)
                                            .unwrap_or("USB")),
                                        1,
                                    )
                                    .replacen("{}", &self.frame_size.0.to_string(), 1)
                                    .replacen("{}", &self.frame_size.1.to_string(), 1)
                                    .replacen("{:.0}", &format!("{:.0}", self.measured_fps), 1),
                            )
                            .color(theme::ON_SURFACE_VARIANT),
                        );
                    });
                    if theme::filled_button(ui, self.i18n.t("Open preview")).clicked() {
                        self.section = Section::Preview;
                    }
                    if ui.button(self.i18n.t("Disconnect")).clicked() {
                        self.disconnect();
                    }
                });
            });
            if self.section == Section::Devices {
                ui.add_space(12.0);
                ui.label(
                    egui::RichText::new(self.i18n.t("Your camera is ready."))
                        .strong()
                        .size(20.0),
                );
                ui.label(
                    self.i18n
                        .t("The live view is available in Preview or as a source in OBS."),
                );
            }
            return;
        }

        let compact = ui.available_width() < 760.0;
        let steps = [
            ("1", "Connect the cable",
             "Plug the phone into this computer. USB debugging stays off; the phone will ask to allow the Camera Link accessory."),
            ("2", "Start LIVE on the phone",
             "Open Camera, choose LIVE, then USB (Camera Link). Follow the tutorial on the phone."),
            ("3", "Watch here or in OBS",
             "Add the Camera Link source in OBS, or keep this window open for the preview."),
        ];
        if compact {
            for (number, title, body) in steps {
                theme::card(ui, |ui| {
                    ui.horizontal(|ui| {
                        theme::step_badge(ui, number);
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new(self.i18n.t(title))
                                    .strong()
                                    .size(16.5)
                                    .color(theme::ON_SURFACE),
                            );
                            ui.label(
                                egui::RichText::new(self.i18n.t(body))
                                    .color(theme::ON_SURFACE_VARIANT)
                                    .size(14.5),
                            );
                        });
                    });
                });
            }
        } else {
            ui.columns(3, |columns| {
                for (column, (number, title, body)) in columns.iter_mut().zip(steps) {
                    theme::card(column, |ui| {
                        theme::step_badge(ui, number);
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(self.i18n.t(title))
                                .strong()
                                .size(16.5)
                                .color(theme::ON_SURFACE),
                        );
                        ui.label(
                            egui::RichText::new(self.i18n.t(body))
                                .color(theme::ON_SURFACE_VARIANT)
                                .size(14.5),
                        );
                    });
                }
            });
        }
        ui.add_space(12.0);

        ui.horizontal_wrapped(|ui| {
            let scan_label = if self.phase == Phase::Scanning {
                "Scanning..."
            } else {
                "Scan for phone"
            };
            if ui
                .add_enabled(
                    self.phase != Phase::Scanning
                        && self.phase != Phase::Connecting
                        && self.phase != Phase::Streaming
                        && !self.driver_waiting,
                    egui::Button::new(
                        egui::RichText::new(self.i18n.t(scan_label))
                            .strong()
                            .color(theme::ON_PRIMARY),
                    )
                    .fill(theme::PRIMARY)
                    .stroke(egui::Stroke::NONE)
                    .corner_radius(egui::CornerRadius::same(20))
                    .min_size(egui::vec2(168.0, 44.0)),
                )
                .clicked()
            {
                self.scan();
            }
            if ui
                .add_enabled(
                    self.phase != Phase::Connecting
                        && self.phase != Phase::Streaming
                        && !self.driver_waiting
                        && self.adb_rx.is_none(),
                    egui::Button::new(
                        egui::RichText::new(self.i18n.t("Use ADB fallback instead"))
                            .color(theme::ON_SURFACE)
                            .size(15.5),
                    )
                    .fill(theme::SURFACE_CONTAINER_HIGH)
                    .stroke(egui::Stroke::new(1.0, theme::OUTLINE_VARIANT))
                    .corner_radius(egui::CornerRadius::same(20))
                    .min_size(egui::vec2(0.0, 44.0)),
                )
                .clicked()
            {
                let (tx, rx) = std::sync::mpsc::channel();
                self.adb_rx = Some(rx);
                let i18n = self.i18n.snapshot();
                self.status = self.i18n.t("Checking Android platform-tools...").into();
                self.error = None;
                std::thread::spawn(move || {
                    let result = if adb::adb_available() {
                        Ok(adb::adb_program().into())
                    } else {
                        download_platform_tools(&i18n)
                    };
                    let _ = tx.send(result);
                });
            }
        });
        ui.add_space(10.0);

        if self.candidates.is_empty() && self.phase != Phase::Scanning {
            theme::card(ui, |ui| {
                ui.horizontal(|ui| {
                    theme::badge(
                        ui,
                        self.i18n.t("USB"),
                        theme::PRIMARY_CONTAINER,
                        theme::PRIMARY,
                    );
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(self.i18n.t("No phone detected yet")).strong(),
                        );
                        ui.label(
                            egui::RichText::new(
                                self.i18n
                                    .t("Unlock the phone, use a USB data cable, then scan again."),
                            )
                            .color(theme::ON_SURFACE_VARIANT),
                        );
                    });
                });
            });
        }
        let candidates = self.candidates.clone();
        for candidate in candidates {
            theme::card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    theme::badge(
                        ui,
                        self.i18n.t("USB"),
                        theme::PRIMARY_CONTAINER,
                        theme::PRIMARY,
                    );
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(&candidate.name).strong().size(16.5));
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{:04x}:{:04x}",
                                    candidate.vid, candidate.pid
                                ))
                                .color(theme::ON_SURFACE_VARIANT)
                                .small(),
                            );
                            if candidate.already_accessory {
                                theme::badge(
                                    ui,
                                    self.i18n.t("Accessory mode"),
                                    theme::SUCCESS_CONTAINER,
                                    theme::SUCCESS,
                                );
                            } else if candidate.needs_driver_setup && cfg!(target_os = "windows") {
                                theme::badge(
                                    ui,
                                    self.i18n.t("Auto-driver on connect"),
                                    theme::SURFACE_CONTAINER_HIGH,
                                    theme::WARNING,
                                );
                            } else {
                                theme::badge(
                                    ui,
                                    self.i18n.t("Ready"),
                                    theme::SUCCESS_CONTAINER,
                                    theme::SUCCESS,
                                );
                            }
                        });
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let connect_label = if self.driver_waiting {
                            "Installing driver..."
                        } else {
                            "Connect"
                        };
                        if ui
                            .add_enabled(
                                self.phase != Phase::Connecting
                                    && self.phase != Phase::Streaming
                                    && !self.driver_waiting,
                                egui::Button::new(
                                    egui::RichText::new(self.i18n.t(connect_label))
                                        .strong()
                                        .color(theme::ON_PRIMARY),
                                )
                                .fill(theme::PRIMARY)
                                .stroke(egui::Stroke::NONE)
                                .corner_radius(egui::CornerRadius::same(20))
                                .min_size(egui::vec2(120.0, 40.0)),
                            )
                            .clicked()
                        {
                            if candidate.needs_driver_setup && cfg!(target_os = "windows") {
                                self.install_windows_driver_and_connect(candidate.clone());
                            } else {
                                self.connect_aoa(candidate.clone());
                            }
                        }
                    });
                });
            });
            ui.add_space(6.0);
        }
        ui.add_space(12.0);
        ui.label(
            egui::RichText::new(
                self.i18n
                    .t("Camera Link {} | updates are verified with SHA-256")
                    .replacen("{}", env!("CARGO_PKG_VERSION"), 1),
            )
            .color(theme::ON_SURFACE_VARIANT)
            .small(),
        );
    }
}

fn open_url(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        c
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let mut command = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    command.spawn().map(|_| ())
}

/// One OBS plugin client with its own bounded queue.
struct ObsClient {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    /// True after a queue overflow: drop deltas until the next keyframe
    /// instead of expelling the client for a momentary stall.
    awaiting_keyframe: bool,
}

/// Shared OBS republisher state: clients plus the last Config, so a source
/// added mid-stream can start decoding immediately.
#[derive(Default)]
struct ObsRepublisher {
    clients: Vec<ObsClient>,
    last_config: Option<Vec<u8>>,
}

impl ObsRepublisher {
    fn publish(&mut self, message: &[u8], is_config: bool, is_key: bool) {
        self.clients.retain_mut(|client| {
            if client.awaiting_keyframe && !is_config && !is_key {
                return true; // drop delta, keep client
            }
            match client.tx.try_send(message.to_vec()) {
                Ok(()) => {
                    if is_key || is_config {
                        client.awaiting_keyframe = false;
                    }
                    true
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    client.awaiting_keyframe = true;
                    true
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
            }
        });
    }
}

/// Local socket the OBS plugin connects to (127.0.0.1:8766). The desktop app
/// owns USB; OBS only receives the republished packet stream. New clients
/// immediately get the cached Config and trigger a keyframe request.
type ObsRepublisherHandles = (
    std::sync::Arc<std::sync::Mutex<ObsRepublisher>>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<std::sync::Mutex<Option<String>>>,
);

fn spawn_obs_republisher() -> ObsRepublisherHandles {
    let republisher = std::sync::Arc::new(std::sync::Mutex::new(ObsRepublisher::default()));
    let keyframe_requested = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let bind_error = std::sync::Arc::new(std::sync::Mutex::new(None));
    let shared = republisher.clone();
    let flag = keyframe_requested.clone();
    let error_slot = bind_error.clone();
    std::thread::spawn(move || {
        let listener = match std::net::TcpListener::bind(("127.0.0.1", 8766)) {
            Ok(listener) => listener,
            Err(error) => {
                if let Ok(mut slot) = error_slot.lock() {
                    *slot = Some(error.to_string());
                }
                return;
            }
        };
        for stream in listener.incoming().flatten() {
            let _ = stream.set_nodelay(true);
            let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
            if let Ok(mut state) = shared.lock() {
                if let Some(config) = &state.last_config {
                    let _ = tx.try_send(config.clone());
                }
                state.clients.push(ObsClient {
                    tx,
                    awaiting_keyframe: true,
                });
            }
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            std::thread::spawn(move || {
                use std::io::Write;
                let mut stream = stream;
                while let Ok(message) = rx.recv() {
                    if stream.write_all(&message).is_err() {
                        break;
                    }
                }
            });
        }
    });
    (republisher, keyframe_requested, bind_error)
}

/// Official Red Hat / Daynix UsbDk 1.0.22 x64 MSI installer. UsbDk is a signed
/// Windows USB filter driver that lets libusb talk to Android phones (both in
/// normal mode and after AOA re-enumeration) silently without replacing MTP or
/// ADB drivers. SHA-256 pinned from the official GitHub release asset.
const USBDK_MSI_URL: &str =
    "https://github.com/daynix/UsbDk/releases/download/v1.00-22/UsbDk_1.0.22_x64.msi";
const USBDK_MSI_SHA256: &str = "91f6f695e1e13c656024e6d3b55620bf08d8835ef05ee0496935ba6bb62466a5";

fn usbdk_verified(bytes: &[u8]) -> bool {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes)) == USBDK_MSI_SHA256
}

fn download_and_install_usbdk(i18n: &i18n::I18n) -> Result<(), String> {
    let path = std::env::temp_dir().join("UsbDk_1.0.22_x64.msi");
    let cached_ok = std::fs::read(&path)
        .map(|b| usbdk_verified(&b))
        .unwrap_or(false);
    if !cached_ok {
        let mut bytes = Vec::new();
        ureq::get(USBDK_MSI_URL)
            .set("User-Agent", "Camera-Link-DriverSetup")
            .timeout(Duration::from_secs(60))
            .call()
            .map_err(|error| {
                i18n.t("UsbDk driver download failed: {}")
                    .replacen("{}", &error.to_string(), 1)
            })?
            .into_reader()
            .take(64 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.is_empty() || bytes.len() > 64 * 1024 * 1024 {
            return Err(i18n.t("UsbDk installer size is invalid").into());
        }
        if !usbdk_verified(&bytes) {
            return Err(i18n
                .t("UsbDk SHA-256 mismatch against the pinned digest; discarded")
                .into());
        }
        let temporary = path.with_extension("msi.download");
        std::fs::write(&temporary, &bytes).map_err(|error| error.to_string())?;
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&temporary, &path).map_err(|error| error.to_string())?;
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let path_escaped = path.display().to_string().replace('\'', "''");
        let script = format!(
            "Start-Process -FilePath 'msiexec.exe' -ArgumentList '/i','\"{path_escaped}\"','/qn','/norestart' -Verb RunAs -Wait -PassThru | ForEach-Object {{ exit $_.ExitCode }}"
        );
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output()
            .map_err(|e| {
                i18n.t("Could not start silent driver installer: {}")
                    .replacen("{}", &e.to_string(), 1)
            })?;
        let code = output.status.code().unwrap_or(-1);
        if code == 0 {
            Ok(())
        } else if code == 3010 || code == 1641 {
            // ERROR_SUCCESS_REBOOT_REQUIRED (3010) / ERROR_SUCCESS_REBOOT_INITIATED (1641)
            Err(i18n.t("UsbDk driver installed successfully. Restart your computer once to complete setup, then connect your phone (or use ADB fallback in the meantime).").into())
        } else {
            Err(i18n.t("Administrator prompt was cancelled or UsbDk installation failed. Click Connect to retry.").into())
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(i18n.t("Driver setup is only needed on Windows.").into())
    }
}

impl App {
    fn install_windows_driver_and_connect(&mut self, candidate: UsbCandidate) {
        #[cfg(target_os = "windows")]
        {
            self.pending_connect = Some(candidate);
            self.driver_waiting = true;
            self.driver_waiting_since = Some(Instant::now());
            self.error = None;
            self.status = self
                .i18n
                .t("Downloading & installing USB driver (UsbDk) silently... Approve the Windows prompt if asked.")
                .into();
            let (tx, rx) = std::sync::mpsc::channel();
            self.driver_rx = Some(rx);
            let i18n = self.i18n.snapshot();
            std::thread::spawn(move || {
                let _ = tx.send(download_and_install_usbdk(&i18n));
            });
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.connect_aoa(candidate);
        }
    }

    fn download_obs_plugin(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.obs_rx = Some(rx);
        self.obs_status = None;
        let i18n = self.i18n.snapshot();
        std::thread::spawn(move || {
            let _ = tx.send(download_and_install_obs_plugin(&i18n));
        });
    }

    fn poll_obs_plugin(&mut self) {
        if let Some(rx) = &self.obs_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.obs_rx = None;
                    self.obs_status = Some(match result {
                        Ok(message) => message,
                        Err(e) => self
                            .i18n
                            .t("OBS plugin install failed: {}")
                            .replacen("{}", &e, 1),
                    });
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.obs_rx = None;
                    self.obs_status = Some(
                        self.i18n
                            .t("OBS plugin install stopped unexpectedly.")
                            .into(),
                    );
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }
}

fn obs_plugin_asset() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "camera-link-obs-windows-x64.dll"
    }
    #[cfg(target_os = "macos")]
    {
        "camera-link-obs-macos-arm64.dylib"
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        "camera-link-obs-linux-x64.so"
    }
}

fn obs_plugin_dir() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "windows")]
    {
        // OBS on Windows loads third-party plugins from ProgramData, not
        // the per-user AppData folder.
        std::env::var_os("ProgramData").map(|appdata| {
            std::path::PathBuf::from(appdata)
                .join("obs-studio")
                .join("plugins")
                .join("camera-link")
                .join("bin")
                .join("64bit")
        })
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|home| {
            std::path::PathBuf::from(home).join(
                "Library/Application Support/obs-studio/plugins/camera-link.plugin/Contents/MacOS",
            )
        })
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::env::var_os("HOME").map(|home| {
            std::path::PathBuf::from(home).join(".config/obs-studio/plugins/camera-link/bin/64bit")
        })
    }
}

fn download_and_install_obs_plugin(i18n: &i18n::I18n) -> Result<String, String> {
    let asset = obs_plugin_asset();
    let release: serde_json::Value =
        ureq::get("https://api.github.com/repos/frafol/camera-link/releases/latest")
            .set("User-Agent", "camera-link")
            .timeout(std::time::Duration::from_secs(20))
            .call()
            .map_err(|e| e.to_string())?
            .into_json()
            .map_err(|e| e.to_string())?;
    let assets = release["assets"]
        .as_array()
        .ok_or_else(|| i18n.t("No release assets").to_string())?;
    let find = |name: &str| {
        assets
            .iter()
            .find(|a| a["name"].as_str() == Some(name))
            .and_then(|a| a["browser_download_url"].as_str())
            .map(str::to_string)
    };
    let plugin_url = find(asset).ok_or_else(|| {
        i18n.t("{} is not in the latest release yet; update Camera Link first")
            .replacen("{}", asset, 1)
    })?;
    let sums_url = find("SHA256SUMS.txt")
        .ok_or_else(|| i18n.t("SHA256SUMS.txt missing from release").to_string())?;
    let sums = ureq::get(&sums_url)
        .timeout(std::time::Duration::from_secs(20))
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())?;
    let expected = sums
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let name = parts.next()?.trim_start_matches('*');
            (name == asset).then(|| hash.to_lowercase())
        })
        .ok_or_else(|| {
            i18n.t("Plugin checksum not listed in SHA256SUMS.txt")
                .to_string()
        })?;
    let mut bytes = Vec::new();
    ureq::get(&plugin_url)
        .timeout(std::time::Duration::from_secs(60))
        .call()
        .map_err(|e| e.to_string())?
        .into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    use sha2::Digest;
    let actual = format!("{:x}", sha2::Sha256::digest(&bytes));
    if actual != expected {
        return Err(i18n
            .t("SHA-256 mismatch: downloaded plugin discarded")
            .into());
    }
    let dir = obs_plugin_dir()
        .ok_or_else(|| i18n.t("Could not locate the OBS plugin folder").to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(target_os = "windows")]
    let target = dir.join("camera-link.dll");
    #[cfg(not(target_os = "windows"))]
    let target = dir.join(asset);
    std::fs::write(&target, &bytes).map_err(|e| e.to_string())?;
    Ok(i18n
        .t("OBS plugin installed and SHA-256 verified: {}. Restart OBS, then add Sources -> + -> Camera Link.")
        .replacen("{}", &target.display().to_string(), 1))
}

fn download_platform_tools(i18n: &i18n::I18n) -> Result<std::path::PathBuf, String> {
    let (url, exe) = if cfg!(target_os = "windows") {
        (
            "https://dl.google.com/android/repository/platform-tools-latest-windows.zip",
            "adb.exe",
        )
    } else if cfg!(target_os = "macos") {
        (
            "https://dl.google.com/android/repository/platform-tools-latest-darwin.zip",
            "adb",
        )
    } else {
        (
            "https://dl.google.com/android/repository/platform-tools-latest-linux.zip",
            "adb",
        )
    };
    let dir = std::env::temp_dir().join("camera-link-platform-tools");
    let adb = dir.join("platform-tools").join(exe);
    if adb.exists() {
        return Ok(adb);
    }
    let mut bytes = Vec::new();
    ureq::get(url)
        .timeout(std::time::Duration::from_secs(120))
        .call()
        .map_err(|e| {
            i18n.t("Platform-tools download failed: {}")
                .replacen("{}", &e.to_string(), 1)
        })?
        .into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| {
        i18n.t("Platform-tools archive invalid: {}")
            .replacen("{}", &e.to_string(), 1)
    })?;
    archive.extract(&dir).map_err(|e| {
        i18n.t("Platform-tools extract failed: {}")
            .replacen("{}", &e.to_string(), 1)
    })?;
    if adb.exists() {
        Ok(adb)
    } else {
        Err(i18n.t("ADB not found after platform-tools download").into())
    }
}

impl App {
    fn poll_driver_result(&mut self) {
        if !self.driver_waiting {
            return;
        }
        if let Some(rx) = &self.driver_rx {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    self.driver_waiting = false;
                    self.driver_waiting_since = None;
                    self.driver_rx = None;
                    self.error = None;
                    for c in &mut self.candidates {
                        c.needs_driver_setup = false;
                    }
                    if let Some(mut candidate) = self.pending_connect.take() {
                        candidate.needs_driver_setup = false;
                        self.status = self
                            .i18n
                            .t("USB driver ready. Connecting to {}...")
                            .replacen("{}", &candidate.name, 1);
                        self.connect_aoa(candidate);
                    } else {
                        self.status = self
                            .i18n
                            .t("USB driver ready. Click Connect to start.")
                            .into();
                        self.scan();
                    }
                    return;
                }
                Ok(Err(error)) => {
                    self.driver_waiting = false;
                    self.driver_waiting_since = None;
                    self.driver_rx = None;
                    self.pending_connect = None;
                    self.error = Some(error);
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.driver_waiting = false;
                    self.driver_waiting_since = None;
                    self.driver_rx = None;
                    self.pending_connect = None;
                    self.error = Some(self.i18n.t("Driver setup stopped unexpectedly.").into());
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if self
            .driver_waiting_since
            .is_some_and(|since| since.elapsed() > Duration::from_secs(300))
        {
            self.driver_waiting = false;
            self.driver_waiting_since = None;
            self.driver_rx = None;
            self.pending_connect = None;
            self.error = Some(
                self.i18n
                    .t("Driver setup timed out after 5 minutes. Click Connect to retry.")
                    .into(),
            );
        }
    }

    fn poll_adb_download(&mut self) {
        if let Some(rx) = &self.adb_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.adb_rx = None;
                    match result {
                        Ok(adb_path) => {
                            std::env::set_var("CAMERA_LINK_ADB", &adb_path);
                            self.status = self
                                .i18n
                                .t("Platform-tools ready. Connecting through ADB... (USB debugging must be on, accept the prompt on the phone)")
                                .into();
                            self.connect_adb();
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.adb_rx = None;
                    self.error = Some(
                        self.i18n
                            .t("ADB platform-tools setup stopped unexpectedly.")
                            .into(),
                    );
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }
}

/// Draws the video texture filling the available space, preserving aspect.
fn draw_video(ui: &mut egui::Ui, texture: &egui::TextureHandle) {
    // Exact-aspect letterbox: centered_and_justified stretched the image to
    // the layout rect, so a rotated (landscape) stream stayed squeezed into
    // the portrait bounds. Paint into a centered rect with the texture's
    // own aspect ratio instead; it follows rotation as soon as the decoded
    // frame dimensions change.
    let available = ui.available_size();
    let size = texture.size_vec2();
    if size.x <= 0.0 || size.y <= 0.0 || available.x <= 0.0 || available.y <= 0.0 {
        return;
    }
    let scale = (available.x / size.x).min(available.y / size.y);
    let draw_size = size * scale;
    let (rect, _) = ui.allocate_exact_size(available, egui::Sense::hover());
    let image_rect = egui::Rect::from_center_size(rect.center(), draw_size);
    ui.painter().image(
        texture.id(),
        image_rect,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );
}
