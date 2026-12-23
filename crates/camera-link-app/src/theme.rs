//! Material You (Material 3) tonal theme for egui: dark scheme seeded from
//! the Camera app's accent, large corner radii, filled tonal buttons/cards.

use eframe::egui;

pub const PRIMARY: egui::Color32 = egui::Color32::from_rgb(0xA8, 0xC7, 0xFA);
pub const ON_PRIMARY: egui::Color32 = egui::Color32::from_rgb(0x0A, 0x30, 0x5F);
pub const SURFACE: egui::Color32 = egui::Color32::from_rgb(0x10, 0x10, 0x14);
pub const SURFACE_CONTAINER: egui::Color32 = egui::Color32::from_rgb(0x1C, 0x1C, 0x22);
pub const ON_SURFACE: egui::Color32 = egui::Color32::from_rgb(0xE3, 0xE2, 0xE9);
pub const ON_SURFACE_VARIANT: egui::Color32 = egui::Color32::from_rgb(0xC4, 0xC6, 0xD0);
pub const OUTLINE: egui::Color32 = egui::Color32::from_rgb(0x8E, 0x90, 0x99);
pub const ERROR: egui::Color32 = egui::Color32::from_rgb(0xF2, 0xB8, 0xB5);

pub fn apply(ctx: &egui::Context) {
    // Force the dark Material You scheme: following the OS theme made the
    // tonal surfaces unreadable on light-mode Windows.
    ctx.set_theme(egui::Theme::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = SURFACE;
    visuals.faint_bg_color = SURFACE_CONTAINER;
    visuals.extreme_bg_color = SURFACE;
    visuals.window_fill = SURFACE_CONTAINER;
    visuals.override_text_color = Some(ON_SURFACE);
    visuals.widgets.noninteractive.bg_fill = SURFACE_CONTAINER;
    visuals.widgets.inactive.bg_fill = SURFACE_CONTAINER;
    visuals.widgets.inactive.fg_stroke.color = ON_SURFACE;
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(0x34, 0x34, 0x40);
    visuals.widgets.hovered.fg_stroke.color = ON_SURFACE;
    // egui uses active.fg_stroke for .strong() text: it must stay readable
    // on dark surfaces, so keep it ON_SURFACE and darken the active fill.
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(0x3A, 0x4A, 0x66);
    visuals.widgets.active.fg_stroke.color = ON_SURFACE;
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
    style.spacing.item_spacing = egui::vec2(12.0, 10.0);
    style.spacing.button_padding = egui::vec2(20.0, 12.0);
    style.spacing.interact_size = egui::vec2(40.0, 40.0);
    style.spacing.combo_width = 220.0;
    // Readable type scale: nothing in the UI goes below 14pt.
    use egui::{FontFamily, FontId, TextStyle};
    style.text_styles = [
        (
            TextStyle::Heading,
            FontId::new(26.0, FontFamily::Proportional),
        ),
        (TextStyle::Body, FontId::new(16.5, FontFamily::Proportional)),
        (
            TextStyle::Button,
            FontId::new(16.5, FontFamily::Proportional),
        ),
        (
            TextStyle::Small,
            FontId::new(14.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Monospace,
            FontId::new(15.0, FontFamily::Monospace),
        ),
    ]
    .into();
    ctx.set_style(style);
}

/// A Material 3 filled card.
pub fn card<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(SURFACE_CONTAINER)
        .corner_radius(egui::CornerRadius::same(20))
        .inner_margin(egui::Margin::same(18))
        .show(ui, add_contents)
        .inner
}

/// A Material 3 filled button.
pub fn filled_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            egui::RichText::new(text)
                .color(ON_PRIMARY)
                .strong()
                .size(16.5),
        )
        .fill(PRIMARY)
        .corner_radius(egui::CornerRadius::same(20)),
    )
}
