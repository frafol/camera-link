//! Camera Link desktop app.
// No console window on Windows: this is a GUI app, not a terminal tool.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
//!
//! Material You styled egui interface: tonal surfaces, large radii, animated
//! connection states. The phone is reached over Android Open Accessory with
//! an ADB fallback; decoded frames are shown here and republished on a local
//! socket for the OBS plugin.

mod theme;

use eframe::egui;
use link_core::aoa::UsbCandidate;
use link_core::{adb, aoa, update, LinkEvent, LinkSession, TransportKind};
use link_protocol::{encode_message, Packet};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use std::time::{Duration, Instant};

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Camera Link")
            .with_inner_size([1060.0, 720.0])
            .with_min_inner_size([760.0, 520.0]),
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
    obs_clients: std::sync::Arc<std::sync::Mutex<Vec<std::net::TcpStream>>>,
}

impl App {
    fn new() -> Self {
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
            obs_clients: spawn_obs_republisher(),
        }
    }

    fn scan(&mut self) {
        self.phase = Phase::Scanning;
        self.error = None;
        match aoa::scan() {
            Ok(candidates) => {
                self.status = if candidates.is_empty() {
                    "No phone found. Use a data cable and unlock the phone.".into()
                } else {
                    format!("Found {} device(s).", candidates.len())
                };
                self.candidates = candidates;
            }
            Err(error) => self.error = Some(error),
        }
        self.phase = Phase::Idle;
    }

    fn connect_aoa(&mut self, candidate: UsbCandidate) {
        self.error = None;
        self.phase = Phase::Connecting;
        self.status = "Switching the phone into accessory mode…".into();
        match aoa::connect(candidate) {
            Ok(session) => self.session = Some(session),
            Err(error) => {
                self.error = Some(error);
                self.phase = Phase::Idle;
            }
        }
    }

    fn connect_adb(&mut self) {
        self.error = None;
        self.phase = Phase::Connecting;
        self.status = "Connecting through ADB fallback…".into();
        match adb::connect(8765) {
            Ok(session) => self.session = Some(session),
            Err(error) => {
                self.error = Some(error);
                self.phase = Phase::Idle;
            }
        }
    }

    fn disconnect(&mut self) {
        self.session = None;
        self.transport = None;
        self.phase = Phase::Idle;
        self.status = "Disconnected.".into();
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
        for event in events {
            match event {
                LinkEvent::Connected { kind, device_name } => {
                    self.transport = Some(kind);
                    self.device_name = device_name;
                    self.phase = Phase::Streaming;
                    self.status =
                        "Connected. Start LIVE on the phone if the picture is black.".into();
                    if let Some(session) = &self.session {
                        let _ = session.control.send(Packet::RequestKeyframe);
                    }
                }
                LinkEvent::Packet(packet) => self.on_packet(ctx, packet),
                LinkEvent::Disconnected(reason) => {
                    self.status = reason;
                    self.session = None;
                    self.transport = None;
                    self.phase = Phase::Idle;
                    return;
                }
                LinkEvent::Error(error) => {
                    self.error = Some(error);
                    self.session = None;
                    self.phase = Phase::Idle;
                    return;
                }
            }
        }
        if channel_closed {
            self.session = None;
            self.phase = Phase::Idle;
        }
    }

    fn on_packet(&mut self, ctx: &egui::Context, packet: Packet) {
        // Republish for the OBS plugin before decoding for the preview.
        if matches!(packet, Packet::Config { .. } | Packet::Frame { .. }) {
            let message = encode_message(&packet);
            if let Ok(mut clients) = self.obs_clients.lock() {
                clients.retain_mut(|client| {
                    use std::io::Write;
                    client.write_all(&message).is_ok()
                });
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
                    let (width, height) = yuv.dimensions();
                    let mut rgb = vec![0u8; width * height * 3];
                    yuv.write_rgb8(&mut rgb);
                    let image = egui::ColorImage::from_rgb([width, height], &rgb);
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
            if let Ok(Ok(found)) = rx.try_recv() {
                self.update = found;
                self.update_rx = None;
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
                    self.error = Some(error);
                    self.update_download_rx = None;
                }
                Err(_) => {}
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
        self.check_update();
        self.poll_update();
        self.poll_session(ctx);
        if self.phase == Phase::Streaming || self.phase == Phase::Connecting {
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        let panel = egui::Frame::new()
            .fill(theme::SURFACE)
            .inner_margin(egui::Margin::same(28));
        egui::CentralPanel::default().frame(panel).show(ctx, |ui| {
            // Centered content column, like a Material You settings surface.
            let content_width = ui.available_width().min(880.0);
            let side = ((ui.available_width() - content_width) / 2.0).max(0.0);
            ui.horizontal(|ui| {
                ui.add_space(side);
                ui.vertical(|ui| {
                    ui.set_width(content_width);
                    self.content(ctx, ui);
                });
            });
        });
    }
}

impl App {
    fn content(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        // Top navigation, Epic-launcher inspired: dark bar, pill tabs.
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("CAMERA LINK")
                    .strong()
                    .size(15.0)
                    .color(theme::ON_SURFACE),
            );
            ui.add_space(18.0);
            for (section, label) in [
                (Section::Devices, "Dispositivi"),
                (Section::Preview, "Anteprima"),
                (Section::Obs, "OBS"),
                (Section::Updates, "Aggiornamenti"),
            ] {
                let active = self.section == section;
                let button = egui::Button::new(
                    egui::RichText::new(label)
                        .size(14.0)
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
                    egui::RichText::new(if self.phase == Phase::Streaming {
                        "In diretta"
                    } else {
                        "Non collegato"
                    })
                    .color(theme::ON_SURFACE_VARIANT)
                    .size(13.0),
                );
            });
        });
        ui.add_space(14.0);
        match self.section {
            Section::Obs => {
                theme::card(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Camera Link in OBS")
                            .strong()
                            .size(18.0),
                    );
                    ui.add_space(6.0);
                    ui.label("1. Installa il plugin Camera Link (incluso nell'installer).");
                    ui.label("2. Tieni Camera Link aperto e collegato al telefono.");
                    ui.label("3. In OBS: Sorgenti → + → Camera Link.");
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "Il programma desktop possiede la connessione USB e passa i frame al plugin su socket locale: app e OBS non si contendono il telefono.",
                        )
                        .color(theme::ON_SURFACE_VARIANT),
                    );
                });
                return;
            }
            Section::Updates => {
                theme::card(ui, |ui| {
                    ui.label(egui::RichText::new("Aggiornamenti").strong().size(18.0));
                    ui.add_space(6.0);
                    ui.label(format!(
                        "Versione installata: {}",
                        env!("CARGO_PKG_VERSION")
                    ));
                    ui.label(
                        egui::RichText::new(
                            "Gli aggiornamenti arrivano dalle release GitHub: l'installer viene scaricato e il suo SHA-256 verificato prima di poterlo aprire.",
                        )
                        .color(theme::ON_SURFACE_VARIANT),
                    );
                    if self.update.is_none() {
                        ui.add_space(6.0);
                        ui.label("Nessun aggiornamento disponibile al momento.");
                    }
                });
                if self.update.is_none() {
                    return;
                }
            }
            Section::Preview if self.phase != Phase::Streaming => {
                theme::card(ui, |ui| {
                    ui.label(egui::RichText::new("Anteprima").strong().size(18.0));
                    ui.add_space(6.0);
                    ui.label("Collega il telefono dalla sezione Dispositivi e avvia la trasmissione: l'anteprima apparirà qui.");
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
        painter.text(
            egui::pos2(hero.left() + 150.0, hero.center().y - 26.0),
            egui::Align2::LEFT_CENTER,
            "Camera Link",
            egui::FontId::proportional(34.0),
            theme::ON_SURFACE,
        );
        painter.text(
            egui::pos2(hero.left() + 152.0, hero.center().y + 14.0),
            egui::Align2::LEFT_CENTER,
            "USB live view · no debugging · no tethering",
            egui::FontId::proportional(15.0),
            theme::ON_SURFACE_VARIANT,
        );
        ui.add_space(14.0);
        if self.update.is_some() {
            let tag = self
                .update
                .as_ref()
                .map(|u| u.tag.clone())
                .unwrap_or_default();
            let has_installer = self
                .update
                .as_ref()
                .map(|u| u.asset_url.is_some() && u.checksums_url.is_some())
                .unwrap_or(false);
            theme::card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(format!("Update {tag} is available."));
                    if has_installer
                        && self.update_download_rx.is_none()
                        && self.verified_installer.is_none()
                        && theme::filled_button(ui, "Download & verify SHA-256").clicked()
                    {
                        self.download_update();
                    }
                    if let Some(path) = &self.verified_installer {
                        if theme::filled_button(ui, "Open verified installer").clicked() {
                            let _ = open_url(&path.to_string_lossy());
                        }
                    }
                    if ui.button("Release notes").clicked() {
                        if let Some(update) = &self.update {
                            let _ = open_url(&update.url);
                        }
                    }
                });
            });
        }
        ui.add_space(8.0);

        ui.horizontal(|ui| {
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
            ui.colored_label(theme::ERROR, error);
        }
        ui.add_space(8.0);

        if self.phase == Phase::Streaming {
            if let Some(texture) = &self.texture {
                let available = ui.available_size();
                let size = texture.size_vec2();
                let scale = (available.x / size.x).min((available.y - 90.0) / size.y);
                ui.image((texture.id(), size * scale.max(0.05)));
            } else {
                theme::card(ui, |ui| {
                    ui.label(
                        "Waiting for the first frame. On the phone, open LIVE and choose USB.",
                    );
                });
            }
            ui.horizontal(|ui| {
                ui.label(format!(
                    "{} · {}x{} · target {} FPS · decoded {:.0} FPS",
                    self.device_name,
                    self.frame_size.0,
                    self.frame_size.1,
                    self.stream_fps,
                    self.measured_fps
                ));
                if ui.button("Disconnect").clicked() {
                    self.disconnect();
                }
            });
            return;
        }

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
                        ui.label(
                            egui::RichText::new(number)
                                .color(theme::PRIMARY)
                                .size(22.0)
                                .strong(),
                        );
                        ui.label(egui::RichText::new(title).strong().size(15.0).color(theme::ON_SURFACE));
                        ui.label(
                            egui::RichText::new(body)
                                .color(theme::ON_SURFACE_VARIANT)
                                .size(13.0),
                        );
                    });
                }
            });
        ui.add_space(10.0);

        ui.horizontal(|ui| {
                if theme::filled_button(ui, "Scan for phone").clicked() {
                    self.scan();
                }
                if ui.button("Use ADB fallback instead").clicked() {
                    if adb::adb_available() {
                        self.connect_adb();
                    } else {
                        self.error = Some(
                            "ADB fallback needs Android platform-tools (adb) on this computer                              and USB debugging on the phone. The Camera Link USB mode needs neither."
                                .into(),
                        );
                    }
                }
            });
        ui.add_space(8.0);

        let candidates = self.candidates.clone();
        for candidate in candidates {
            theme::card(ui, |ui| {
                ui.horizontal(|ui| {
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
                        if theme::filled_button(ui, "Connect").clicked() {
                            self.connect_aoa(candidate.clone());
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
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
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

/// Local socket the OBS plugin connects to (127.0.0.1:8766). The desktop app
/// owns USB; OBS only receives the republished packet stream.
fn spawn_obs_republisher() -> std::sync::Arc<std::sync::Mutex<Vec<std::net::TcpStream>>> {
    let clients = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let shared = clients.clone();
    std::thread::spawn(move || {
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", 8766)) {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_nodelay(true);
                if let Ok(mut list) = shared.lock() {
                    list.push(stream);
                }
            }
        }
    });
    clients
}
