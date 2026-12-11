use std::time::Instant;

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Shadow, Stroke, TextStyle};
use fixtester_desktop::model::templates::ThemeId;

#[derive(Debug, Clone, Copy)]
pub(super) struct Palette {
    pub bg: Color32,
    pub surface: Color32,
    pub surface_elevated: Color32,
    pub surface_recessed: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_bright: Color32,
    pub accent_fill: Color32,
    pub buy: Color32,
    pub buy_fill: Color32,
    pub sell: Color32,
    pub sell_bright: Color32,
    pub sell_fill: Color32,
    pub warn: Color32,
    pub warn_fill: Color32,
    pub rx: Color32,
    pub rx_fill: Color32,
}

impl Palette {
    pub const fn for_theme(theme: ThemeId) -> Self {
        match theme {
            ThemeId::MatteEmerald => Self::MATTE_EMERALD,
            ThemeId::MatrixNeon => Self::MATRIX_NEON,
            ThemeId::BloombergCarbon => Self::BLOOMBERG_CARBON,
            ThemeId::TokyoMidnight => Self::TOKYO_MIDNIGHT,
            ThemeId::CrimsonTape => Self::CRIMSON_TAPE,
        }
    }

    /// Deep matte charcoal-black with crisp trading emerald green.
    pub const MATTE_EMERALD: Self = Self {
        bg: Color32::from_rgb(12, 14, 15),
        surface: Color32::from_rgb(19, 22, 24),
        surface_elevated: Color32::from_rgb(26, 31, 33),
        surface_recessed: Color32::from_rgb(9, 11, 12),
        border: Color32::from_rgb(36, 43, 45),
        border_strong: Color32::from_rgb(48, 66, 58),
        text: Color32::from_rgb(236, 242, 239),
        muted: Color32::from_rgb(134, 149, 142),
        accent: Color32::from_rgb(16, 185, 129),
        accent_bright: Color32::from_rgb(52, 211, 153),
        accent_fill: Color32::from_rgb(13, 44, 34),
        buy: Color32::from_rgb(34, 197, 94),
        buy_fill: Color32::from_rgb(13, 45, 27),
        sell: Color32::from_rgb(239, 68, 68),
        sell_bright: Color32::from_rgb(248, 113, 113),
        sell_fill: Color32::from_rgb(48, 19, 22),
        warn: Color32::from_rgb(245, 158, 11),
        warn_fill: Color32::from_rgb(46, 33, 13),
        rx: Color32::from_rgb(45, 212, 191),
        rx_fill: Color32::from_rgb(13, 42, 40),
    };

    /// Pitch matte obsidian with luminous matrix phosphor green.
    pub const MATRIX_NEON: Self = Self {
        bg: Color32::from_rgb(7, 9, 9),
        surface: Color32::from_rgb(13, 17, 16),
        surface_elevated: Color32::from_rgb(20, 27, 25),
        surface_recessed: Color32::from_rgb(5, 7, 7),
        border: Color32::from_rgb(28, 44, 36),
        border_strong: Color32::from_rgb(36, 78, 54),
        text: Color32::from_rgb(228, 247, 234),
        muted: Color32::from_rgb(112, 142, 124),
        accent: Color32::from_rgb(0, 230, 118),
        accent_bright: Color32::from_rgb(105, 240, 174),
        accent_fill: Color32::from_rgb(9, 44, 26),
        buy: Color32::from_rgb(0, 230, 118),
        buy_fill: Color32::from_rgb(9, 44, 26),
        sell: Color32::from_rgb(255, 82, 82),
        sell_bright: Color32::from_rgb(255, 122, 122),
        sell_fill: Color32::from_rgb(52, 16, 18),
        warn: Color32::from_rgb(255, 215, 64),
        warn_fill: Color32::from_rgb(48, 38, 12),
        rx: Color32::from_rgb(24, 255, 255),
        rx_fill: Color32::from_rgb(10, 42, 46),
    };

    /// Matte carbon with iconic terminal amber accent and vivid buy/sell semantics.
    pub const BLOOMBERG_CARBON: Self = Self {
        bg: Color32::from_rgb(12, 13, 15),
        surface: Color32::from_rgb(20, 22, 26),
        surface_elevated: Color32::from_rgb(28, 31, 36),
        surface_recessed: Color32::from_rgb(9, 10, 12),
        border: Color32::from_rgb(42, 46, 52),
        border_strong: Color32::from_rgb(84, 62, 32),
        text: Color32::from_rgb(240, 240, 242),
        muted: Color32::from_rgb(144, 149, 158),
        accent: Color32::from_rgb(255, 159, 28),
        accent_bright: Color32::from_rgb(255, 191, 105),
        accent_fill: Color32::from_rgb(50, 34, 14),
        buy: Color32::from_rgb(34, 197, 94),
        buy_fill: Color32::from_rgb(14, 44, 27),
        sell: Color32::from_rgb(239, 68, 68),
        sell_bright: Color32::from_rgb(248, 113, 113),
        sell_fill: Color32::from_rgb(48, 19, 22),
        warn: Color32::from_rgb(250, 204, 21),
        warn_fill: Color32::from_rgb(46, 38, 12),
        rx: Color32::from_rgb(56, 189, 248),
        rx_fill: Color32::from_rgb(14, 38, 52),
    };

