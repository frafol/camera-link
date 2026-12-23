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
    // Elevated helper mode: install the WinUSB driver for one device, then exit.
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == "--install-driver" {
        std::process::exit(install_driver(&args[2], &args[3]));
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Camera Link")
            .with_inner_size([1120.0, 780.0])
            .with_min_inner_size([640.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Camera Link",
        options,
        Box::new(|cc| {
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    )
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
    texture: Option<egui::TextureHandle>,
    frame_size: (u32, u32),
    stream_fps: u8,
    frames_decoded: u64,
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
    scan_rx: Option<std::sync::mpsc::Receiver<Result<Vec<UsbCandidate>, String>>>,
    connect_rx: Option<std::sync::mpsc::Receiver<Result<LinkSession, String>>>,
    preview_fullscreen: bool,
    video_window_open: bool,
}

impl App {
    fn new() -> Self {
        let (obs_republisher, obs_keyframe_requested, obs_bind_error) = spawn_obs_republisher();
        Self {
            section: Section::Devices,
            phase: Phase::Idle,
            candidates: Vec::new(),
            session: None,
            transport: None,
            device_name: String::new(),
            status: "Connect your phone with a USB cable, then scan.".into(),
            error: None,
            decoder: None,
            sps_pps: Vec::new(),
            texture: None,
            frame_size: (0, 0),
            stream_fps: 0,
            frames_decoded: 0,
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
            i18n: i18n::I18n::new(),
            obs_status: None,
            obs_rx: None,
            adb_rx: None,
            driver_waiting: false,
            driver_waiting_since: None,
            driver_rx: None,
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
        self.status = "Scanning USB devices…".into();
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
        self.status = format!("Connecting to {} over USB…", candidate.name);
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
        self.status = "Connecting through ADB fallback…".into();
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
                        "No phone found. Check that the cable supports data and unlock the phone."
                            .into()
                    } else {
                        format!(
                            "Found {} USB device(s). Select your phone to connect.",
                            self.candidates.len()
                        )
                    };
                }
                Ok(Err(error)) => {
                    self.scan_rx = None;
                    self.phase = Phase::Idle;
                    self.error = Some(format!("USB scan failed: {error}"));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.scan_rx = None;
                    self.phase = Phase::Idle;
                    self.error = Some("USB scan stopped unexpectedly.".into());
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
                    self.status =
                        "Connection failed. Check the phone prompt and USB cable, then retry."
                            .into();
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.connect_rx = None;
                    self.phase = Phase::Idle;
                    self.error = Some("Connection attempt stopped unexpectedly.".into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn disconnect(&mut self) {
        self.reset_session("Disconnected.".into(), None);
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
                    self.status =
                        "Connected. Start LIVE on the phone if the picture is black.".into();
                    if let Some(session) = &self.session {
                        let _ = session.control.send(Packet::RequestKeyframe);
                    }
                }
                LinkEvent::Packet(packet) => {
                    self.on_packet(ctx, packet, Some(index) == last_packet)
                }
                LinkEvent::Disconnected(reason) => {
                    self.reset_session(reason, None);
                    return;
                }
                LinkEvent::Error(error) => {
                    self.reset_session(
                        "Connection failed. Check the phone prompt and USB cable, then retry."
                            .into(),
                        Some(error),
                    );
                    return;
                }
            }
        }
        if channel_closed && self.session.is_some() {
            self.reset_session("Connection closed.".into(), None);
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
            }
            Packet::Frame { key, data, .. } => {
                let Some(decoder) = &mut self.decoder else {
                    return;
                };
                let mut annexb = Vec::with_capacity(self.sps_pps.len() + data.len());
                if key {
                    annexb.extend_from_slice(&self.sps_pps);
                }
                annexb.extend_from_slice(&data);
                if let Ok(Some(yuv)) = decoder.decode(&annexb) {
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
                    let mut rgb = vec![0u8; out_w * out_h * 3];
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
                    let image = egui::ColorImage::from_rgb([out_w, out_h], &rgb);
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
                    self.update_error = Some(format!("Could not check for updates: {error}"));
                    self.update_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.update_rx = None;
                    self.update_error = Some("Update check stopped unexpectedly.".into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.update_download_rx {
            match rx.try_recv() {
                Ok(Ok(path)) => {
                    self.status =
                        format!("Update downloaded and SHA-256 verified: {}", path.display());
                    self.verified_installer = Some(path);
                    self.update_download_rx = None;
                }
                Ok(Err(error)) => {
                    self.update_error = Some(error);
                    self.update_download_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.update_download_rx = None;
                    self.update_error = Some("Update download stopped unexpectedly.".into());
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
        self.status = "Downloading update and verifying its SHA-256…".into();
        std::thread::spawn(move || {
            let _ = tx.send(update::download_and_verify(&update));
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // eframe reapplies the OS theme; pin ours every frame.
        ctx.set_theme(egui::Theme::Dark);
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
        {
            ctx.request_repaint(); // preview must not be capped at ~12 fps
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
            let mut open = true;
            ctx.show_viewport_immediate(
                egui::ViewportId::from_hash_of("camera-link-video"),
                egui::ViewportBuilder::default()
                    .with_title("Camera Link — video")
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
                                    ui.label("Waiting for video…");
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
        // Top navigation, Epic-launcher inspired: dark bar, pill tabs.
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new("CAMERA LINK")
                    .strong()
                    .size(17.0)
                    .color(theme::ON_SURFACE),
            );
            ui.add_space(18.0);
            for (section, label) in [
                (Section::Devices, "Devices"),
                (Section::Preview, "Preview"),
                (Section::Obs, "OBS"),
                (Section::Updates, "Updates"),
                (Section::Settings, "Settings"),
            ] {
                let active = self.section == section;
                let button = egui::Button::new(
                    egui::RichText::new(self.i18n.t(label))
                        .size(16.5)
                        .color(if active {
                            theme::ON_SURFACE
                        } else {
                            theme::ON_SURFACE_VARIANT
                        })
                        .strong(),
                )
                .fill(if active {
                    egui::Color32::from_rgb(0x2A, 0x2A, 0x33)
                } else {
                    egui::Color32::TRANSPARENT
                })
                .corner_radius(egui::CornerRadius::same(10));
                if ui.add(button).clicked() {
                    self.section = section;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (dot, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                ui.painter().circle_filled(
                    dot.center(),
                    5.0,
                    if self.phase == Phase::Streaming {
                        egui::Color32::from_rgb(0x2E, 0xCC, 0x71)
                    } else {
                        theme::OUTLINE
                    },
                );
                ui.label(
                    egui::RichText::new(self.i18n.t(if self.phase == Phase::Streaming {
                        "Live"
                    } else {
                        "Not connected"
                    }))
                    .color(theme::ON_SURFACE_VARIANT)
                    .size(15.0),
                );
            });
        });
        ui.add_space(10.0);
        match self.section {
            Section::Obs => {
                theme::card(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Camera Link in OBS")
                            .strong()
                            .size(18.0),
                    );
                    ui.add_space(6.0);
                    ui.label("1. Download and install the plugin with the button below.");
                    ui.label("2. Keep Camera Link open and connected to the phone.");
                    ui.label("3. In OBS: Sources → + → Camera Link.");
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "The desktop app owns the USB connection and passes frames to the plugin over a local socket: app and OBS never fight over the phone.",
                        )
                        .color(theme::ON_SURFACE_VARIANT),
                    );
                    ui.add_space(10.0);
                    if self.obs_rx.is_some() {
                        ui.spinner();
                        ui.label("Downloading OBS plugin…");
                    } else if theme::filled_button(ui, self.i18n.t("Download & install OBS plugin"))
                        .clicked()
                    {
                        self.download_obs_plugin();
                    }
                    if let Some(status) = &self.obs_status {
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new(status).size(15.0));
                    }
                    if let Ok(bind_error) = self.obs_bind_error.lock() {
                        if let Some(error) = &*bind_error {
                            ui.add_space(6.0);
                            ui.colored_label(
                                theme::ERROR,
                                format!("OBS socket 127.0.0.1:8766 unavailable (another Camera Link instance?): {error}"),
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
                    ui.label(egui::RichText::new(
                        "Camera Link checks GitHub Releases in the background. Downloads are verified against SHA-256 before the installer can be opened."
                    ).color(theme::ON_SURFACE_VARIANT));
                    ui.add_space(12.0);
                    let update_info = self.update.clone();
                    match update_info.as_ref() {
                        Some(update) => {
                            ui.label(
                                egui::RichText::new(format!("Version {} is available", update.tag))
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
                                        ui.label("Downloading and verifying…");
                                    });
                                } else if let Some(path) = &self.verified_installer {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Verified installer: {}",
                                            path.display()
                                        ))
                                        .size(15.0),
                                    );
                                    if theme::filled_button(ui, "Open verified installer").clicked()
                                    {
                                        if let Err(error) = open_url(&path.to_string_lossy()) {
                                            self.error =
                                                Some(format!("Could not open installer: {error}"));
                                        }
                                    }
                                } else if theme::filled_button(ui, "Download & verify SHA-256")
                                    .clicked()
                                {
                                    self.download_update();
                                }
                            } else {
                                ui.label("This release has no installer for your platform.");
                            }
                            if ui.button("Release notes on GitHub").clicked() {
                                let _ = open_url(&update.url);
                            }
                        }
                        None if self.update_rx.is_some() => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Checking for updates…");
                            });
                        }
                        None => {
                            if self.update_error.is_none() {
                                ui.label("No update available right now.");
                            }
                            if ui.button("Open latest release").clicked() {
                                let _ = open_url(
                                    "https://github.com/frafol/camera-link/releases/latest",
                                );
                            }
                        }
                    }
                    if let Some(error) = &self.update_error {
                        ui.colored_label(theme::ERROR, error);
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
                    ui.label("No live video yet. Connect your phone, open Camera → LIVE → USB (Camera Link), then start transmission.");
                    ui.add_space(8.0);
                    if theme::filled_button(ui, "Go to devices").clicked() {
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
                        ui.label(egui::RichText::new("Language").size(16.5));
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
                        egui::RichText::new(
                            "English is built in. Other languages are downloaded from the Camera Link repository and cached.",
                        )
                        .color(theme::ON_SURFACE_VARIANT)
                        .size(15.0),
                    );
                });
                return;
            }
            _ => {}
        }
        // Hero: tonal gradient circles + wordmark, animated while scanning.
        let (hero, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 132.0),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(hero);
        painter.rect_filled(hero, 28.0, theme::SURFACE_CONTAINER);
        let time = ctx.input(|i| i.time) as f32;
        let scanning = self.phase == Phase::Scanning || self.phase == Phase::Connecting;
        if scanning {
            ctx.request_repaint();
        }
        let center = egui::pos2(hero.left() + 76.0, hero.center().y);
        for (i, color) in [
            theme::PRIMARY,
            egui::Color32::from_rgb(0xD0, 0xBC, 0xFF),
            egui::Color32::from_rgb(0x80, 0xE6, 0xA2),
        ]
        .iter()
        .enumerate()
        {
            let pulse = if scanning {
                (time * 2.2 + i as f32 * 0.7).sin() * 0.5 + 0.5
            } else {
                0.35
            };
            painter.circle_stroke(
                center,
                22.0 + i as f32 * 13.0 + pulse * 4.0,
                egui::Stroke::new(3.0_f32, color.gamma_multiply(0.35 + pulse * 0.65)),
            );
        }
        painter.circle_filled(center, 13.0, theme::PRIMARY);
        painter.circle_filled(center, 6.0, theme::ON_PRIMARY);
        let narrow = hero.width() < 640.0;
        painter.text(
            egui::pos2(hero.left() + 150.0, hero.center().y - 22.0),
            egui::Align2::LEFT_CENTER,
            "Camera Link",
            egui::FontId::proportional(if narrow { 30.0 } else { 36.0 }),
            theme::ON_SURFACE,
        );
        painter.text(
            egui::pos2(hero.left() + 151.0, hero.center().y + 20.0),
            egui::Align2::LEFT_CENTER,
            if narrow {
                "USB live view"
            } else {
                "USB live view · no debugging · no tethering"
            },
            egui::FontId::proportional(16.5),
            theme::ON_SURFACE_VARIANT,
        );
        ui.add_space(14.0);

        ui.horizontal_wrapped(|ui| {
            let streaming = self.phase == Phase::Streaming;
            // Animated status dot: pulses while connecting/streaming.
            let pulse = ctx.animate_value_with_time(
                egui::Id::new("status-pulse"),
                if streaming { 1.0 } else { 0.35 },
                0.45,
            );
            let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
            ui.painter().circle_filled(
                rect.center(),
                5.0 + pulse * 2.0,
                if streaming {
                    theme::PRIMARY
                } else {
                    theme::OUTLINE
                },
            );
            ui.label(&self.status);
        });
        if let Some(error) = &self.error {
            egui::Frame::new()
                .fill(egui::Color32::from_rgb(0x35, 0x1C, 0x1D))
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
                        ui.colored_label(theme::ERROR, error);
                    });
                });
        }
        ui.add_space(8.0);

        if self.phase == Phase::Streaming && self.section == Section::Preview {
            if let Some(texture) = &self.texture {
                let available = ui.available_size();
                let size = texture.size_vec2();
                let max_height = (available.y - 110.0).max(120.0);
                let scale = (available.x / size.x).min(max_height / size.y).max(0.01);
                egui::Frame::new()
                    .fill(egui::Color32::BLACK)
                    .corner_radius(egui::CornerRadius::same(18))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.centered_and_justified(|ui| {
                            ui.image((texture.id(), size * scale));
                        });
                    });
            } else {
                theme::card(ui, |ui| {
                    ui.label("Connected — waiting for the first frame. On the phone, open LIVE and start USB transmission.");
                });
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "{} · {} · {}×{} · target {} FPS · decoded {:.0} FPS · {} frames",
                    self.device_name,
                    self.transport.map(TransportKind::label).unwrap_or("USB"),
                    self.frame_size.0,
                    self.frame_size.1,
                    self.stream_fps,
                    self.measured_fps,
                    self.frames_decoded
                ));
                if ui.button("Fullscreen").clicked() {
                    self.preview_fullscreen = true;
                }
                if ui.button("Open video window").clicked() {
                    self.video_window_open = true;
                }
                if ui.button("Disconnect").clicked() {
                    self.disconnect();
                }
            });
            return;
        }
        if self.phase == Phase::Streaming {
            theme::card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("●")
                            .color(egui::Color32::from_rgb(0x80, 0xE6, 0xA2))
                            .size(18.0),
                    );
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(format!("{} is connected", self.device_name))
                                .strong(),
                        );
                        ui.label(
                            egui::RichText::new(format!(
                                "{} · {}×{} · {:.0} FPS",
                                self.transport.map(TransportKind::label).unwrap_or("USB"),
                                self.frame_size.0,
                                self.frame_size.1,
                                self.measured_fps
                            ))
                            .color(theme::ON_SURFACE_VARIANT),
                        );
                    });
                    if theme::filled_button(ui, "Open preview").clicked() {
                        self.section = Section::Preview;
                    }
                    if ui.button("Disconnect").clicked() {
                        self.disconnect();
                    }
                });
            });
            if self.section == Section::Devices {
                ui.add_space(12.0);
                ui.label(
                    egui::RichText::new("Your camera is ready.")
                        .strong()
                        .size(20.0),
                );
                ui.label("The live view is available in Preview or as a source in OBS.");
            }
            return;
        }

        let compact = ui.available_width() < 760.0;
        if compact {
            let steps = [
                    ("1", "Connect the cable",
                     "Plug the phone into this computer. USB debugging stays off; the phone will ask to allow the Camera Link accessory."),
                    ("2", "Start LIVE on the phone",
                     "Open Camera, choose LIVE, then USB (Camera Link). Follow the tutorial on the phone."),
                    ("3", "Watch here or in OBS",
                     "Add the Camera Link source in OBS, or keep this window open for the preview."),
                ];
            for (number, title, body) in steps {
                theme::card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(number)
                                .color(theme::PRIMARY)
                                .size(22.0)
                                .strong(),
                        );
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new(self.i18n.t(title))
                                    .strong()
                                    .size(17.0)
                                    .color(theme::ON_SURFACE),
                            );
                            ui.label(
                                egui::RichText::new(self.i18n.t(body))
                                    .color(theme::ON_SURFACE_VARIANT)
                                    .size(15.0),
                            );
                        });
                    });
                });
            }
        } else {
            ui.columns(3, |columns| {
                let steps = [
                    ("1", "Connect the cable",
                     "Plug the phone into this computer. USB debugging stays off; the phone will ask to allow the Camera Link accessory."),
                    ("2", "Start LIVE on the phone",
                     "Open Camera, choose LIVE, then USB (Camera Link). Follow the tutorial on the phone."),
                    ("3", "Watch here or in OBS",
                     "Add the Camera Link source in OBS, or keep this window open for the preview."),
                ];
                for (column, (number, title, body)) in columns.iter_mut().zip(steps) {
                    theme::card(column, |ui| {
                        ui.label(egui::RichText::new(number).color(theme::PRIMARY).size(22.0).strong());
                        ui.label(egui::RichText::new(self.i18n.t(title)).strong().size(17.0).color(theme::ON_SURFACE));
                        ui.label(egui::RichText::new(self.i18n.t(body)).color(theme::ON_SURFACE_VARIANT).size(15.0));
                    });
                }
            });
        }
        ui.add_space(10.0);

        ui.horizontal_wrapped(|ui| {
            let scan_label = if self.phase == Phase::Scanning {
                "Scanning…"
            } else {
                "Scan for phone"
            };
            if ui
                .add_enabled(
                    self.phase != Phase::Scanning
                        && self.phase != Phase::Connecting
                        && self.phase != Phase::Streaming,
                    egui::Button::new(
                        egui::RichText::new(self.i18n.t(scan_label))
                            .strong()
                            .color(theme::ON_PRIMARY),
                    )
                    .fill(theme::PRIMARY)
                    .corner_radius(egui::CornerRadius::same(20))
                    .min_size(egui::vec2(160.0, 44.0)),
                )
                .clicked()
            {
                self.scan();
            }
            if ui
                .add_enabled(
                    self.phase != Phase::Connecting
                        && self.phase != Phase::Streaming
                        && self.adb_rx.is_none(),
                    egui::Button::new(self.i18n.t("Use ADB fallback instead")),
                )
                .clicked()
            {
                let (tx, rx) = std::sync::mpsc::channel();
                self.adb_rx = Some(rx);
                self.status = "Checking Android platform-tools…".into();
                self.error = None;
                std::thread::spawn(move || {
                    let result = if adb::adb_available() {
                        Ok(adb::adb_program().into())
                    } else {
                        download_platform_tools()
                    };
                    let _ = tx.send(result);
                });
            }
        });
        ui.add_space(8.0);

        if self.candidates.is_empty() && self.phase != Phase::Scanning {
            theme::card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("USB").size(22.0).color(theme::PRIMARY).strong());
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new("No phone detected yet").strong());
                        ui.label(egui::RichText::new("Unlock the phone, use a USB data cable, then scan again. If Windows cannot access the accessory interface, install the WinUSB driver once.").color(theme::ON_SURFACE_VARIANT));
                    });
                });
            });
        }
        let candidates = self.candidates.clone();
        for candidate in candidates {
            theme::card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(&candidate.name).strong());
                        ui.label(
                            egui::RichText::new(format!(
                                "{:04x}:{:04x}{}",
                                candidate.vid,
                                candidate.pid,
                                if candidate.already_accessory {
                                    " · accessory mode"
                                } else if candidate.needs_driver_setup {
                                    " · driver setup may be needed (Windows WinUSB)"
                                } else {
                                    ""
                                }
                            ))
                            .color(theme::ON_SURFACE_VARIANT)
                            .small(),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                self.phase != Phase::Connecting && self.phase != Phase::Streaming,
                                egui::Button::new(
                                    egui::RichText::new(self.i18n.t("Connect"))
                                        .strong()
                                        .color(theme::ON_PRIMARY),
                                )
                                .fill(theme::PRIMARY)
                                .corner_radius(egui::CornerRadius::same(20)),
                            )
                            .clicked()
                        {
                            self.connect_aoa(candidate.clone());
                        }
                        if candidate.needs_driver_setup
                            && cfg!(target_os = "windows")
                            && ui
                                .add_enabled(
                                    !self.driver_waiting,
                                    egui::Button::new(self.i18n.t("Install Windows driver")),
                                )
                                .clicked()
                        {
                            self.install_windows_driver(candidate.vid, candidate.pid);
                        }
                    });
                });
            });
            ui.add_space(6.0);
        }
        ui.add_space(12.0);
        ui.label(
            egui::RichText::new(format!(
                "Camera Link {} · updates are verified with SHA-256",
                env!("CARGO_PKG_VERSION")
            ))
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

/// Zadig 2.9 from the official pbatard/libwdi v1.5.1 release. GitHub does
/// not publish a digest for this asset (the API field is null), so the
/// SHA-256 is pinned here: computed from the official asset on 2026-12-23
/// (5,334,088 bytes). The file is verified against this pin before every
/// elevated launch, cached or freshly downloaded alike.
const ZADIG_URL: &str = "https://github.com/pbatard/libwdi/releases/download/v1.5.1/zadig-2.9.exe";
const ZADIG_SHA256: &str = "4ecaa95df3da3621486a043aef8b3050b8bafe7c901402871e816229ef82039b";

fn zadig_verified(bytes: &[u8]) -> bool {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes)) == ZADIG_SHA256
}

