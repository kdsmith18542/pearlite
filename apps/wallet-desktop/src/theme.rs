//! The paper-and-ink palette, fonts and widget styling.
//!
//! The desktop wallet mirrors the website's editorial identity: paper
//! background, ink text, a thin rule colour for structure, teal for primary
//! actions and rose for destructive ones. Prose is serif, anything that must be
//! read character by character (addresses, hashes, amounts) is monospace.

use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontId, Margin, Rounding, Stroke,
    TextStyle,
};

/// Page background (#E4E6E1).
pub const PAPER: Color32 = Color32::from_rgb(0xE4, 0xE6, 0xE1);
/// Body ink (#1A2023).
pub const INK: Color32 = Color32::from_rgb(0x1A, 0x20, 0x23);
/// Secondary text (#55605F).
pub const MUTED: Color32 = Color32::from_rgb(0x55, 0x60, 0x5F);
/// Hairline rule (#C5CAC4).
pub const RULE: Color32 = Color32::from_rgb(0xC5, 0xCA, 0xC4);
/// Primary action and positive state (#1F6F78).
pub const TEAL: Color32 = Color32::from_rgb(0x1F, 0x6F, 0x78);
/// Destructive action and negative state (#9A4A6E).
pub const ROSE: Color32 = Color32::from_rgb(0x9A, 0x4A, 0x6E);

/// Slightly lighter than paper: text-field and card fill.
pub const FIELD: Color32 = Color32::from_rgb(0xEE, 0xF0, 0xEB);
/// Hover fill for interactive rows.
pub const HOVER: Color32 = Color32::from_rgb(0xDA, 0xDE, 0xD8);
/// Pressed fill.
pub const PRESSED: Color32 = Color32::from_rgb(0xCF, 0xD5, 0xCE);
/// Inset strip behind the status bar.
pub const STRIP: Color32 = Color32::from_rgb(0xD8, 0xDC, 0xD6);

/// Font files tried in order for prose. The first readable one is used; if none
/// exists egui's built-in font stays in place.
const SERIF_CANDIDATES: [&str; 2] = [
    "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf",
];
/// Same for the monospace face used for addresses, hashes and amounts.
const MONO_CANDIDATES: [&str; 2] = [
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
];

fn load_first(candidates: &[&str]) -> Option<Vec<u8>> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            return Some(bytes);
        }
    }
    None
}

/// Install fonts, palette and text styles on a context. Safe to call once at
/// startup; it never panics if a system font is missing.
pub fn install(ctx: &egui::Context) {
    install_fonts(ctx);

    let mut style = (*ctx.style()).clone();
    style.visuals = visuals();
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.menu_margin = Margin::same(8.0);
    style.spacing.interact_size = egui::vec2(40.0, 26.0);
    let _ = style
        .text_styles
        .insert(TextStyle::Heading, FontId::proportional(23.0));
    let _ = style
        .text_styles
        .insert(TextStyle::Body, FontId::proportional(15.0));
    let _ = style
        .text_styles
        .insert(TextStyle::Button, FontId::proportional(15.0));
    let _ = style
        .text_styles
        .insert(TextStyle::Small, FontId::proportional(12.0));
    let _ = style
        .text_styles
        .insert(TextStyle::Monospace, FontId::monospace(13.0));
    ctx.set_style(style);
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    if let Some(bytes) = load_first(&SERIF_CANDIDATES) {
        let name = "pearlite-serif".to_string();
        let _ = fonts
            .font_data
            .insert(name.clone(), FontData::from_owned(bytes));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, name);
    }
    if let Some(bytes) = load_first(&MONO_CANDIDATES) {
        let name = "pearlite-mono".to_string();
        let _ = fonts
            .font_data
            .insert(name.clone(), FontData::from_owned(bytes));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, name);
    }
    ctx.set_fonts(fonts);
}

