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

#[derive(Debug, Clone, Copy)]
struct DieAnimState {
    hovered: bool,
    changed_at: f64,
    from: [f32; design::BRAND_BLOCKS.len()],
}

impl DieAnimState {
    fn sample(self, now: f64) -> ([f32; design::BRAND_BLOCKS.len()], bool) {
        let target = if self.hovered { 1.0_f32 } else { 0.0_f32 };
        #[allow(clippy::cast_possible_truncation)]
        let elapsed_ms = ((now - self.changed_at).max(0.0) * 1000.0) as f32;
        let duration_ms = f32::from(design::BRAND_REPACK_DURATION_MS);
        let (x1, y1, x2, y2) = design::BRAND_EASE_EXPO_SILK;
        let mut progress = [target; design::BRAND_BLOCKS.len()];
        let mut animating = false;
        for (i, block) in design::BRAND_BLOCKS.iter().enumerate() {
            let start = self.from[i];
            if (start - target).abs() <= f32::EPSILON {
                progress[i] = target;
                continue;
            }
            let delay = f32::from(block.stagger_ms);
            let local_t = ((elapsed_ms - delay) / duration_ms).clamp(0.0, 1.0);
            if elapsed_ms < delay + duration_ms {
                animating = true;
            }
            let eased = cubic_bezier(local_t, x1, y1, x2, y2);
            progress[i] = start + (target - start) * eased;
        }
        (progress, animating)
    }
}

/// Evaluates a CSS `cubic-bezier(x1, y1, x2, y2)` easing curve at `t` in `[0.0, 1.0]`.
fn cubic_bezier(t: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }
    let sample = |u: f32, p1: f32, p2: f32| -> f32 {
        let inv = 1.0 - u;
        3.0 * inv * inv * u * p1 + 3.0 * inv * u * u * p2 + u * u * u
    };
    let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
    for _ in 0..16 {
        let mid = f32::midpoint(lo, hi);
        if sample(mid, x1, x2) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    sample(f32::midpoint(lo, hi), y1, y2)
}