fn install_driver(vid_hex: &str, pid_hex: &str) -> i32 {
    // This helper runs elevated. It only ever launches Zadig bytes whose
    // SHA-256 matches the pinned digest above.
    let _ = (vid_hex, pid_hex);
    let path = std::env::temp_dir().join("zadig-2.9.exe");
    let result = (|| -> Result<std::path::PathBuf, String> {
        if let Ok(cached) = std::fs::read(&path) {
            if zadig_verified(&cached) {
                return Ok(path.clone());
            }
        }
        let mut bytes = Vec::new();
        ureq::get(ZADIG_URL)
            .set("User-Agent", "Camera-Link-DriverSetup")
            .timeout(Duration::from_secs(60))
            .call()
            .map_err(|error| format!("Zadig download failed: {error}"))?
            .into_reader()
            .take(128 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.is_empty() || bytes.len() > 128 * 1024 * 1024 {
            return Err("Zadig installer size is invalid".into());
        }
        if !zadig_verified(&bytes) {
            return Err("Zadig SHA-256 mismatch against the pinned digest; discarded".into());
        }
        let temporary = path.with_extension("exe.download");
        std::fs::write(&temporary, &bytes).map_err(|error| error.to_string())?;
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&temporary, &path).map_err(|error| error.to_string())?;
        Ok(path.clone())
    })();

    let (ok, report) = match result {
        Ok(zadig) => {
            // Re-verify the exact file about to run elevated.
            let verified = std::fs::read(&zadig)
                .map(|b| zadig_verified(&b))
                .unwrap_or(false);
            if !verified {
                (
                    false,
                    "Zadig cache failed SHA-256 verification; refusing to run it".to_string(),
                )
            } else {
                match std::process::Command::new(&zadig).spawn() {
                    Ok(_) => (
                        true,
                        "Zadig opened after SHA-256 verification. In Zadig open Options > List All Devices first (phones with a driver are hidden otherwise), select the phone/accessory, choose WinUSB, click Replace/Install Driver, then reconnect the cable.".to_string(),
                    ),
                    Err(error) => (false, format!("could not launch verified Zadig: {error}")),
                }
            }
        }
        Err(error) => (false, error),
    };
    let _ = std::fs::write(
        driver_result_path(),
        format!("{}\n{report}", if ok { "ok" } else { "error" }),
    );
    if ok {
        0
    } else {
        1
    }
}