fn visuals() -> egui::Visuals {
    let mut visuals = egui::Visuals::light();
    visuals.dark_mode = false;
    visuals.override_text_color = Some(INK);
    visuals.panel_fill = PAPER;
    visuals.window_fill = PAPER;
    visuals.window_stroke = Stroke::new(1.0_f32, RULE);
    visuals.extreme_bg_color = FIELD;
    visuals.faint_bg_color = FIELD;
    visuals.code_bg_color = FIELD;
    visuals.hyperlink_color = TEAL;
    visuals.warn_fg_color = ROSE;
    visuals.error_fg_color = ROSE;
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0x1F, 0x6F, 0x78, 70);
    visuals.selection.stroke = Stroke::new(1.0_f32, INK);
    visuals.widgets.noninteractive.bg_fill = PAPER;
    visuals.widgets.noninteractive.weak_bg_fill = PAPER;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, RULE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, INK);
    visuals.widgets.inactive.bg_fill = FIELD;
    visuals.widgets.inactive.weak_bg_fill = FIELD;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, RULE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, INK);
    visuals.widgets.hovered.bg_fill = HOVER;
    visuals.widgets.hovered.weak_bg_fill = HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, TEAL);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, INK);
    visuals.widgets.active.bg_fill = PRESSED;
    visuals.widgets.active.weak_bg_fill = PRESSED;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, TEAL);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, INK);
    visuals.widgets.open.bg_fill = PRESSED;
    visuals.widgets.open.weak_bg_fill = PRESSED;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, TEAL);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, INK);
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.rounding = Rounding::same(4.0);
    }
    visuals
}

/// Page frame for the content pane.
pub fn page_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(PAPER)
        .inner_margin(Margin::symmetric(28.0, 22.0))
}

/// Card for a group of related controls.
pub fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(FIELD)
        .rounding(Rounding::same(4.0))
        .stroke(Stroke::new(1.0_f32, RULE))
        .inner_margin(Margin::symmetric(16.0, 14.0))
}

/// Screen title in serif, with the rule underneath.
pub fn screen_title(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(egui::RichText::new(title).size(26.0).color(INK));
    if !subtitle.is_empty() {
        ui.add_space(2.0);
        ui.label(egui::RichText::new(subtitle).size(13.0).color(MUTED));
    }
    ui.add_space(10.0);
    ui.separator();
    ui.add_space(6.0);
}

/// Small secondary line.
pub fn muted(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(13.0).color(MUTED));
}

/// Section label inside a card.
pub fn label_caps(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text.to_uppercase())
            .size(11.0)
            .color(MUTED)
            .strong(),
    );
}

/// Badge such as TESTNET or ONLINE.
pub fn badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::none()
        .fill(bg)
        .rounding(Rounding::same(3.0))
        .inner_margin(Margin::symmetric(7.0, 2.0))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(text.to_uppercase())
                    .size(11.0)
                    .color(fg)
                    .strong(),
            );
        });
}

/// Filled primary action (teal).
pub fn primary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(label).color(PAPER).strong())
            .fill(TEAL)
            .stroke(Stroke::new(1.0_f32, TEAL))
            .min_size(egui::vec2(0.0, 30.0)),
    )
}

/// Filled destructive action (rose).
pub fn danger_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(label).color(PAPER).strong())
            .fill(ROSE)
            .stroke(Stroke::new(1.0_f32, ROSE))
            .min_size(egui::vec2(0.0, 30.0)),
    )
}

/// Quiet action: outlined, paper fill.
pub fn quiet_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(label).color(INK))
            .fill(PAPER)
            .stroke(Stroke::new(1.0_f32, RULE))
            .min_size(egui::vec2(0.0, 28.0)),
    )
}

/// Single-line text field with the paper look.
pub fn text_field(ui: &mut egui::Ui, text: &mut String, hint: &str, width: f32) -> egui::Response {
    ui.add(
        egui::TextEdit::singleline(text)
            .desired_width(width)
            .hint_text(hint)
            .font(TextStyle::Monospace),
    )
}

/// Multi-line text area, monospace (used for the seed list).
pub fn text_area(ui: &mut egui::Ui, text: &mut String, width: f32, rows: usize) {
    ui.add(
        egui::TextEdit::multiline(text)
            .desired_width(width)
            .desired_rows(rows)
            .font(TextStyle::Monospace),
    );
}

/// Error line in rose.
pub fn error_line(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(13.0).color(ROSE));
}

/// Success line in teal.
pub fn success_line(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(13.0).color(TEAL));
}
