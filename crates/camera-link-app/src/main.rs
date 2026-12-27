//! Camera Link desktop app.
// No console window on Windows: this is a GUI app, not a terminal tool.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
//!
//! Material You styled egui interface: tonal surfaces, large radii, animated
//! connection states. The phone is reached over ADB only (`adb forward` to
//! its loopback WebSocket server; platform-tools are downloaded automatically
//! when ADB is missing). Decoded video is shown here, phone microphone audio
//! (raw PCM) is played locally, and both are republished on a local socket
//! for the OBS plugin. Audio is ON by default; the toggle in the UI sends
//! `SetAudioEnabled` to the phone on connect and on every change.

mod audio;
mod auto_connect;
mod config;
mod i18n;
mod platform_tools;
mod startup;
mod stream;
mod theme;
mod tray;
mod video;
mod virtual_webcam;

use eframe::egui;
use link_core::{adb, update, wifi, LinkSession, TransportKind};
use link_protocol::Packet;
use std::io::Read;
use std::time::Duration;

fn main() -> eframe::Result {
    // Elevated virtual-webcam registration helper: the same
    // executable relaunched with UAC approval to write the machine
    // (HKLM) DirectShow registration. Never opens a window.
    if let Some(code) = virtual_webcam::helper_exit_code() {
        std::process::exit(code);
    }
    // `--minimized` is what the "open at startup, minimized" registration
    // passes: start hidden in the system tray (see App::new; if the tray
    // is unavailable the window is shown instead of becoming invisible).
    let start_minimized = std::env::args().any(|arg| arg == "--minimized");
    link_core::log(concat!("app start v", env!("CARGO_PKG_VERSION")));
    if start_minimized {
        link_core::log("started with --minimized");
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        link_core::log(&format!("panic: {info}"));
        default_hook(info);
    }));
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Camera Link")
        .with_inner_size([1120.0, 780.0])
        .with_min_inner_size([640.0, 500.0])
        .with_visible(!start_minimized);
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
            // Captured now so the tray can restore the native window
            // while egui's update loop is not running (hidden window).
            let native_window = native_window_handle(cc);
            let video = video::Video::new(cc.gl.as_ref());
            Ok(Box::new(App::new(
                cc.egui_ctx.clone(),
                native_window,
                video,
                start_minimized,
            )))
        }),
    );
    match result {
        Ok(()) => terminate_process(),
        error => error,
    }
}

/// Platform window handle as an integer (HWND on Windows), for the
/// tray restore path. None on platforms where egui viewport commands
/// are enough.
fn native_window_handle(cc: &eframe::CreationContext<'_>) -> Option<usize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as usize),
        _ => None,
    }
}

/// Ends the process without running DLL detach handlers or destructors, so
/// background ADB/OBS/audio threads can never leave a windowless process
/// behind after the window closes.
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
/// stalls (renderer or a background thread), the process is terminated anyway.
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
    Connecting,
    Streaming,
}

struct App {
    section: Section,
    phase: Phase,
    /// Stream worker thread handle (decode/OBS/audio off the UI thread).
    stream: Option<stream::StreamHandle>,
    transport: Option<TransportKind>,
    device_name: String,
    status: String,
    error: Option<String>,
    video: video::Video,
    stats: stream::Stats,
    audio_error: Option<String>,
    update: Option<update::UpdateInfo>,
    update_checked: bool,
    update_rx: Option<std::sync::mpsc::Receiver<Result<Option<update::UpdateInfo>, String>>>,
    update_download_rx: Option<std::sync::mpsc::Receiver<Result<std::path::PathBuf, String>>>,
    verified_installer: Option<std::path::PathBuf>,
    obs: stream::ObsHandles,
    update_error: Option<String>,
    i18n: i18n::I18n,
    obs_status: Option<String>,
    obs_rx: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    adb_rx: Option<std::sync::mpsc::Receiver<Result<std::path::PathBuf, String>>>,
    connect_rx: Option<std::sync::mpsc::Receiver<Result<LinkSession, String>>>,
    /// Phone microphone audio master switch (default ON). Sent to the phone
    /// as `SetAudioEnabled` on connect and on every change; OFF also stops
    /// audio towards OBS, because the phone stops sending it.
    audio_enabled: bool,
    preview_fullscreen: bool,
    video_window_open: bool,
    /// System tray icon; None when the platform tray is unavailable, in
    /// which case closing the window always quits.
    tray: Option<tray::Tray>,
    /// Settings toggle: closing the window hides to the tray (persisted,
    /// default ON).
    keep_in_tray: bool,
    /// Window currently hidden in the tray.
    hidden: bool,
    /// Shared with the tray handler, which clears it when restoring
    /// the window from outside the UI loop.
    hidden_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    preview_visible_sent: bool,
    /// i18n generation the tray menu labels were last built from.
    tray_labels_generation: u64,
    /// Encoder quality sent to the phone for the announced format.
    quality: stream::StreamQuality,
    wifi_host: String,
    wifi_port: String,
    wifi_code: String,
    /// 6-digit USB pairing code typed by the user. Optional when a
    /// trusted token is stored, and with older phones. Never saved
    /// to disk and never logged; cleared once pairing succeeds.
    usb_code: String,
    /// Mirror of `config::is_paired()` for rendering (the config is
    /// the source of truth; refreshed on connect/token/forget).
    paired: bool,
    /// Ask egui to focus the USB pairing-code field next frame
    /// (after a pairing rejection surfaced the Devices screen).
    focus_usb_code: bool,
    /// Confirmation shown in Settings after forgetting pairing.
    pairing_notice: Option<String>,
    /// Remembered Wi-Fi hosts (host+port only, never the pairing code).
    recent_wifi: Vec<config::RecentWifi>,
    /// Host+port of the in-flight manual Wi-Fi attempt, remembered in
    /// the recent list only once the phone actually connects.
    pending_wifi: Option<(String, u16)>,
    /// Ask egui to focus the pairing-code field next frame (after a
    /// recent connection filled in host+port).
    focus_wifi_code: bool,
    /// Hint shown under the Wi-Fi buttons (saved / enter the code).
    wifi_notice: Option<String>,
    /// "Open at startup" mode (persisted, default off).
    startup_mode: startup::StartupMode,
    /// Last startup-registration failure, shown in Settings.
    startup_error: Option<String>,
    /// Silent ADB auto-connect while minimized/in tray (persisted,
    /// default off).
    auto_connect: bool,
    /// Shared state with the auto-connect supervisor thread.
    auto_shared: std::sync::Arc<auto_connect::AutoConnectShared>,
    /// Started with `--minimized` but the tray is unavailable: show
    /// the window on the first frame instead of staying invisible.
    show_window_on_first_frame: bool,
    virtual_webcam: bool,
    /// Result of the last Windows virtual-webcam registration
    /// action (register/remove), shown under the toggle.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    vcam_status: Option<String>,
    /// In-flight registration action (may wait on a UAC prompt, so
    /// it runs off the UI thread).
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    vcam_rx: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    /// Registry diagnostics snapshot, refreshed after every
    /// registration action and toggle change.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    vcam_diagnostics: String,
    ctx: egui::Context,
}