    /// Deep ink midnight with vibrant indigo accent and crisp emerald/crimson trading colors.
    pub const TOKYO_MIDNIGHT: Self = Self {
        bg: Color32::from_rgb(13, 15, 22),
        surface: Color32::from_rgb(20, 23, 33),
        surface_elevated: Color32::from_rgb(28, 32, 46),
        surface_recessed: Color32::from_rgb(10, 11, 17),
        border: Color32::from_rgb(40, 46, 66),
        border_strong: Color32::from_rgb(66, 74, 118),
        text: Color32::from_rgb(235, 239, 250),
        muted: Color32::from_rgb(142, 150, 176),
        accent: Color32::from_rgb(129, 140, 248),
        accent_bright: Color32::from_rgb(165, 180, 252),
        accent_fill: Color32::from_rgb(28, 31, 64),
        buy: Color32::from_rgb(34, 197, 94),
        buy_fill: Color32::from_rgb(14, 44, 29),
        sell: Color32::from_rgb(244, 63, 94),
        sell_bright: Color32::from_rgb(251, 113, 133),
        sell_fill: Color32::from_rgb(52, 18, 28),
        warn: Color32::from_rgb(251, 191, 36),
        warn_fill: Color32::from_rgb(48, 36, 15),
        rx: Color32::from_rgb(45, 212, 191),
        rx_fill: Color32::from_rgb(14, 42, 42),
    };

    /// Matte obsidian with vibrant crimson-rose accents and high-contrast green/red order colors.
    pub const CRIMSON_TAPE: Self = Self {
        bg: Color32::from_rgb(13, 11, 13),
        surface: Color32::from_rgb(22, 18, 22),
        surface_elevated: Color32::from_rgb(31, 25, 31),
        surface_recessed: Color32::from_rgb(10, 8, 10),
        border: Color32::from_rgb(49, 39, 48),
        border_strong: Color32::from_rgb(92, 46, 58),
        text: Color32::from_rgb(244, 238, 241),
        muted: Color32::from_rgb(156, 140, 148),
        accent: Color32::from_rgb(251, 113, 133),
        accent_bright: Color32::from_rgb(253, 164, 175),
        accent_fill: Color32::from_rgb(56, 22, 32),
        buy: Color32::from_rgb(34, 197, 94),
        buy_fill: Color32::from_rgb(14, 44, 27),
        sell: Color32::from_rgb(239, 68, 68),
        sell_bright: Color32::from_rgb(248, 113, 113),
        sell_fill: Color32::from_rgb(54, 18, 22),
        warn: Color32::from_rgb(251, 191, 36),
        warn_fill: Color32::from_rgb(48, 36, 14),
        rx: Color32::from_rgb(56, 189, 248),
        rx_fill: Color32::from_rgb(15, 36, 50),
    };
}

pub(super) fn apply_theme(ctx: &egui::Context, id: ThemeId) {
    let p = Palette::for_theme(id);
    let mut style = egui::Style {
        visuals: egui::Visuals::dark(),
        ..Default::default()
    };
    let v = &mut style.visuals;
    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.extreme_bg_color = p.surface_recessed;
    v.faint_bg_color = p.surface;
    v.code_bg_color = p.surface_recessed;
    v.override_text_color = Some(p.text);
    v.warn_fg_color = p.warn;
    v.error_fg_color = p.sell_bright;
    v.hyperlink_color = p.accent_bright;
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_stroke = Stroke::new(1.0, p.border_strong);
    v.window_shadow = Shadow {
        offset: [0, 10],
        blur: 28,
        spread: 0,
        color: Color32::from_black_alpha(155),
    };
    v.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(140),
    };
    v.selection.bg_fill = p.accent_fill;
    v.selection.stroke = Stroke::new(1.0, p.accent);
    configure_widgets(v, p);
    configure_spacing(&mut style);
    ctx.set_style_of(egui::Theme::Dark, style);
    ctx.set_theme(egui::Theme::Dark);
}

