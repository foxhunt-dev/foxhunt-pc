//! Obsidian & sunset-copper palette and zero-radius industrial styling
//! matching the classic FoxHunt / Yellowstone wgpu launcher visual language.

use egui::{Color32, CornerRadius, FontId, Margin, Stroke, Style, Visuals};

// Core surface palette
pub const BG_ROOT: Color32 = Color32::from_rgb(0x0c, 0x0d, 0x10);
pub const BG_CHROME: Color32 = Color32::from_rgb(0x10, 0x11, 0x15);
pub const BG_PANEL: Color32 = Color32::from_rgb(0x11, 0x12, 0x16);
pub const BG_CONTROL: Color32 = Color32::from_rgb(0x19, 0x1b, 0x20);
pub const BG_CONTROL_HOVER: Color32 = Color32::from_rgb(0x22, 0x25, 0x2c);
pub const BG_TRACK: Color32 = Color32::from_rgb(0x27, 0x27, 0x2e);

// Borders
pub const BORDER_CHROME: Color32 = Color32::from_rgb(0x28, 0x29, 0x2e);
pub const BORDER_PANEL: Color32 = Color32::from_rgb(0x24, 0x25, 0x2b);
pub const BORDER_CONTROL: Color32 = Color32::from_rgb(0x30, 0x31, 0x38);
pub const BORDER_HERO: Color32 = Color32::from_rgb(0x39, 0x2d, 0x2e);
pub const BORDER_DIVIDER: Color32 = Color32::from_rgb(0x27, 0x28, 0x2d);

// Text & accents
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xe5, 0xe5, 0xe8);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x85, 0x85, 0x8d);
pub const TEXT_FOOTER: Color32 = Color32::from_rgb(0x77, 0x77, 0x7e);
pub const TEXT_LOG: Color32 = Color32::from_rgb(0xa1, 0xa1, 0xaa);

pub const ACCENT: Color32 = Color32::from_rgb(0xe8, 0xa1, 0x6f);
pub const ACCENT_BAR: Color32 = Color32::from_rgb(0xe7, 0x86, 0x46);
pub const ACCENT_NAV_TEXT: Color32 = Color32::from_rgb(0xef, 0xb4, 0x8b);
pub const ACCENT_NAV_BG: Color32 = Color32::from_rgba_premultiplied(0x25, 0x17, 0x0f, 0xff);

pub const PRIMARY_BG: Color32 = Color32::from_rgb(0xe4, 0x8a, 0x4c);
pub const PRIMARY_BG_HOVER: Color32 = Color32::from_rgb(0xef, 0x9b, 0x5f);
pub const PRIMARY_BORDER: Color32 = Color32::from_rgb(0xef, 0xa2, 0x6c);
pub const PRIMARY_TEXT: Color32 = Color32::from_rgb(0x15, 0x10, 0x0d);

pub const FILL_START: Color32 = Color32::from_rgb(0xa7, 0x43, 0x28);
pub const FILL_END: Color32 = Color32::from_rgb(0xf4, 0xa3, 0x66);

pub const STATUS_OK: Color32 = Color32::from_rgb(0xa4, 0xbc, 0x91);
pub const STATUS_WARN: Color32 = Color32::from_rgb(0xe8, 0xa1, 0x6f);
pub const STATUS_ERR: Color32 = Color32::from_rgb(0xe0, 0x6c, 0x6c);
pub const AMD_RED: Color32 = Color32::from_rgb(0xe8, 0x5d, 0x52);
pub const NV_GREEN: Color32 = Color32::from_rgb(0x8c, 0xc8, 0x58);

