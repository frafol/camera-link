//! System tray icon (the small icon near the clock / Wi-Fi indicators).
//!
//! Closing the window hides the app to the tray when the Settings toggle
//! is on: the stream, OBS feed and audio keep running, only the preview
//! decode pauses. Right-click opens the menu (Open / Quit); left click
//! or double click restores the window. Quit is the real exit.
//!
//! Tray actions are handled in the event handler itself, not polled
//! from the UI update: while the window is hidden the OS delivers no
//! paint messages, so eframe never runs `update()` and anything queued
//! for it (the old design) sits there forever — Open and Quit looked
//! dead and the app could only be killed from Task Manager. Quit
//! therefore terminates the process directly from the handler, and
//! Open restores the native window (ShowWindow on Windows) before
//! asking egui to repaint; the queued action only resyncs app state
//! once `update()` runs again.
//!
//! Backend notes: Windows and macOS use the native tray; Linux uses the
//! StatusNotifierItem (KSNI) D-Bus backend, which needs no GTK system
//! libraries but does need a panel that hosts StatusNotifier items
//! (KDE, GNOME with an extension, most others). When tray creation
//! fails, the app reports it and closing the window quits as before,
//! so the app can never become invisible with no way back.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
}

pub struct Tray {
    // Kept alive for the whole process: dropping it removes the icon.
    _icon: TrayIcon,
    actions: Receiver<TrayAction>,
}

impl Tray {
    /// Creates the tray icon. Must be called on the main thread with the
    /// event loop running (eframe creation callback).
    ///
    /// `native_window` is the platform window handle as an integer
    /// (HWND on Windows) captured at creation, used to restore the
    /// window while egui is not running. `hidden` mirrors the app's
    /// hidden-to-tray state. `on_quit` terminates the process and must
    /// not return.
    pub fn new(
        ctx: egui::Context,
        open_label: &str,
        quit_label: &str,
        native_window: Option<usize>,
        hidden: Arc<AtomicBool>,
        on_quit: fn() -> !,
    ) -> Result<Self, String> {
        let (tx, rx) = channel::<TrayAction>();
        let show: Arc<dyn Fn() + Send + Sync> = {
            let tx = tx.clone();
            let ctx = ctx.clone();
            let hidden = Arc::clone(&hidden);
            Arc::new(move || {
                hidden.store(false, Ordering::Relaxed);
                restore_native_window(native_window);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                let _ = tx.send(TrayAction::Show);
                ctx.request_repaint();
            })
        };
        let menu_show = Arc::clone(&show);
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            match event.id().as_ref() {
                "open" => menu_show(),
                "quit" => {
                    link_core::log("quit from system tray");
                    on_quit();
                }
                _ => {}
            }
        })));
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            let clicked = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if clicked {
                show();
            }
        }));
        let icon = TrayIconBuilder::new()
            .with_tooltip("Camera Link")
            .with_icon(tray_icon_image()?)
            .with_menu(Box::new(build_menu(open_label, quit_label)))
            // Left click restores the window; the menu is right-click.
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            _icon: icon,
            actions: rx,
        })
    }

    /// Rebuilds the menu with fresh labels after a language change.
    pub fn set_labels(&self, open_label: &str, quit_label: &str) {
        self._icon
            .set_menu(Some(Box::new(build_menu(open_label, quit_label))));
    }

    /// Drains every queued action (state resync only; the actions
    /// themselves already happened in the event handler).
    pub fn drain(&self) -> Vec<TrayAction> {
        let mut actions = Vec::new();
        while let Ok(action) = self.actions.try_recv() {
            actions.push(action);
        }
        actions
    }
}

/// Restores the native window without going through egui, whose update
/// loop does not run while the window is hidden. On Windows a hidden
/// window receives no WM_PAINT, so `request_repaint` alone can never
/// bring it back; ShowWindow makes it visible, paint messages resume,
/// and the queued viewport commands then apply as well.
fn restore_native_window(native_window: Option<usize>) {
    #[cfg(target_os = "windows")]
    {
        let Some(hwnd) = native_window.filter(|hwnd| *hwnd != 0) else {
            return;
        };
        #[link(name = "user32")]
        extern "system" {
            fn IsIconic(hwnd: *mut std::ffi::c_void) -> i32;
            fn ShowWindow(hwnd: *mut std::ffi::c_void, cmd: i32) -> i32;
            fn SetForegroundWindow(hwnd: *mut std::ffi::c_void) -> i32;
        }
        const SW_SHOW: i32 = 5;
        const SW_RESTORE: i32 = 9;
        let hwnd = hwnd as *mut std::ffi::c_void;
        // SAFETY: the handle was captured from eframe's own window at
        // creation and the window lives for the whole process.
        unsafe {
            let cmd = if IsIconic(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            ShowWindow(hwnd, cmd);
            SetForegroundWindow(hwnd);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = native_window;
    }
}

fn build_menu(open_label: &str, quit_label: &str) -> Menu {
    let menu = Menu::new();
    let _ = menu.append(&MenuItem::with_id("open", open_label, true, None));
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&MenuItem::with_id("quit", quit_label, true, None));
    menu
}

/// The app icon downscaled to 64x64 RGBA for the tray.
fn tray_icon_image() -> Result<tray_icon::Icon, String> {
    let data = eframe::icon_data::from_png_bytes(include_bytes!("../icons/icon.png"))
        .map_err(|error| error.to_string())?;
    let (width, height) = (data.width as usize, data.height as usize);
    let target = 64usize;
    let mut rgba = Vec::with_capacity(target * target * 4);
    for y in 0..target {
        for x in 0..target {
            let sx = x * width / target;
            let sy = y * height / target;
            let i = (sy * width + sx) * 4;
            rgba.extend_from_slice(&data.rgba[i..i + 4]);
        }
    }
    tray_icon::Icon::from_rgba(rgba, target as u32, target as u32)
        .map_err(|error| error.to_string())
}

// Keep the Sender import used on every platform configuration.
#[allow(dead_code)]
fn _assert_sender(_: &Sender<TrayAction>) {}