impl App {
    fn new(
        ctx: egui::Context,
        native_window: Option<usize>,
        video: video::Video,
        start_minimized: bool,
    ) -> Self {
        let i18n = i18n::I18n::new();
        let hidden_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tray = match tray::Tray::new(
            ctx.clone(),
            i18n.t("Open Camera Link"),
            i18n.t("Quit Camera Link"),
            native_window,
            std::sync::Arc::clone(&hidden_flag),
            terminate_process,
        ) {
            Ok(tray) => Some(tray),
            Err(error) => {
                link_core::log(&format!("system tray unavailable: {error}"));
                None
            }
        };
        // `--minimized`: start hidden in the tray, reusing the same
        // hidden state as close-to-tray. Without a tray there would be
        // no way back, so the window is shown instead.
        let hidden = start_minimized && tray.is_some();
        if hidden {
            hidden_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            link_core::log("starting hidden in the system tray");
        }
        let obs = stream::spawn_obs_republisher();
        let quality =
            stream::StreamQuality::from_config(config::get_string("stream_quality").as_deref());
        let virtual_webcam = config::get_bool("virtual_webcam", false);
        let auto_connect = config::get_bool("auto_connect", false);
        let auto_settings = auto_connect::AutoSettings {
            audio_enabled: true,
            quality,
            virtual_webcam,
        };
        let auto_shared = auto_connect::AutoConnectShared::new(auto_connect, auto_settings);
        // Mirror the initial background state before the first frame:
        // a window that starts hidden may not run update() for a long
        // time, and auto-connect must still work from autostart.
        auto_shared.mirror_ui(hidden, false, auto_settings);
        auto_connect::spawn_supervisor(
            std::sync::Arc::clone(&auto_shared),
            ctx.clone(),
            obs.clone(),
            video.wants_planes(),
            video.pool(),
        );
        Self {
            section: Section::Devices,
            phase: Phase::Idle,
            stream: None,
            transport: None,
            device_name: String::new(),
            status: i18n
                .t("Connect your phone with a USB cable, enable USB debugging, then connect.")
                .into(),
            error: None,
            video,
            stats: stream::Stats::default(),
            audio_error: None,
            update: None,
            update_checked: false,
            update_rx: None,
            update_download_rx: None,
            verified_installer: None,
            obs,
            update_error: None,
            tray_labels_generation: i18n.generation,
            quality,
            wifi_host: config::get_string("wifi_host").unwrap_or_default(),
            wifi_port: config::get_string("wifi_port").unwrap_or_else(|| "8765".into()),
            wifi_code: String::new(),
            usb_code: String::new(),
            paired: config::is_paired(),
            focus_usb_code: false,
            pairing_notice: None,
            recent_wifi: config::recent_wifi(),
            pending_wifi: None,
            focus_wifi_code: false,
            wifi_notice: None,
            startup_mode: startup::StartupMode::from_config(
                config::get_string("open_at_startup").as_deref(),
            ),
            startup_error: None,
            auto_connect,
            auto_shared,
            show_window_on_first_frame: start_minimized && !hidden,
            virtual_webcam,
            vcam_status: None,
            vcam_rx: None,
            vcam_diagnostics: virtual_webcam::diagnostics(),
            i18n,
            obs_status: None,
            obs_rx: None,
            adb_rx: None,
            connect_rx: None,
            audio_enabled: true,
            preview_fullscreen: false,
            video_window_open: false,
            tray,
            keep_in_tray: config::keep_in_tray(),
            hidden,
            hidden_flag,
            preview_visible_sent: false,
            ctx,
        }
    }

    /// Direct ADB connection: makes sure platform-tools are available
    /// (auto-download when ADB is not installed), then connects.
    fn start_connect(&mut self) {
        if self.adb_rx.is_some()
            || self.connect_rx.is_some()
            || self.phase == Phase::Connecting
            || self.phase == Phase::Streaming
            || self.auto_shared.attempt_in_progress()
            || self.auto_shared.has_pending_session()
        {
            return;
        }
        // A typed code must be exactly 6 digits; an empty field is
        // fine (trusted token, or an older phone without pairing).
        let typed = self.usb_code.trim();
        if !typed.is_empty() && !link_core::pairing::is_valid_code(typed) {
            self.error = Some(
                self.i18n
                    .t(link_core::pairing::PAIRING_INVALID_CODE_MESSAGE)
                    .into(),
            );
            self.focus_usb_code = true;
            return;
        }
        self.pending_wifi = None;
        let (tx, rx) = std::sync::mpsc::channel();
        self.adb_rx = Some(rx);
        let i18n = self.i18n.snapshot();
        self.status = self.i18n.t("Checking Android platform-tools...").into();
        self.error = None;
        std::thread::spawn(move || {
            let result = if adb::adb_available() {
                Ok(adb::adb_program().into())
            } else {
                platform_tools::download(&i18n)
            };
            let _ = tx.send(result);
        });
    }