pub fn apply(ctx: &egui::Context) {
    let mut style = Style::default();
    let mut v = Visuals::dark();

    v.window_fill = BG_ROOT;
    v.panel_fill = BG_ROOT;
    v.faint_bg_color = BG_PANEL;
    v.extreme_bg_color = BG_ROOT;
    v.override_text_color = Some(TEXT_PRIMARY);
    v.window_corner_radius = CornerRadius::ZERO;
    v.menu_corner_radius = CornerRadius::ZERO;
    v.window_stroke = Stroke::new(1.0, BORDER_PANEL);
    v.selection.bg_fill = ACCENT_NAV_BG;
    v.selection.stroke = Stroke::new(1.0, ACCENT_BAR);

    let set_widget = |w: &mut egui::style::WidgetVisuals, bg: Color32, border: Color32, fg: Color32| {
        w.bg_fill = bg;
        w.weak_bg_fill = bg;
        w.bg_stroke = Stroke::new(1.0, border);
        w.fg_stroke = Stroke::new(1.0, fg);
        w.corner_radius = CornerRadius::ZERO;
    };
    set_widget(&mut v.widgets.noninteractive, BG_PANEL, BORDER_PANEL, TEXT_PRIMARY);
    set_widget(&mut v.widgets.inactive, BG_CONTROL, BORDER_CONTROL, TEXT_PRIMARY);
    set_widget(&mut v.widgets.hovered, BG_CONTROL_HOVER, ACCENT, Color32::WHITE);
    set_widget(&mut v.widgets.active, BG_CONTROL_HOVER, PRIMARY_BORDER, Color32::WHITE);
    set_widget(&mut v.widgets.open, BG_CONTROL_HOVER, ACCENT_BAR, Color32::WHITE);

    style.visuals = v;
    style.spacing.item_spacing = egui::vec2(10.0, 10.0);
    style.spacing.button_padding = egui::vec2(14.0, 9.0);
    style.spacing.window_margin = Margin::same(0);
    style.spacing.combo_width = 250.0;
    ctx.set_style(style);
}

pub fn panel_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_PANEL)
        .stroke(Stroke::new(1.0, BORDER_PANEL))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::same(18))
}

pub fn small_mono(text: impl Into<String>, color: Color32) -> egui::RichText {
    egui::RichText::new(text)
        .font(FontId::monospace(11.0))
        .color(color)
}

pub fn label_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let btn = egui::Button::new(
        egui::RichText::new(text)
            .font(FontId::proportional(13.0))
            .color(TEXT_PRIMARY),
    )
    .fill(BG_CONTROL)
    .stroke(Stroke::new(1.0, BORDER_CONTROL))
    .corner_radius(CornerRadius::ZERO)
    .min_size(egui::vec2(0.0, 36.0));
    ui.add(btn)
}

pub fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let btn = egui::Button::new(
        egui::RichText::new(text)
            .font(FontId::proportional(13.5))
            .strong()
            .color(PRIMARY_TEXT),
    )
    .fill(PRIMARY_BG)
    .stroke(Stroke::new(1.0, PRIMARY_BORDER))
    .corner_radius(CornerRadius::ZERO)
    .min_size(egui::vec2(0.0, 38.0));
    let resp = ui.add(btn);
    if resp.hovered() {
        ui.painter().rect_filled(resp.rect, CornerRadius::ZERO, PRIMARY_BG_HOVER);
        ui.painter().rect_stroke(
            resp.rect,
            CornerRadius::ZERO,
            Stroke::new(1.0, PRIMARY_BORDER),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            resp.rect.center(),
            egui::Align2::CENTER_CENTER,
            text,
            FontId::proportional(13.5),
            PRIMARY_TEXT,
        );
    }
    resp
}

pub fn danger_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let btn = egui::Button::new(
        egui::RichText::new(text)
            .font(FontId::proportional(13.0))
            .strong()
            .color(Color32::WHITE),
    )
    .fill(Color32::from_rgb(0x9e, 0x2f, 0x2a))
    .stroke(Stroke::new(1.0, STATUS_ERR))
    .corner_radius(CornerRadius::ZERO)
    .min_size(egui::vec2(0.0, 38.0));
    ui.add(btn)
}

/// Draws the signature copper gradient progress bar (`#a74328` -> `#f4a366`).
pub fn progress_bar(ui: &mut egui::Ui, fraction: f32, height: f32) {
    let f = fraction.clamp(0.0, 1.0);
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::ZERO, BG_TRACK);
    if f > 0.0 {
        let fill_w = rect.width() * f;
        let steps = 24usize;
        for i in 0..steps {
            let t0 = i as f32 / steps as f32;
            let t1 = (i + 1) as f32 / steps as f32;
            let r = egui::Rect::from_min_max(
                egui::pos2(rect.left() + fill_w * t0, rect.top()),
                egui::pos2(rect.left() + fill_w * t1 + 0.5, rect.bottom()),
            );
            let tm = (t0 + t1) * 0.5;
            let col = lerp_color(FILL_START, FILL_END, tm);
            painter.rect_filled(r, CornerRadius::ZERO, col);
        }
    }
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8 };
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}
