//! Material You (Material 3) tonal theme for egui: dark scheme seeded from
//! the Camera app's accent, large corner radii, crisp borders, tonal cards.

use eframe::egui;

pub const PRIMARY: egui::Color32 = egui::Color32::from_rgb(0xA8, 0xC7, 0xFA);
pub const PRIMARY_CONTAINER: egui::Color32 = egui::Color32::from_rgb(0x1F, 0x33, 0x54);
pub const ON_PRIMARY: egui::Color32 = egui::Color32::from_rgb(0x0A, 0x30, 0x5F);
pub const SURFACE: egui::Color32 = egui::Color32::from_rgb(0x0E, 0x0F, 0x14);
pub const SURFACE_CONTAINER: egui::Color32 = egui::Color32::from_rgb(0x18, 0x1A, 0x22);
pub const SURFACE_CONTAINER_HIGH: egui::Color32 = egui::Color32::from_rgb(0x22, 0x25, 0x30);
pub const ON_SURFACE: egui::Color32 = egui::Color32::from_rgb(0xE6, 0xE7, 0xEF);
pub const ON_SURFACE_VARIANT: egui::Color32 = egui::Color32::from_rgb(0xB8, 0xBC, 0xCA);
pub const OUTLINE: egui::Color32 = egui::Color32::from_rgb(0x8E, 0x90, 0x99);
pub const OUTLINE_VARIANT: egui::Color32 = egui::Color32::from_rgb(0x2B, 0x2E, 0x3B);
pub const SUCCESS: egui::Color32 = egui::Color32::from_rgb(0x80, 0xE6, 0xA2);
pub const SUCCESS_CONTAINER: egui::Color32 = egui::Color32::from_rgb(0x15, 0x33, 0x24);
pub const WARNING: egui::Color32 = egui::Color32::from_rgb(0xFF, 0xD5, 0x80);
pub const ERROR: egui::Color32 = egui::Color32::from_rgb(0xF2, 0xB8, 0xB5);
pub const ERROR_CONTAINER: egui::Color32 = egui::Color32::from_rgb(0x36, 0x1B, 0x1E);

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
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, OUTLINE_VARIANT);
    visuals.widgets.inactive.bg_fill = SURFACE_CONTAINER_HIGH;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, OUTLINE_VARIANT);
    visuals.widgets.inactive.fg_stroke.color = ON_SURFACE;
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(0x2D, 0x31, 0x40);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, PRIMARY.gamma_multiply(0.5));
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
    ctx.set_style({
        let mut style = (*ctx.style()).clone();
        style.animation_time = 0.18;
        style.spacing.item_spacing = egui::vec2(12.0, 10.0);
        style.spacing.button_padding = egui::vec2(20.0, 11.0);
        style.spacing.interact_size = egui::vec2(40.0, 40.0);
        style.spacing.combo_width = 220.0;
        // Readable type scale: nothing in the UI goes below 14pt.
        use egui::{FontFamily, FontId, TextStyle};
        style.text_styles = [
            (
                TextStyle::Heading,
                FontId::new(26.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(16.0, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(16.0, FontFamily::Proportional),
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
        style
    });
    ctx.set_visuals(visuals);
}

/// A Material 3 filled card with subtle border for depth.
pub fn card<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(SURFACE_CONTAINER)
        .stroke(egui::Stroke::new(1.0, OUTLINE_VARIANT))
        .corner_radius(egui::CornerRadius::same(20))
        .inner_margin(egui::Margin::same(18))
        .show(ui, add_contents)
        .inner
}

/// A Material 3 filled primary pill button.
pub fn filled_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            egui::RichText::new(text)
                .color(ON_PRIMARY)
                .strong()
                .size(16.0),
        )
        .fill(PRIMARY)
        .stroke(egui::Stroke::NONE)
        .corner_radius(egui::CornerRadius::same(20)),
    )
}

/// A Material 3 secondary tonal pill button.
pub fn tonal_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            egui::RichText::new(text)
                .color(ON_SURFACE)
                .strong()
                .size(15.5),
        )
        .fill(SURFACE_CONTAINER_HIGH)
        .stroke(egui::Stroke::new(1.0, OUTLINE_VARIANT))
        .corner_radius(egui::CornerRadius::same(20)),
    )
}

/// A compact pill badge.
pub fn badge(ui: &mut egui::Ui, text: &str, bg: egui::Color32, fg: egui::Color32) {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(egui::CornerRadius::same(99))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).color(fg).size(13.5).strong());
        });
}

/// Circular tonal number badge for onboarding steps.
pub fn step_badge(ui: &mut egui::Ui, number: &str) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.circle_filled(rect.center(), 16.0, PRIMARY_CONTAINER);
    painter.circle_stroke(
        rect.center(),
        16.0,
        egui::Stroke::new(1.0, PRIMARY.gamma_multiply(0.4)),
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        number,
        egui::FontId::proportional(15.5),
        PRIMARY,
    );
}
