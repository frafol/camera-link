//! Material You (Material 3) tonal theme for egui: dark scheme seeded from
//! the Camera app's accent, large corner radii, filled tonal buttons/cards.

use eframe::egui;

pub const PRIMARY: egui::Color32 = egui::Color32::from_rgb(0xA8, 0xC7, 0xFA);
pub const ON_PRIMARY: egui::Color32 = egui::Color32::from_rgb(0x0A, 0x30, 0x5F);
pub const SURFACE: egui::Color32 = egui::Color32::from_rgb(0x13, 0x13, 0x18);
pub const SURFACE_CONTAINER: egui::Color32 = egui::Color32::from_rgb(0x1E, 0x1F, 0x26);
pub const ON_SURFACE: egui::Color32 = egui::Color32::from_rgb(0xE3, 0xE2, 0xE9);
pub const ON_SURFACE_VARIANT: egui::Color32 = egui::Color32::from_rgb(0xC4, 0xC6, 0xD0);
pub const OUTLINE: egui::Color32 = egui::Color32::from_rgb(0x8E, 0x90, 0x99);
pub const ERROR: egui::Color32 = egui::Color32::from_rgb(0xF2, 0xB8, 0xB5);

pub fn apply(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = SURFACE;
    visuals.window_fill = SURFACE_CONTAINER;
    visuals.override_text_color = Some(ON_SURFACE);
    visuals.widgets.noninteractive.bg_fill = SURFACE_CONTAINER;
    visuals.widgets.inactive.bg_fill = SURFACE_CONTAINER;
    visuals.widgets.inactive.fg_stroke.color = ON_SURFACE;
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(0x2A, 0x2B, 0x34);
    visuals.widgets.active.bg_fill = PRIMARY;
    visuals.widgets.active.fg_stroke.color = ON_PRIMARY;
    visuals.selection.bg_fill = PRIMARY;
    visuals.selection.stroke.color = ON_PRIMARY;
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::same(14);
    }
    visuals.window_corner_radius = egui::CornerRadius::same(24);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(18.0, 10.0);
    ctx.set_style(style);
}

/// A Material 3 filled card.
pub fn card<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(SURFACE_CONTAINER)
        .corner_radius(egui::CornerRadius::same(20))
        .inner_margin(egui::Margin::same(16))
        .show(ui, add_contents)
        .inner
}

/// A Material 3 filled button.
pub fn filled_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(text).color(ON_PRIMARY).strong())
            .fill(PRIMARY)
            .corner_radius(egui::CornerRadius::same(20)),
    )
}