impl App {
    fn install_windows_driver(&mut self, vid: u16, pid: u16) {
        #[cfg(target_os = "windows")]
        {
            match std::env::current_exe() {
                Ok(exe) => {
                    // Escape single quotes for the PowerShell string literal.
                    let exe_escaped = exe.display().to_string().replace('\'', "''");
                    let script = format!(
                        "Start-Process -FilePath '{exe_escaped}' -ArgumentList '--install-driver {vid:04x} {pid:04x}' -Verb RunAs -Wait"
                    );
                    let _ = std::fs::remove_file(driver_result_path());
                    self.driver_waiting = true;
                    self.driver_waiting_since = Some(Instant::now());
                    self.error = None;
                    self.status = "Approve the Windows administrator prompt to install \
                                   the WinUSB driver, then reconnect the cable and scan again."
                        .into();
                    // Wait on a thread so a cancelled UAC prompt (non-zero
                    // PowerShell exit, no result file) is reported instead
                    // of leaving driver_waiting set forever.
                    let (tx, rx) = std::sync::mpsc::channel();
                    self.driver_rx = Some(rx);
                    std::thread::spawn(move || {
                        use std::os::windows::process::CommandExt;
                        let result = std::process::Command::new("powershell")
                            .args(["-NoProfile", "-Command", &script])
                            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                            .output()
                            .map_err(|e| format!("Could not start driver setup: {e}"))
                            .and_then(|output| {
                                if output.status.success() {
                                    Ok(())
                                } else {
                                    Err("Administrator prompt was cancelled or driver setup failed. Click Install Windows driver to retry.".to_string())
                                }
                            });
                        let _ = tx.send(result);
                    });
                }
                Err(e) => self.error = Some(format!("Could not locate Camera Link: {e}")),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (vid, pid);
            self.error = Some("Driver setup is only needed on Windows.".into());
        }
    }

    fn download_obs_plugin(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.obs_rx = Some(rx);
        self.obs_status = None;
        std::thread::spawn(move || {
            let _ = tx.send(download_and_install_obs_plugin());
        });
    }

    fn poll_obs_plugin(&mut self) {
        if let Some(rx) = &self.obs_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.obs_rx = None;
                    self.obs_status = Some(match result {
                        Ok(message) => message,
                        Err(e) => format!("OBS plugin install failed: {e}"),
                    });
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.obs_rx = None;
                    self.obs_status = Some("OBS plugin install stopped unexpectedly.".into());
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

fn download_and_install_obs_plugin() -> Result<String, String> {
    let asset = obs_plugin_asset();
    let release: serde_json::Value =
        ureq::get("https://api.github.com/repos/frafol/camera-link/releases/latest")
            .set("User-Agent", "camera-link")
            .timeout(std::time::Duration::from_secs(20))
            .call()
            .map_err(|e| e.to_string())?
            .into_json()
            .map_err(|e| e.to_string())?;
    let assets = release["assets"].as_array().ok_or("no release assets")?;
    let find = |name: &str| {
        assets
            .iter()
            .find(|a| a["name"].as_str() == Some(name))
            .and_then(|a| a["browser_download_url"].as_str())
            .map(str::to_string)
    };
    let plugin_url = find(asset).ok_or_else(|| {
        format!("{asset} is not in the latest release yet; update Camera Link first")
    })?;
    let sums_url = find("SHA256SUMS.txt").ok_or("SHA256SUMS.txt missing from release")?;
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
        .ok_or("plugin checksum not listed in SHA256SUMS.txt")?;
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
        return Err("SHA-256 mismatch: downloaded plugin discarded".into());
    }
    let dir = obs_plugin_dir().ok_or("could not locate the OBS plugin folder")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(target_os = "windows")]
    let target = dir.join("camera-link.dll");
    #[cfg(not(target_os = "windows"))]
    let target = dir.join(asset);
    std::fs::write(&target, &bytes).map_err(|e| e.to_string())?;
    Ok(format!(
        "OBS plugin installed and SHA-256 verified: {}. Restart OBS, then add Sources → + → Camera Link.",
        target.display()
    ))
}

fn driver_result_path() -> std::path::PathBuf {
    std::env::temp_dir().join("camera-link-driver-result.txt")
}

fn download_platform_tools() -> Result<std::path::PathBuf, String> {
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
        .map_err(|e| format!("platform-tools download failed: {e}"))?
        .into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("platform-tools archive invalid: {e}"))?;
    archive
        .extract(&dir)
        .map_err(|e| format!("platform-tools extract failed: {e}"))?;
    if adb.exists() {
        Ok(adb)
    } else {
        Err("adb not found after platform-tools download".into())
    }
}