fn configure_widgets(v: &mut egui::Visuals, p: Palette) {
    v.widgets.noninteractive.bg_fill = p.surface;
    v.widgets.noninteractive.weak_bg_fill = p.surface;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(6);

    v.widgets.inactive.bg_fill = p.surface_elevated;
    v.widgets.inactive.weak_bg_fill = p.surface_elevated;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.inactive.corner_radius = CornerRadius::same(6);

    v.widgets.hovered.bg_fill = lerp_color(p.surface_elevated, p.accent, 0.14);
    v.widgets.hovered.weak_bg_fill = lerp_color(p.surface_elevated, p.accent, 0.14);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.hovered.corner_radius = CornerRadius::same(6);

    v.widgets.active.bg_fill = p.accent_fill;
    v.widgets.active.weak_bg_fill = p.accent_fill;
    v.widgets.active.bg_stroke = Stroke::new(1.2, p.accent_bright);
    v.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.active.corner_radius = CornerRadius::same(6);

    v.widgets.open.bg_fill = p.accent_fill;
    v.widgets.open.weak_bg_fill = p.accent_fill;
    v.widgets.open.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.open.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.open.corner_radius = CornerRadius::same(6);
}

fn configure_spacing(style: &mut egui::Style) {
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(9.0, 4.5);
    style.spacing.window_margin = Margin::same(12);
    style.spacing.interact_size.y = 26.0;
    style.animation_time = 0.16;
    style
        .text_styles
        .get_mut(&TextStyle::Body)
        .iter_mut()
        .for_each(|font| font.size = 13.5);
}

/// Elevated matte surface card with a subtle drop shadow and crisp hairline border.
pub(super) fn card_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 8))
        .shadow(Shadow {
            offset: [0, 3],
            blur: 12,
            spread: 0,
            color: Color32::from_black_alpha(85),
        })
}

/// Recessed matte surface for code, wire previews, and raw payloads.
pub(super) fn recessed_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.surface_recessed)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 6))
}

/// Crisp tinted semantic button with rounded corners and colored border.
pub(super) fn tinted_button(
    text: impl Into<RichText>,
    fill: Color32,
    border: Color32,
) -> egui::Button<'static> {
    egui::Button::new(text.into())
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(6))
}

/// Rounded semantic pill badge (used for BUY/SELL, statuses, and execution chips).
pub(super) fn pill_badge(
    ui: &mut egui::Ui,
    text: &str,
    fg: Color32,
    fill: Color32,
    border: Color32,
) {
    egui::Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).monospace().small().strong().color(fg));
        });
}

/// Live status dot with a smooth breathing pulse ring when active/connecting.
pub(super) fn status_beacon(ui: &mut egui::Ui, color: Color32, pulsing: bool, radius: f32) {
    let diameter = radius * 2.0 + 10.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(diameter, diameter), egui::Sense::hover());
    let center = rect.center();
    let painter = ui.painter();
    if pulsing {
        let time = ui.ctx().input(|i| i.time);
        #[allow(clippy::cast_possible_truncation)]
        let wave = ((time * 1.45).rem_euclid(1.0)) as f32;
        let eased = 1.0 - (1.0 - wave).powi(2);
        let halo_radius = radius + eased * (radius * 1.35 + 2.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let alpha = ((1.0 - eased) * 140.0).clamp(0.0, 255.0) as u8;
        let ring_color = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha);
        painter.circle_stroke(center, halo_radius, Stroke::new(1.6, ring_color));
        let glow = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 44);
        painter.circle_filled(center, radius + 2.5, glow);
    } else {
        let soft = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 34);
        painter.circle_filled(center, radius + 2.0, soft);
    }
    painter.circle_filled(center, radius, color);
}

/// Cubic ease-out decay from 1.0 -> 0.0 over `duration_ms`.
pub(super) fn flash_factor(since: Option<Instant>, duration_ms: f32) -> f32 {
    let Some(start) = since else {
        return 0.0;
    };
    let elapsed = start.elapsed().as_secs_f32() * 1000.0;
    if elapsed >= duration_ms {
        return 0.0;
    }
    let remaining = 1.0 - (elapsed / duration_ms).clamp(0.0, 1.0);
    remaining * remaining * remaining
}

/// Linearly blends two colors by `t` in `[0.0, 1.0]`.
pub(super) fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let blend = |x: u8, y: u8| -> u8 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let value = (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
        value
    };
    Color32::from_rgba_unmultiplied(
        blend(a.r(), b.r()),
        blend(a.g(), b.g()),
        blend(a.b(), b.b()),
        blend(a.a(), b.a()),
    )
}