    fn connect_adb(&mut self) {
        if self.connect_rx.is_some()
            || self.phase == Phase::Connecting
            || self.phase == Phase::Streaming
            || self.auto_shared.attempt_in_progress()
            || self.auto_shared.has_pending_session()
        {
            return;
        }
        // Typed code wins, otherwise the stored trusted token,
        // otherwise no auth (older phone). The code is never saved.
        let identity = match config::pairing_identity(Some(&self.usb_code)) {
            Ok(identity) => identity,
            Err(error) => {
                self.error = Some(self.i18n.t(&error).into());
                self.focus_usb_code = true;
                return;
            }
        };
        self.error = None;
        self.phase = Phase::Connecting;
        self.status = self.i18n.t("Connecting through ADB...").into();
        let (tx, rx) = std::sync::mpsc::channel();
        self.connect_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(adb::connect(8765, identity));
        });
    }

    /// Wi-Fi connection to the phone's integrated Live Wi-Fi server.
    /// No ADB wireless pairing: IP + 6-digit pairing code from the phone.
    fn connect_wifi(&mut self) {
        if self.connect_rx.is_some()
            || self.phase == Phase::Connecting
            || self.phase == Phase::Streaming
            || self.auto_shared.attempt_in_progress()
            || self.auto_shared.has_pending_session()
        {
            return;
        }
        let port: u16 = match self.wifi_port.trim().parse() {
            Ok(port) if port >= 1024 => port,
            _ => {
                self.error = Some(self.i18n.t("Enter the port shown on the phone.").into());
                return;
            }
        };
        if let Err(error) = wifi::validate(&self.wifi_host, &self.wifi_code) {
            self.error = Some(error);
            return;
        }
        config::set("wifi_host", self.wifi_host.trim().into());
        config::set("wifi_port", self.wifi_port.trim().into());
        // Remembered in the recent list only once this manual connect
        // actually succeeds (see the Connected event); host+port only,
        // the pairing code is never saved.
        self.pending_wifi = Some((self.wifi_host.trim().to_string(), port));
        self.wifi_notice = None;
        self.error = None;
        self.phase = Phase::Connecting;
        self.status = self.i18n.t("Connecting through Wi-Fi...").into();
        let (tx, rx) = std::sync::mpsc::channel();
        self.connect_rx = Some(rx);
        let host = self.wifi_host.clone();
        let code = self.wifi_code.clone();
        let device_id = config::pairing_device_id();
        std::thread::spawn(move || {
            let _ = tx.send(wifi::connect(&host, port, &code, &device_id));
        });
    }

    fn set_virtual_webcam(&mut self, enabled: bool) {
        self.virtual_webcam = enabled;
        config::set("virtual_webcam", enabled.into());
        if let Some(stream) = &self.stream {
            stream.set_virtual_webcam(enabled);
        }
        // Register on enable even before a phone connects: other
        // apps must list the camera (dark placeholder) without
        // waiting for a stream, and the one-time administrator
        // prompt belongs to this click, not to a background thread.
        #[cfg(target_os = "windows")]
        if enabled {
            self.start_vcam_registration();
        }
    }

    /// Runs a Windows registration action off the UI thread (it may
    /// wait on the UAC prompt and the elevated helper).
    #[cfg(target_os = "windows")]
    fn start_vcam_action(
        &mut self,
        action: impl FnOnce() -> Result<String, String> + Send + 'static,
    ) {
        if self.vcam_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.vcam_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(action());
        });
    }

    #[cfg(target_os = "windows")]
    fn start_vcam_registration(&mut self) {
        self.start_vcam_action(virtual_webcam::ensure_registered);
    }

    fn poll_vcam(&mut self) {
        #[cfg(target_os = "windows")]
        if let Some(rx) = &self.vcam_rx {
            match rx.try_recv() {
                Ok(Ok(note)) => {
                    self.vcam_rx = None;
                    self.vcam_status = Some(note);
                    self.vcam_diagnostics = virtual_webcam::diagnostics();
                }
                Ok(Err(error)) => {
                    self.vcam_rx = None;
                    self.vcam_status = Some(
                        self.i18n
                            .t("Virtual webcam registration failed: {}")
                            .replacen("{}", &error, 1),
                    );
                    self.vcam_diagnostics = virtual_webcam::diagnostics();
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.vcam_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn virtual_webcam_toggle(&mut self, ui: &mut egui::Ui) {
        let mut enabled = self.virtual_webcam;
        if ui
            .checkbox(&mut enabled, self.i18n.t("Virtual webcam"))
            .changed()
        {
            self.set_virtual_webcam(enabled);
        }
        if self.virtual_webcam {
            ui.label(
                egui::RichText::new(self.i18n.t(
                    "The phone appears as a webcam in other apps while streaming (platform notes in README).",
                ))
                .color(theme::ON_SURFACE_VARIANT),
            );
            // Honest per-platform status (Linux v4l2loopback setup,
            // Windows DirectShow registration, macOS OBS fallback).
            // The Windows text is an i18n key; other platforms fall
            // back to their English text.
            ui.label(
                egui::RichText::new(
                    self.i18n
                        .t(virtual_webcam::VirtualWebcam::platform_status()),
                )
                .color(theme::ON_SURFACE_VARIANT),
            );
        }
        // Windows: registration is machine-wide so Meet/OBS enumerate
        // the device; it persists while the toggle is off (the device
        // stays listed), so register/remove/diagnostics are offered
        // either way. Diagnostics are read back from the registry,
        // not from what the app intended to write.
        #[cfg(target_os = "windows")]
        {
            ui.horizontal_wrapped(|ui| {
                let busy = self.vcam_rx.is_some();
                if ui
                    .add_enabled(
                        !busy,
                        egui::Button::new(self.i18n.t("Register virtual webcam for all apps")),
                    )
                    .clicked()
                {
                    self.start_vcam_registration();
                }
                if ui
                    .add_enabled(
                        !busy,
                        egui::Button::new(self.i18n.t("Remove virtual webcam")),
                    )
                    .clicked()
                {
                    if self.virtual_webcam {
                        // Stop frames first; registration removal is
                        // the action below (set_virtual_webcam(false)
                        // does not unregister).
                        self.virtual_webcam = false;
                        config::set("virtual_webcam", false.into());
                        if let Some(stream) = &self.stream {
                            stream.set_virtual_webcam(false);
                        }
                    }
                    let removed = self
                        .i18n
                        .t("Virtual webcam removed. Other apps will no longer list Camera Link.")
                        .to_string();
                    self.start_vcam_action(move || {
                        virtual_webcam::unregister().map(|()| removed.clone())
                    });
                }
                if busy {
                    ui.label(self.i18n.t("Waiting for administrator approval..."));
                }
            });
            if let Some(status) = &self.vcam_status {
                ui.label(egui::RichText::new(status).color(theme::ON_SURFACE_VARIANT));
            }
            ui.label(
                egui::RichText::new(self.i18n.t("Virtual webcam registration diagnostics:"))
                    .color(theme::ON_SURFACE_VARIANT)
                    .strong(),
            );
            ui.label(
                egui::RichText::new(&self.vcam_diagnostics)
                    .color(theme::ON_SURFACE_VARIANT)
                    .monospace()
                    .small(),
            );
        }
    }

    fn set_audio_enabled(&mut self, enabled: bool) {
        self.audio_enabled = enabled;
        if let Some(stream) = &self.stream {
            stream.set_audio_enabled(enabled);
            let _ = stream.control.send(Packet::SetAudioEnabled(enabled));
        }
    }

    fn audio_toggle_button(&mut self, ui: &mut egui::Ui) {
        let label = if self.audio_enabled {
            "Audio: on"
        } else {
            "Audio: off"
        };
        if ui.button(self.i18n.t(label)).clicked() {
            let enabled = !self.audio_enabled;
            self.set_audio_enabled(enabled);
        }
    }

    fn poll_connect(&mut self) {
        if let Some(rx) = &self.connect_rx {
            match rx.try_recv() {
                Ok(Ok(session)) => {
                    self.connect_rx = None;
                    self.preview_visible_sent = false;
                    self.auto_shared
                        .session_ended_flag()
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    let handle = stream::spawn(
                        session,
                        &self.obs,
                        self.audio_enabled,
                        self.quality,
                        self.ctx.clone(),
                        self.video.wants_planes(),
                        self.video.pool(),
                        self.auto_shared.session_ended_flag(),
                    );
                    if self.virtual_webcam {
                        handle.set_virtual_webcam(true);
                    }
                    self.stream = Some(handle);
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
        // Dropping the handle stops the worker and the ADB session.
        self.stream = None;
        self.transport = None;
        self.pending_wifi = None;
        self.phase = Phase::Idle;
        self.video.clear();
        self.stats = stream::Stats::default();
        self.audio_error = None;
        self.preview_visible_sent = false;
        self.status = status;
        if error.is_some() {
            self.error = error;
        }
        if let Ok(mut republisher) = self.obs.republisher.lock() {
            republisher.reset();
        }
    }

    /// Drains worker events (status, stats, audio errors) and uploads
    /// the newest preview frame. All heavy per-frame work happens on
    /// the worker thread; this only moves finished results.
    /// Handles one stream-worker event. Returns true when the session
    /// was torn down (disconnect/error) and no further events from it
    /// should be processed. Shared by the live poll and by replaying
    /// the buffered events of an auto-connected session on adoption.
    fn handle_ui_event(&mut self, event: stream::UiEvent) -> bool {
        match event {
            stream::UiEvent::PairingStored => {
                // The worker already stored the token; refresh the
                // paired state and drop the typed code.
                self.paired = true;
                self.usb_code.clear();
                self.auto_shared.clear_pairing_block();
                link_core::log("USB pairing complete: this computer is trusted");
                false
            }
            stream::UiEvent::Connected { kind, device_name } => {
                self.auto_shared.clear_pairing_block();
                self.paired = config::is_paired();
                self.transport = Some(kind);
                self.device_name = device_name;
                self.phase = Phase::Streaming;
                self.section = Section::Preview;
                self.error = None;
                self.status = self
                    .i18n
                    .t("Connected. Start LIVE on the phone if the picture is black.")
                    .into();
                // A manual Wi-Fi connect that succeeded joins the
                // recent list (host+port only, never the code).
                if kind == TransportKind::Wifi {
                    if let Some((host, port)) = self.pending_wifi.take() {
                        self.recent_wifi = config::remember_wifi(&host, port);
                    }
                } else {
                    self.pending_wifi = None;
                }
                false
            }
            stream::UiEvent::Disconnected(reason) => {
                self.reset_session(reason.clone(), Some(reason));
                true
            }
            stream::UiEvent::Error(error) => {
                // Pairing rejections land the user on the Devices
                // screen with the code field focused: the fix is
                // typing the code shown on the phone.
                let pairing_error = link_core::pairing::is_pairing_error(&error);
                self.reset_session(
                    self.i18n
                        .t("Connection failed. Check the phone prompt and USB cable, then retry.")
                        .into(),
                    Some(self.i18n.t(&error).into()),
                );
                if pairing_error {
                    self.section = Section::Devices;
                    self.focus_usb_code = true;
                }
                true
            }
            stream::UiEvent::Stats(stats) => {
                self.stats = stats;
                false
            }
            stream::UiEvent::AudioError(error) => {
                self.audio_error = error;
                false
            }
        }
    }

    /// Adopts a session the auto-connect supervisor established while
    /// the window was minimized/hidden. Its buffered events replay
    /// through the same handler as a manual connect, so phase, status
    /// and section end up exactly as if the user had connected.
    fn poll_auto_connect(&mut self) {
        if !self.auto_shared.has_pending_session() {
            return;
        }
        if self.phase != Phase::Idle && !self.auto_shared.session_ended() {
            // A live/manual session already exists (race): the
            // duplicate background session is dropped, never shown.
            if let Some(duplicate) = self.auto_shared.take_pending_session() {
                drop(duplicate);
                link_core::log("auto-connect: dropped duplicate background session");
            }
            return;
        }
        let Some(pending) = self.auto_shared.take_pending_session() else {
            return;
        };
        // Replace any dead session that was never cleaned up because
        // the UI loop stalled while hidden.
        self.stream = None;
        self.transport = None;
        self.pending_wifi = None;
        self.video.clear();
        self.stats = stream::Stats::default();
        self.audio_error = None;
        self.preview_visible_sent = false;
        self.error = None;
        if let Ok(mut republisher) = self.obs.republisher.lock() {
            republisher.reset();
        }
        self.phase = Phase::Connecting;
        self.stream = Some(pending.handle);
        for event in pending.buffered {
            if self.handle_ui_event(event) {
                break;
            }
        }
    }

    /// Surfaces a pairing rejection from silent auto-connect once
    /// the window is open again (never while hidden/minimized, so
    /// there is no status spam in the tray): the user lands on the
    /// Devices screen with the code field focused.
    fn poll_pairing_notice(&mut self, ctx: &egui::Context) {
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if self.hidden || minimized {
            return;
        }
        if let Some(notice) = self.auto_shared.take_pairing_notice() {
            if self.phase == Phase::Streaming {
                return;
            }
            self.error = Some(self.i18n.t(&notice).into());
            self.status = self
                .i18n
                .t("Enter the pairing code shown on the phone, then connect.")
                .into();
            self.section = Section::Devices;
            self.focus_usb_code = true;
        }
    }

    /// Explicit "Save connection" for the Wi-Fi form: remembers the
    /// typed host+port without connecting. The pairing code field is
    /// not read here at all.
    fn save_current_wifi(&mut self) {
        let port: u16 = match self.wifi_port.trim().parse() {
            Ok(port) if port >= 1024 => port,
            _ => {
                self.error = Some(
                    self.i18n
                        .t("Could not save this connection. Check the IP address and port.")
                        .into(),
                );
                return;
            }
        };
        if wifi::validate_host(&self.wifi_host).is_err() {
            self.error = Some(
                self.i18n
                    .t("Could not save this connection. Check the IP address and port.")
                    .into(),
            );
            return;
        }
        self.recent_wifi = config::remember_wifi(self.wifi_host.trim(), port);
        self.error = None;
        self.wifi_notice = Some(
            self.i18n
                .t("Only the IP address and port are saved, never the pairing code.")
                .into(),
        );
    }

    fn poll_session(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        if let Some(stream) = &self.stream {
            while let Ok(event) = stream.ui_rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            if self.handle_ui_event(event) {
                return;
            }
        }
        if let Some(stream) = &self.stream {
            if let Some(frame) = stream.take_preview_frame() {
                self.video.submit(ctx, frame);
            }
            // Preview decode only runs while a preview surface is on
            // screen: not in other sections, not hidden in the tray.
            let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
            let visible = !self.hidden
                && (!minimized || self.video_window_open)
                && self.phase == Phase::Streaming
                && (self.section == Section::Preview
                    || self.preview_fullscreen
                    || self.video_window_open);
            if visible != self.preview_visible_sent {
                self.preview_visible_sent = visible;
                stream.set_preview_visible(visible);
            }
        }
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        // Refresh tray menu labels whenever the loaded strings change.
        // The language code is set before its download finishes, so
        // comparing codes (the old check) never fired and the menu
        // stayed in English; the generation also covers the download
        // landing and cache loads.
        if self.tray_labels_generation != self.i18n.generation {
            self.tray_labels_generation = self.i18n.generation;
            if let Some(tray) = &self.tray {
                tray.set_labels(
                    self.i18n.t("Open Camera Link"),
                    self.i18n.t("Quit Camera Link"),
                );
            }
        }
        // The tray handler already restored/quit from outside the UI
        // loop; this only resyncs app state.
        if !self.hidden_flag.load(std::sync::atomic::Ordering::Relaxed) {
            self.hidden = false;
        }
        let actions = self
            .tray
            .as_ref()
            .map(|tray| tray.drain())
            .unwrap_or_default();
        for action in actions {
            match action {
                tray::TrayAction::Show => {
                    self.hidden = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    link_core::log("window restored from system tray");
                }
            }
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
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Some(gl) = gl {
            self.video.destroy(gl);
        }
        // Ensure background ADB/OBS/audio threads never keep the process alive
        // in Task Manager after the window is closed.
        terminate_process();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // eframe reapplies the OS theme; pin ours every frame.
        ctx.set_theme(egui::Theme::Dark);
        self.poll_tray(ctx);
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.keep_in_tray && self.tray.is_some() {
                // Hide to the system tray instead of quitting: stream,
                // OBS feed and audio keep running, preview decode pauses
                // (poll_session sees `hidden`). Quit lives in the tray
                // right-click menu.
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.hidden = true;
                self.hidden_flag
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                link_core::log("window hidden to system tray");
            } else {
                arm_exit_watchdog();
            }
        }
        if self.show_window_on_first_frame {
            // `--minimized` without a tray: never stay invisible.
            self.show_window_on_first_frame = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        self.i18n.poll();
        self.poll_obs_plugin();
        self.poll_connect();
        self.poll_vcam();
        self.poll_adb_download();
        self.poll_auto_connect();
        self.poll_pairing_notice(ctx);
        self.check_update();
        self.poll_update();
        self.poll_session(ctx);
        // Mirror UI state for the auto-connect supervisor: background
        // means hidden in the tray or minimized; busy means a session
        // exists or a manual connect is in flight.
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        self.auto_shared.mirror_ui(
            self.hidden || minimized,
            self.phase != Phase::Idle
                || self.adb_rx.is_some()
                || self.connect_rx.is_some()
                || self.stream.is_some(),
            auto_connect::AutoSettings {
                audio_enabled: self.audio_enabled,
                quality: self.quality,
                virtual_webcam: self.virtual_webcam,
            },
        );
        // Repaint policy: preview frames and worker events wake the UI
        // themselves (request_repaint from the worker), so no continuous
        // repaint while streaming. Connecting animates; idle and hidden
        // states tick slowly. This was a full CPU core at 4K before.
        if self.hidden {
            ctx.request_repaint_after(Duration::from_millis(500));
        } else if self.phase == Phase::Connecting || self.adb_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.phase == Phase::Streaming {
            ctx.request_repaint_after(Duration::from_millis(500));
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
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
                        self.video.draw(ui);
                    });
                return;
            }
        }
        if self.video_window_open {
            let video = self.video.clone();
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
                            if video.has_frame() {
                                video.draw(ui);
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
            ui.painter().circle_stroke(
                mark.center(),
                10.0,
                egui::Stroke::new(2.0_f32, theme::PRIMARY),
            );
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
                let busy = self.phase == Phase::Connecting || self.adb_rx.is_some();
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
                        1.0_f32,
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
            .stroke(egui::Stroke::new(1.0_f32, theme::OUTLINE_VARIANT))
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
                            egui::Stroke::new(1.0_f32, theme::PRIMARY.gamma_multiply(0.4 * anim))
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
                            "The desktop app owns the ADB connection and passes video and audio to the plugin over a local socket: app and OBS never fight over the phone.",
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
                    if let Ok(bind_error) = self.obs.bind_error.lock() {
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
                    ui.label(self.i18n.t("No live video yet. Connect your phone, open Camera -> LIVE -> USB (ADB), then start transmission."));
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
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(self.i18n.t("Stream quality")).size(16.5));
                        let current = match self.quality {
                            stream::StreamQuality::Saver => "Data saver",
                            stream::StreamQuality::Balanced => "Balanced (recommended)",
                            stream::StreamQuality::High => "High",
                        };
                        egui::ComboBox::from_id_salt("stream-quality")
                            .selected_text(egui::RichText::new(self.i18n.t(current)).size(16.5))
                            .width(260.0)
                            .show_ui(ui, |ui| {
                                for (quality, label) in [
                                    (stream::StreamQuality::Saver, "Data saver"),
                                    (stream::StreamQuality::Balanced, "Balanced (recommended)"),
                                    (stream::StreamQuality::High, "High"),
                                ] {
                                    if ui
                                        .selectable_label(
                                            self.quality == quality,
                                            egui::RichText::new(self.i18n.t(label)).size(16.5),
                                        )
                                        .clicked()
                                        && self.quality != quality
                                    {
                                        self.quality = quality;
                                        config::set(
                                            "stream_quality",
                                            serde_json::Value::String(
                                                quality.as_config().to_string(),
                                            ),
                                        );
                                        if let Some(stream) = &self.stream {
                                            stream.set_quality(quality);
                                        }
                                    }
                                }
                            });
                    });
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(self.i18n.t(
                            "Encoder bitrate sent to the phone for the current format. Balanced matches the recommended bitrate for the resolution and frame rate; High uses more USB bandwidth for a cleaner picture.",
                        ))
                        .color(theme::ON_SURFACE_VARIANT)
                        .size(15.0),
                    );
                    ui.add_space(14.0);
                    let mut keep_in_tray = self.keep_in_tray;
                    if ui
                        .checkbox(
                            &mut keep_in_tray,
                            egui::RichText::new(
                                self.i18n
                                    .t("Keep running in the system tray when the window is closed"),
                            )
                            .size(16.5),
                        )
                        .changed()
                    {
                        self.keep_in_tray = keep_in_tray;
                        config::set_keep_in_tray(keep_in_tray);
                    }
                    ui.label(
                        egui::RichText::new(self.i18n.t(
                            "The stream, OBS feed and audio keep running in the background. Right-click the tray icon to open Camera Link again or quit it for real.",
                        ))
                        .color(theme::ON_SURFACE_VARIANT)
                        .size(15.0),
                    );
                    if self.tray.is_none() {
                        ui.add_space(6.0);
                        ui.colored_label(
                            theme::WARNING,
                            self.i18n.t(
                                "System tray unavailable on this system: closing the window quits the app.",
                            ),
                        );
                    }
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(self.i18n.t("Open at startup")).size(16.5));
                        let current = match self.startup_mode {
                            startup::StartupMode::Off => "Off",
                            startup::StartupMode::Normal => "Normal",
                            startup::StartupMode::Minimized => "Minimized to tray",
                        };
                        egui::ComboBox::from_id_salt("open-at-startup")
                            .selected_text(egui::RichText::new(self.i18n.t(current)).size(16.5))
                            .width(260.0)
                            .show_ui(ui, |ui| {
                                for (mode, label) in [
                                    (startup::StartupMode::Off, "Off"),
                                    (startup::StartupMode::Normal, "Normal"),
                                    (startup::StartupMode::Minimized, "Minimized to tray"),
                                ] {
                                    if ui
                                        .selectable_label(
                                            self.startup_mode == mode,
                                            egui::RichText::new(self.i18n.t(label)).size(16.5),
                                        )
                                        .clicked()
                                        && self.startup_mode != mode
                                    {
                                        // Register first (with read-back
                                        // verification); persist only on
                                        // success, otherwise keep the old
                                        // selection and show the error.
                                        match startup::apply(mode) {
                                            Ok(()) => {
                                                self.startup_mode = mode;
                                                self.startup_error = None;
                                                config::set(
                                                    "open_at_startup",
                                                    serde_json::Value::String(
                                                        mode.as_config().to_string(),
                                                    ),
                                                );
                                            }
                                            Err(error) => {
                                                self.startup_error = Some(
                                                    self.i18n
                                                        .t("Could not update the startup setting: {}")
                                                        .replacen("{}", &error, 1),
                                                );
                                            }
                                        }
                                    }
                                }
                            });
                    });
                    ui.label(
                        egui::RichText::new(self.i18n.t(
                            "Start Camera Link automatically when you sign in. Minimized starts hidden in the system tray; if the tray is unavailable the window is shown.",
                        ))
                        .color(theme::ON_SURFACE_VARIANT)
                        .size(15.0),
                    );
                    if let Some(error) = &self.startup_error {
                        ui.add_space(6.0);
                        ui.colored_label(theme::ERROR, error);
                    }
                    ui.add_space(14.0);
                    let mut auto_connect = self.auto_connect;
                    if ui
                        .checkbox(
                            &mut auto_connect,
                            egui::RichText::new(
                                self.i18n.t("Auto-connect via ADB in the background"),
                            )
                            .size(16.5),
                        )
                        .changed()
                    {
                        self.auto_connect = auto_connect;
                        config::set("auto_connect", auto_connect.into());
                        self.auto_shared.set_enabled(auto_connect);
                    }
                    ui.label(
                        egui::RichText::new(self.i18n.t(
                            "While the window is minimized or hidden in the tray and no phone is connected, Camera Link silently tries to connect via ADB every 15 seconds, using the trusted pairing token when paired. Failures are not shown, except a pairing rejection, which stops the retries and is shown when the window is opened.",
                        ))
                        .color(theme::ON_SURFACE_VARIANT)
                        .size(15.0),
                    );
                    ui.add_space(14.0);
                    ui.label(
                        egui::RichText::new(self.i18n.t("USB pairing"))
                            .strong()
                            .size(16.5),
                    );
                    ui.label(
                        egui::RichText::new(self.i18n.t(if self.paired {
                            "This computer is paired with the phone: USB connections use the trusted token, no code needed."
                        } else {
                            "This computer is not paired yet: enter the 6-digit code shown on the phone in LIVE USB (ADB) mode on the Devices screen."
                        }))
                        .color(theme::ON_SURFACE_VARIANT)
                        .size(15.0),
                    );
                    ui.add_space(6.0);
                    if ui.button(self.i18n.t("Forget pairing")).clicked() {
                        // Deletes the trusted token and the device
                        // id together: the next pairing is a new
                        // device and needs the code again.
                        config::forget_pairing();
                        self.paired = false;
                        self.usb_code.clear();
                        self.auto_shared.clear_pairing_block();
                        self.pairing_notice = Some(
                            self.i18n
                                .t("Pairing forgotten. Enter the code shown on the phone on the next USB connection.")
                                .into(),
                        );
                    }
                    ui.label(
                        egui::RichText::new(self.i18n.t(
                            "Forget pairing deletes the trusted token and this computer's device id. The next USB connection needs the 6-digit code shown on the phone again.",
                        ))
                        .color(theme::ON_SURFACE_VARIANT)
                        .size(15.0),
                    );
                    if let Some(notice) = &self.pairing_notice {
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(notice)
                                .color(theme::ON_SURFACE_VARIANT)
                                .size(15.0),
                        );
                    }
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
            egui::Stroke::new(1.0_f32, theme::OUTLINE_VARIANT),
            egui::StrokeKind::Inside,
        );
        let active_anim = self.phase == Phase::Connecting || self.adb_rx.is_some();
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
                    if active_anim { 2.8_f32 } else { 2.0_f32 },
                    color.gamma_multiply(base_alpha + pulse * 0.55),
                ),
            );
        }
        // Rotating orbital highlight while connecting.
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
                "USB live view | ADB | video + audio"
            }),
            egui::FontId::proportional(15.5),
            theme::ON_SURFACE_VARIANT,
        );
        ui.add_space(12.0);

        // Status banner with animated activity indicator when working.
        egui::Frame::new()
            .fill(theme::SURFACE_CONTAINER)
            .stroke(egui::Stroke::new(1.0_f32, theme::OUTLINE_VARIANT))
            .corner_radius(egui::CornerRadius::same(14))
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let busy = self.phase == Phase::Connecting || self.adb_rx.is_some();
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
                if self.phase == Phase::Connecting || self.adb_rx.is_some() {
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
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    theme::ERROR.gamma_multiply(0.45),
                ))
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
            if self.video.has_frame() {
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
                            |ui| self.video.draw(ui),
                        );
                    });
            } else {
                theme::card(ui, |ui| {
                    ui.label(self.i18n.t("Connected - waiting for the first frame. On the phone, open LIVE and start USB transmission."));
                    let config = if self.stats.frame_size.0 > 0 {
                        "OK"
                    } else {
                        "-"
                    };
                    ui.label(
                        self.i18n
                            .t("Video config: {} | frames received {} | decode errors {}")
                            .replacen("{}", config, 1)
                            .replacen("{}", &self.stats.frames_received.to_string(), 1)
                            .replacen("{}", &self.stats.decode_errors.to_string(), 1),
                    );
                });
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    self.i18n
                        .t("{} | {} | {}x{} | target {} FPS | received {:.0} FPS | preview {:.0} FPS | {} Mbps | {} frames")
                        .replacen("{}", &self.device_name, 1)
                        .replacen(
                            "{}",
                            self.i18n
                                .t(self.transport.map(TransportKind::label).unwrap_or("USB")),
                            1,
                        )
                        .replacen("{}", &self.stats.frame_size.0.to_string(), 1)
                        .replacen("{}", &self.stats.frame_size.1.to_string(), 1)
                        .replacen("{}", &self.stats.stream_fps.to_string(), 1)
                        .replacen("{:.0}", &format!("{:.0}", self.stats.received_fps), 1)
                        .replacen("{:.0}", &format!("{:.0}", self.stats.preview_fps), 1)
                        .replacen(
                            "{}",
                            &format!("{:.1}", self.stats.bitrate_bps / 1_000_000.0),
                            1,
                        )
                        .replacen("{}", &self.stats.frames_received.to_string(), 1),
                );
                self.audio_toggle_button(ui);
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
            if self.stats.decoded_size != (0, 0) && self.stats.decoded_size != self.stats.frame_size
            {
                ui.colored_label(
                        theme::WARNING,
                        self.i18n
                            .t("The phone announced {}x{} but sends {}x{} frames (rotation). The preview and virtual webcam correct the aspect ratio; if the picture is still stretched, restart Live on the phone.")
                            .replacen("{}", &self.stats.frame_size.0.to_string(), 1)
                            .replacen("{}", &self.stats.frame_size.1.to_string(), 1)
                            .replacen("{}", &self.stats.decoded_size.0.to_string(), 1)
                            .replacen("{}", &self.stats.decoded_size.1.to_string(), 1),
                    );
            }
            if let Some(error) = &self.audio_error {
                ui.colored_label(theme::WARNING, self.i18n.t(error));
            }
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
                                    .replacen("{}", &self.stats.frame_size.0.to_string(), 1)
                                    .replacen("{}", &self.stats.frame_size.1.to_string(), 1)
                                    .replacen(
                                        "{:.0}",
                                        &format!("{:.0}", self.stats.received_fps),
                                        1,
                                    ),
                            )
                            .color(theme::ON_SURFACE_VARIANT),
                        );
                    });
                    self.audio_toggle_button(ui);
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
             "Plug the phone into this computer and enable USB debugging in Android developer options. Accept the debugging prompt on the phone."),
            ("2", "Start LIVE on the phone",
             "Open Camera, choose LIVE, then USB (ADB). The first time, enter the 6-digit pairing code shown on the phone below; after that this computer is trusted."),
            ("3", "Watch here or in OBS",
             "Add the Camera Link source in OBS, or keep this window open for the preview. Phone audio plays here and in OBS; use the audio toggle to mute it."),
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
            let connect_label = if self.phase == Phase::Connecting || self.adb_rx.is_some() {
                "Connecting..."
            } else {
                "Connect via ADB"
            };
            if ui
                .add_enabled(
                    self.phase != Phase::Connecting
                        && self.phase != Phase::Streaming
                        && self.adb_rx.is_none(),
                    egui::Button::new(
                        egui::RichText::new(self.i18n.t(connect_label))
                            .strong()
                            .color(theme::ON_PRIMARY),
                    )
                    .fill(theme::PRIMARY)
                    .stroke(egui::Stroke::NONE)
                    .corner_radius(egui::CornerRadius::same(20))
                    .min_size(egui::vec2(200.0, 44.0)),
                )
                .clicked()
            {
                self.start_connect();
            }
            self.audio_toggle_button(ui);
        });
        ui.add_space(10.0);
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
                        egui::RichText::new(self.i18n.t("ADB connection")).strong(),
                    );
                    ui.label(
                        egui::RichText::new(
                            self.i18n
                                .t("If ADB is not installed, Camera Link downloads Android platform-tools automatically. On the phone, enable USB debugging and start LIVE in USB (ADB) mode."),
                        )
                        .color(theme::ON_SURFACE_VARIANT),
                    );
                });
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(self.i18n.t("USB pairing code"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.usb_code)
                        .id(egui::Id::new("usb-pairing-code"))
                        .desired_width(90.0),
                );
            });
            if self.focus_usb_code {
                self.focus_usb_code = false;
                ui.memory_mut(|memory| {
                    memory.request_focus(egui::Id::new("usb-pairing-code"));
                });
            }
            ui.label(
                egui::RichText::new(self.i18n.t(if self.paired {
                    "This computer is paired: leave the code empty to connect with the trusted token, or enter a new code to pair again."
                } else {
                    "First time with this phone? Enter the 6-digit code shown on the phone in LIVE USB (ADB) mode. Older phones connect without a code."
                }))
                .color(theme::ON_SURFACE_VARIANT),
            );
        });
        ui.add_space(12.0);
        theme::card(ui, |ui| {
            ui.label(egui::RichText::new(self.i18n.t("Wi-Fi connection")).strong());
            ui.label(
                egui::RichText::new(self.i18n.t(
                    "On the phone open LIVE, choose Wi-Fi and start transmission. Enter the IP address and the 6-digit pairing code shown there. No ADB pairing needed.",
                ))
                .color(theme::ON_SURFACE_VARIANT),
            );
            ui.horizontal(|ui| {
                ui.label(self.i18n.t("Phone IP"));
                ui.add(egui::TextEdit::singleline(&mut self.wifi_host).desired_width(150.0));
                ui.label(self.i18n.t("Port"));
                ui.add(egui::TextEdit::singleline(&mut self.wifi_port).desired_width(70.0));
                ui.label(self.i18n.t("Pairing code"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.wifi_code)
                        .id(egui::Id::new("wifi-pairing-code"))
                        .desired_width(90.0),
                );
            });
            if self.focus_wifi_code {
                self.focus_wifi_code = false;
                ui.memory_mut(|memory| {
                    memory.request_focus(egui::Id::new("wifi-pairing-code"));
                });
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        self.phase != Phase::Connecting && self.phase != Phase::Streaming,
                        egui::Button::new(self.i18n.t("Connect via Wi-Fi")),
                    )
                    .clicked()
                {
                    self.connect_wifi();
                }
                if ui.button(self.i18n.t("Save connection")).clicked() {
                    self.save_current_wifi();
                }
            });
            if let Some(notice) = &self.wifi_notice {
                ui.label(egui::RichText::new(notice).color(theme::ON_SURFACE_VARIANT));
            }
            if !self.recent_wifi.is_empty() {
                ui.add_space(8.0);
                ui.label(egui::RichText::new(self.i18n.t("Recent Wi-Fi connections")).strong());
                // Clone: rows mutate self (fill/delete) while iterating.
                let recent = self.recent_wifi.clone();
                for entry in &recent {
                    ui.horizontal(|ui| {
                        if ui
                            .button(format!("{}:{}", entry.host, entry.port))
                            .clicked()
                        {
                            // Fill host+port only; the pairing code
                            // changes every session, so it is cleared
                            // and focused for the user to type.
                            self.wifi_host = entry.host.clone();
                            self.wifi_port = entry.port.to_string();
                            self.wifi_code.clear();
                            self.focus_wifi_code = true;
                            self.error = None;
                            self.wifi_notice = Some(
                                self.i18n
                                    .t("Enter the pairing code shown on the phone, then connect.")
                                    .into(),
                            );
                        }
                        if ui.button(self.i18n.t("Remove")).clicked() {
                            self.recent_wifi = config::forget_wifi(&entry.host, entry.port);
                        }
                    });
                }
                ui.label(
                    egui::RichText::new(
                        self.i18n
                            .t("Only the IP address and port are saved, never the pairing code."),
                    )
                    .color(theme::ON_SURFACE_VARIANT)
                    .small(),
                );
            }
            self.virtual_webcam_toggle(ui);
        });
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