impl App {
    fn poll_driver_result(&mut self) {
        if !self.driver_waiting {
            return;
        }
        // Result file from the elevated helper wins when present.
        if let Ok(text) = std::fs::read_to_string(driver_result_path()) {
            self.driver_waiting = false;
            self.driver_waiting_since = None;
            self.driver_rx = None;
            let _ = std::fs::remove_file(driver_result_path());
            if text.starts_with("ok") {
                self.error = None;
                self.status =
                    "Driver tool ready. After installing WinUSB in Zadig, reconnect the cable and scan again.".into();
                self.scan();
            } else {
                self.error = Some(format!(
                    "Driver installation did not complete:\n{}",
                    text.lines().skip(1).collect::<Vec<_>>().join("\n")
                ));
            }
            return;
        }
        if let Some(rx) = &self.driver_rx {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    // Helper exited; give the result file a brief grace
                    // period, handled by the timeout below.
                    self.driver_rx = None;
                }
                Ok(Err(error)) => {
                    self.driver_waiting = false;
                    self.driver_waiting_since = None;
                    self.driver_rx = None;
                    self.error = Some(error);
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.driver_waiting = false;
                    self.driver_waiting_since = None;
                    self.driver_rx = None;
                    self.error = Some("Driver setup stopped unexpectedly.".into());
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
            self.error = Some(
                "Driver setup timed out after 5 minutes. Click Install Windows driver to retry."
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
                            self.status = "Platform-tools ready. Connecting through ADB… \
                                           (USB debugging must be on, accept the prompt on the phone)"
                                .into();
                            self.connect_adb();
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.adb_rx = None;
                    self.error = Some("ADB platform-tools setup stopped unexpectedly.".into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }
}

/// Draws the video texture filling the available space, preserving aspect.
fn draw_video(ui: &mut egui::Ui, texture: &egui::TextureHandle) {
    let available = ui.available_size();
    let size = texture.size_vec2();
    if size.x <= 0.0 || size.y <= 0.0 {
        return;
    }
    let scale = (available.x / size.x).min(available.y / size.y).max(0.01);
    ui.centered_and_justified(|ui| {
        ui.image((texture.id(), size * scale));
    });
}
