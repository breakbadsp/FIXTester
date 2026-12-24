use std::time::Instant;

use egui::{self, Color32, Shadow, Stroke, TextStyle};
use fixtester_desktop::design::{self, control, font, radius, space, stroke};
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
    /// Drop shadow color, with its alpha.
    pub shadow: Color32,
    /// DMA chart lines, one color for each order path.
    pub series: [Color32; 6],
}

const fn rgb(c: design::Rgb) -> Color32 {
    Color32::from_rgb(c.0, c.1, c.2)
}

impl Palette {
    pub const fn for_theme(theme: ThemeId) -> Self {
        match theme {
            ThemeId::Dark => Self::from_colors(&design::DARK, 150),
            ThemeId::Light => Self::from_colors(&design::LIGHT, 40),
            ThemeId::MeadowJade => Self::from_colors(&design::MEADOW_JADE, 160),
        }
    }

    const fn from_colors(c: &design::Colors, shadow_alpha: u8) -> Self {
        Self {
            bg: rgb(c.bg),
            surface: rgb(c.surface),
            surface_elevated: rgb(c.surface_elevated),
            surface_recessed: rgb(c.surface_recessed),
            border: rgb(c.border),
            border_strong: rgb(c.border_strong),
            text: rgb(c.text),
            muted: rgb(c.muted),
            accent: rgb(c.accent),
            accent_bright: rgb(c.accent_bright),
            accent_fill: rgb(c.accent_fill),
            buy: rgb(c.buy),
            buy_fill: rgb(c.buy_fill),
            sell: rgb(c.sell),
            sell_bright: rgb(c.sell_bright),
            sell_fill: rgb(c.sell_fill),
            warn: rgb(c.warn),
            warn_fill: rgb(c.warn_fill),
            rx: rgb(c.rx),
            rx_fill: rgb(c.rx_fill),
            shadow: Color32::from_rgba_unmultiplied_const(
                c.shadow.0,
                c.shadow.1,
                c.shadow.2,
                shadow_alpha,
            ),
            series: [
                rgb(c.series_1),
                rgb(c.series_2),
                rgb(c.series_3),
                rgb(c.series_4),
                rgb(c.series_5),
                rgb(c.series_6),
            ],
        }
    }
}

pub(super) fn apply_theme(ctx: &egui::Context, id: ThemeId) {
    let p = Palette::for_theme(id);
    let (theme, visuals) = match id {
        ThemeId::Dark | ThemeId::MeadowJade => (egui::Theme::Dark, egui::Visuals::dark()),
        ThemeId::Light => (egui::Theme::Light, egui::Visuals::light()),
    };
    let mut style = egui::Style {
        visuals,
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
    v.window_corner_radius = radius::LG.into();
    v.menu_corner_radius = radius::LG.into();
    v.window_stroke = Stroke::new(stroke::THIN, p.border_strong);
    v.window_shadow = shadow(&p, space::MD, space::XXL);
    v.popup_shadow = shadow(&p, space::SM, space::XL);
    v.selection.bg_fill = p.accent_fill;
    v.selection.stroke = Stroke::new(stroke::THIN, p.accent);
    configure_widgets(v, p);
    configure_spacing(&mut style);
    ctx.set_style_of(theme, style);
    ctx.set_theme(theme);
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(super) fn shadow(p: &Palette, offset: f32, blur: f32) -> Shadow {
    Shadow {
        offset: [0, offset as i8],
        blur: blur as u8,
        spread: 0,
        color: p.shadow,
    }
}

fn configure_widgets(v: &mut egui::Visuals, p: Palette) {
    let hover = lerp_color(p.surface_elevated, p.accent, 0.14);
    for (w, fill, border, fg) in [
        (&mut v.widgets.noninteractive, p.surface, p.border, p.text),
        (
            &mut v.widgets.inactive,
            p.surface_elevated,
            p.border,
            p.text,
        ),
        (&mut v.widgets.hovered, hover, p.accent, p.text),
        (
            &mut v.widgets.active,
            p.accent_fill,
            p.accent_bright,
            p.text,
        ),
        (&mut v.widgets.open, p.accent_fill, p.accent, p.text),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(stroke::THIN, border);
        w.fg_stroke = Stroke::new(stroke::THIN, fg);
        w.corner_radius = radius::MD.into();
    }
}

fn configure_spacing(style: &mut egui::Style) {
    style.spacing.item_spacing = egui::vec2(space::MD, space::SM);
    style.spacing.button_padding = egui::vec2(control::PAD_X, control::PAD_Y);
    style.spacing.window_margin = space::LG.into();
    style.spacing.interact_size.y = control::HEIGHT;
    style.animation_time = 0.16;
    for (text_style, size) in [
        (TextStyle::Small, font::CAPTION),
        (TextStyle::Body, font::BODY),
        (TextStyle::Monospace, font::MONO),
        (TextStyle::Button, font::BODY),
        (TextStyle::Heading, font::DISPLAY),
    ] {
        if let Some(font) = style.text_styles.get_mut(&text_style) {
            font.size = size;
        }
    }
}

/// The rounded bar at the top of the window.
pub(super) fn bar_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.surface)
        .stroke(Stroke::new(stroke::THIN, p.border))
        .corner_radius(radius::LG)
        .inner_margin(egui::vec2(space::LG, space::MD))
}

/// Elevated surface card with a subtle drop shadow and a hairline border.
pub(super) fn card_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.surface)
        .stroke(Stroke::new(stroke::THIN, p.border))
        .corner_radius(radius::LG)
        .inner_margin(egui::vec2(space::LG, space::MD))
        .shadow(shadow(p, space::XS, space::LG))
}

/// Recessed surface for code, wire previews, and raw payloads.
pub(super) fn recessed_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.surface_recessed)
        .stroke(Stroke::new(stroke::THIN, p.border))
        .corner_radius(radius::MD)
        .inner_margin(egui::vec2(space::MD, space::SM))
}

/// `color` with a new alpha.
pub(super) fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// Terraced Horizon on Meadow Jade brand mark, matching `design::BRAND_SVG`.
pub(super) fn brand_mark(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let origin = rect.min;
    let s = size / 32.0;
    let painter = ui.painter();
    painter.rect_filled(rect, 8.5 * s, rgb(design::BRAND_TILE));
    let bar = |x: f32, y: f32, w: f32, h: f32, color: Color32| {
        let r = egui::Rect::from_min_size(
            egui::pos2(origin.x + x * s, origin.y + y * s),
            egui::vec2(w * s, h * s),
        );
        painter.rect_filled(r, 2.1 * s, color);
    };
    bar(7.0, 8.5, 13.5, 4.2, rgb(design::BRAND_GLOW));
    bar(11.5, 14.0, 13.5, 4.2, rgb(design::BRAND_BAR));
    bar(7.0, 19.5, 14.5, 4.2, rgb(design::BRAND_BAR));
}

/// Live status dot with a smooth breathing pulse ring when active/connecting.
pub(super) fn status_beacon(ui: &mut egui::Ui, color: Color32, pulsing: bool, radius: f32) {
    let diameter = radius * 2.0 + space::LG;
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
        let ring_color = with_alpha(color, alpha);
        painter.circle_stroke(center, halo_radius, Stroke::new(stroke::THICK, ring_color));
        let glow = with_alpha(color, 44);
        painter.circle_filled(center, radius + 2.5, glow);
    } else {
        let soft = with_alpha(color, 34);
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