/// Silicon Die Floorplan brand mark with Clock-Cycle Repack hover animation
/// (`900ms` duration, `50ms` cascade stagger, Expo Silk ease-out), matching `design::BRAND_SVG`.
pub(super) fn brand_mark(ui: &mut egui::Ui, size: f32) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let hovered = response.hovered();
    let now = ui.ctx().input(|i| i.time);
    let anim_id = response.id.with("silicon-die-repack");
    let mut state = ui
        .ctx()
        .data(|d| d.get_temp::<DieAnimState>(anim_id))
        .unwrap_or(DieAnimState {
            hovered,
            changed_at: now,
            from: [0.0; design::BRAND_BLOCKS.len()],
        });
    let (mut progress, mut animating) = state.sample(now);
    if state.hovered != hovered {
        state = DieAnimState {
            hovered,
            changed_at: now,
            from: progress,
        };
        (progress, animating) = state.sample(now);
    }
    ui.ctx().data_mut(|d| d.insert_temp(anim_id, state));
    if animating {
        ui.ctx().request_repaint();
    }

    let origin = rect.min;
    let s = size / design::BRAND_VIEWBOX;
    let painter = ui.painter();
    let die = egui::Rect::from_min_size(
        egui::pos2(
            origin.x + design::BRAND_DIE_INSET * s,
            origin.y + design::BRAND_DIE_INSET * s,
        ),
        egui::vec2(design::BRAND_DIE_SIZE * s, design::BRAND_DIE_SIZE * s),
    );
    painter.rect_filled(
        die,
        design::BRAND_DIE_RADIUS * s,
        rgb(design::BRAND_SUBSTRATE),
    );
    for (block, p) in design::BRAND_BLOCKS.iter().zip(progress) {
        let x = block.x + block.dx() * p;
        let y = block.y + block.dy() * p;
        let tile = egui::Rect::from_min_size(
            egui::pos2(origin.x + x * s, origin.y + y * s),
            egui::vec2(block.w * s, block.h * s),
        );
        let fill = lerp_color(rgb(block.fill), rgb(block.hover_fill), p);
        painter.rect_filled(tile, block.rx * s, fill);
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expo_silk_curve_is_monotone_ease_out() {
        let (x1, y1, x2, y2) = design::BRAND_EASE_EXPO_SILK;
        assert!((cubic_bezier(0.0, x1, y1, x2, y2) - 0.0).abs() <= f32::EPSILON);
        assert!((cubic_bezier(1.0, x1, y1, x2, y2) - 1.0).abs() <= f32::EPSILON);
        let mut prev = 0.0_f32;
        for step in 1..=20 {
            #[allow(clippy::cast_precision_loss)]
            let t = step as f32 / 20.0;
            let v = cubic_bezier(t, x1, y1, x2, y2);
            assert!(v >= prev, "curve dropped at t={t}: {v} < {prev}");
            prev = v;
        }
        assert!(cubic_bezier(0.25, x1, y1, x2, y2) > 0.75);
    }

    #[test]
    fn silicon_die_repack_staggers_and_stops_repainting_when_idle() {
        let ctx = egui::Context::default();
        let size = font::DISPLAY;
        let run_frame = |time: f64, event: Option<egui::Event>| -> (egui::Rect, bool) {
            let input = egui::RawInput {
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(200.0, 100.0),
                )),
                events: event.into_iter().collect(),
                ..Default::default()
            };
            let mut mark_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(input, |ui_ctx| {
                egui::CentralPanel::default().show(ui_ctx, |ui| {
                    let start = ui.cursor().min;
                    brand_mark(ui, size);
                    mark_rect = egui::Rect::from_min_size(start, egui::vec2(size, size));
                });
            });
            output.textures_delta.clear();
            let repainting = output
                .viewport_output
                .values()
                .any(|v| v.repaint_delay.is_zero());
            (mark_rect, repainting)
        };

        // Cascade stagger: at 100ms after hover start, core (0ms) and sram (50ms) are moving
        // while ctrl (100ms), io2 (150ms), and io1 (200ms) have not yet started.
        let mid = DieAnimState {
            hovered: true,
            changed_at: 1.0,
            from: [0.0; design::BRAND_BLOCKS.len()],
        };
        let (progress, animating) = mid.sample(1.1);
        assert!(animating);
        assert!(progress[0] > progress[3]); // die-core ahead of die-sram
        assert!(progress[3] > 0.0); // die-sram (50ms stagger) moving
        assert!(progress[4] <= f32::EPSILON); // die-ctrl (100ms stagger) at start
        assert!(progress[2] <= f32::EPSILON); // die-io2 (150ms stagger) waiting
        assert!(progress[1] <= f32::EPSILON); // die-io1 (200ms stagger) waiting

        // Warm up egui's initial layout passes, then verify exact 20x20 footprint and zero idle repaints.
        let _ = run_frame(0.0, None);
        let _ = run_frame(0.1, None);
        let (rect, repainting) = run_frame(0.2, None);
        assert!((rect.width() - font::DISPLAY).abs() <= f32::EPSILON);
        assert!((rect.height() - font::DISPLAY).abs() <= f32::EPSILON);
        assert!(!repainting, "idle brand mark should not request repaints");

        // Hover enter triggers repaints during the 900ms + 200ms cascade window (even with no new events).
        let center = rect.center();
        let (_, repainting) = run_frame(1.0, Some(egui::Event::PointerMoved(center)));
        assert!(repainting, "hover enter should request repaint");
        let (_, repainting) = run_frame(1.5, None);
        assert!(repainting, "mid-repack should still request repaint");

        // Once all 5 blocks finish (1.0 + 1.1s = 2.1s), brand_mark stops requesting repaints;
        // after egui's single trailing settle frame, repaint_delay returns to idle.
        let _ = run_frame(2.2, None);
        let (_, repainting) = run_frame(2.3, None);
        assert!(!repainting, "settled hover should stop requesting repaints");

        // Leaving hover animates back and settles cleanly to zero idle repaints.
        let outside = egui::pos2(190.0, 90.0);
        let (_, repainting) = run_frame(3.0, Some(egui::Event::PointerMoved(outside)));
        assert!(repainting, "hover exit should request repaint");
        let (_, repainting) = run_frame(3.5, None);
        assert!(repainting, "mid-return should still request repaint");
        let _ = run_frame(4.2, None);
        let (_, repainting) = run_frame(4.3, None);
        assert!(!repainting, "settled rest should stop requesting repaints");
    }
}