impl App {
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

/// Release asset for this build's OS *and* architecture. The macOS and
/// Windows assets used to be hardcoded to arm64/x64 respectively, so an
/// Intel Mac build asked the release for the Apple Silicon plugin.
fn obs_plugin_asset_for(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("windows", "aarch64") => "camera-link-obs-windows-arm64.dll",
        ("windows", _) => "camera-link-obs-windows-x64.dll",
        ("macos", "aarch64") => "camera-link-obs-macos-arm64.dylib",
        ("macos", _) => "camera-link-obs-macos-x64.dylib",
        _ => "camera-link-obs-linux-x64.so",
    }
}

fn obs_plugin_asset() -> &'static str {
    obs_plugin_asset_for(std::env::consts::OS, std::env::consts::ARCH)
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

/// Writes the bundle Info.plist OBS needs to load the plugin, clears the
/// quarantine flag the download may carry, and ad-hoc signs the bundle so
/// Gatekeeper/library validation accept it. Without an Apple Developer ID
/// this cannot be notarized; ad-hoc signing plus no quarantine is the best
/// possible for a locally installed plugin.
#[cfg(target_os = "macos")]
fn finish_macos_plugin_bundle(macos_dir: &std::path::Path) -> Result<(), String> {
    let contents = macos_dir
        .parent()
        .ok_or_else(|| "Invalid OBS plugin bundle path".to_string())?;
    let plist = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
        "<plist version=\"1.0\">\n<dict>\n",
        "<key>CFBundleExecutable</key><string>camera-link</string>\n",
        "<key>CFBundleIdentifier</key><string>it.frafol.camera-link.obs</string>\n",
        "<key>CFBundleName</key><string>camera-link</string>\n",
        "<key>CFBundlePackageType</key><string>BNDL</string>\n",
        "<key>CFBundleShortVersionString</key><string>",
    );
    let plist = format!(
        "{plist}{}</string>\n</dict>\n</plist>\n",
        env!("CARGO_PKG_VERSION")
    );
    std::fs::write(contents.join("Info.plist"), plist).map_err(|e| e.to_string())?;
    let bundle = contents
        .parent()
        .ok_or_else(|| "Invalid OBS plugin bundle path".to_string())?;
    // Best effort: xattr/codesign ship with macOS, but a failure here must
    // not undo an otherwise verified install.
    let _ = std::process::Command::new("xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(bundle)
        .status();
    let _ = std::process::Command::new("codesign")
        .args(["--force", "--deep", "--sign", "-"])
        .arg(bundle)
        .status();
    Ok(())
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
    // OBS on macOS loads .plugin bundles: the executable inside
    // Contents/MacOS must match CFBundleExecutable in Contents/Info.plist,
    // so install as plain "camera-link", not the release asset name.
    #[cfg(target_os = "macos")]
    let target = dir.join("camera-link");
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let target = dir.join(asset);
    std::fs::write(&target, &bytes).map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    finish_macos_plugin_bundle(&dir)?;
    Ok(i18n
        .t("OBS plugin installed and SHA-256 verified: {}. Restart OBS, then add Sources -> + -> Camera Link.")
        .replacen("{}", &target.display().to_string(), 1))
}

impl App {
    fn poll_adb_download(&mut self) {
        if let Some(rx) = &self.adb_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.adb_rx = None;
                    match result {
                        Ok(adb_path) => {
                            adb::set_adb_path(adb_path);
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

#[cfg(test)]
mod obs_asset_tests {
    use super::obs_plugin_asset_for;

    #[test]
    fn plugin_asset_matches_os_and_arch() {
        assert_eq!(
            obs_plugin_asset_for("macos", "aarch64"),
            "camera-link-obs-macos-arm64.dylib"
        );
        assert_eq!(
            obs_plugin_asset_for("macos", "x86_64"),
            "camera-link-obs-macos-x64.dylib"
        );
        assert_eq!(
            obs_plugin_asset_for("windows", "aarch64"),
            "camera-link-obs-windows-arm64.dll"
        );
        assert_eq!(
            obs_plugin_asset_for("windows", "x86_64"),
            "camera-link-obs-windows-x64.dll"
        );
        assert_eq!(
            obs_plugin_asset_for("linux", "x86_64"),
            "camera-link-obs-linux-x64.so"
        );
    }
}
