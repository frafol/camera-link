//! System tray icon (the small icon near the clock / Wi-Fi indicators).
//!
//! Closing the window hides the app to the tray when the Settings toggle
//! is on: the stream, OBS feed and audio keep running, only the preview
//! decode pauses. Right-click opens the menu (Open / Quit); left click
//! or double click restores the window. Quit is the real exit.
//!
//! Backend notes: Windows and macOS use the native tray; Linux uses the
//! StatusNotifierItem (KSNI) D-Bus backend, which needs no GTK system
//! libraries but does need a panel that hosts StatusNotifier items
//! (KDE, GNOME with an extension, most others). When tray creation
//! fails, the app reports it and closing the window quits as before,
//! so the app can never become invisible with no way back.

use std::sync::mpsc::{channel, Receiver, Sender};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub enum TrayAction {
    Show,
    Quit,
}

pub struct Tray {
    // Kept alive for the whole process: dropping it removes the icon.
    _icon: TrayIcon,
    actions: Receiver<TrayAction>,
}

impl Tray {
    /// Creates the tray icon. Must be called on the main thread with the
    /// event loop running (eframe creation callback). `ctx` wakes the UI
    /// when a tray event arrives while the window is hidden.
    pub fn new(ctx: egui::Context, open_label: &str, quit_label: &str) -> Result<Self, String> {
        let (tx, rx) = channel::<TrayAction>();
        let menu_tx = tx.clone();
        let menu_ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
            let action = match event.id().as_ref() {
                "open" => Some(TrayAction::Show),
                "quit" => Some(TrayAction::Quit),
                _ => None,
            };
            if let Some(action) = action {
                let _ = menu_tx.send(action);
                menu_ctx.request_repaint();
            }
        })));
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            let show = matches!(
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
            if show {
                let _ = tx.send(TrayAction::Show);
                ctx.request_repaint();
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

    pub fn poll(&self) -> Option<TrayAction> {
        self.actions.try_recv().ok()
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
