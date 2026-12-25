//! Component kit: one helper for each control kind. Colors and sizes come from the theme
//! palette and the design tokens.
//!
//! Control-type rule. Pick the control from the input that it takes:
//!
//! | Input | Control |
//! | --- | --- |
//! | Pick one of 2-5 short choices (FIX version, Sent/Received/All, Role) | Segmented control: [`segmented`] |
//! | Pick one of more than 5 choices, or long labels (OrdType, TIF) | Dropdown: `egui::ComboBox` |
//! | On/off filter | Toggle chip: [`toggle_chip`] |
//! | On/off setting in a form | Checkbox: `ui.checkbox` |
//! | On/off for a table row, with no visible text | Row checkbox: [`row_checkbox`] |
//! | Pick several | Chip group: [`chip_group`] |
//! | Typed value | Text or number field, checked while you type |
//! | Command | Primary, secondary, or destructive button: [`button`] |
//!
//! A status or a short fact uses a tone badge: [`badge`]. Buy/positive and sell/negative tones
//! mark sides or good/bad states, never commands; commands use the theme accent (indigo in Dark
//! and Light; Meadow Jade keeps its jade command accent distinct from warm-lime `buy`).

use egui::{Color32, RichText, Stroke};
use fixtester_desktop::design::{radius, space, stroke};
pub(super) use fixtester_desktop::status::Tone;

use super::theme::Palette;

/// Text, fill, and border colors of `tone`.
pub(super) const fn colors(tone: Tone, p: &Palette) -> (Color32, Color32, Color32) {
    match tone {
        Tone::Neutral => (p.muted, p.surface_recessed, p.border),
        Tone::Accent => (p.accent_bright, p.accent_fill, p.accent),
        Tone::Positive => (p.buy, p.buy_fill, p.buy),
        Tone::Negative => (p.sell_bright, p.sell_fill, p.sell),
        Tone::Warning => (p.warn, p.warn_fill, p.warn),
        Tone::Info => (p.rx, p.rx_fill, p.rx),
    }
}

/// Weight of a command button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ButtonKind {
    /// The main command of a view or a dialog.
    Primary,
    /// Any other command.
    Secondary,
    /// A command that stops, resets, or removes something.
    Destructive,
}

/// A command button of `kind`. The kit sets the text color.
pub(super) fn button(
    p: &Palette,
    kind: ButtonKind,
    text: impl Into<RichText>,
) -> egui::Button<'static> {
    let colors = match kind {
        ButtonKind::Primary => colors(Tone::Accent, p),
        ButtonKind::Secondary => (p.text, p.surface_elevated, p.border_strong),
        ButtonKind::Destructive => colors(Tone::Negative, p),
    };
    filled(colors, text)
}

/// A button colored by a side or a state: a buy or sell order, or an Ack or Reject reply.
pub(super) fn tone_button(
    p: &Palette,
    tone: Tone,
    text: impl Into<RichText>,
) -> egui::Button<'static> {
    filled(colors(tone, p), text)
}

fn filled(
    (fg, fill, border): (Color32, Color32, Color32),
    text: impl Into<RichText>,
) -> egui::Button<'static> {
    egui::Button::new(text.into().color(fg))
        .fill(fill)
        .stroke(Stroke::new(stroke::THIN, border))
        .corner_radius(radius::MD)
}

/// A small badge with the colors of `tone`.
pub(super) fn badge(ui: &mut egui::Ui, p: &Palette, tone: Tone, text: &str) -> egui::Response {
    let (fg, fill, border) = colors(tone, p);
    egui::Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(stroke::THIN, border))
        .corner_radius(radius::MD)
        .inner_margin(egui::vec2(space::SM, space::XS))
        .show(ui, |ui| {
            ui.label(RichText::new(text).monospace().small().strong().color(fg));
        })
        .response
}

/// A segmented control: one value out of 2-5 short options. Returns true when the user
/// picks a new value.
pub(super) fn segmented<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    p: &Palette,
    value: &mut T,
    options: &[(T, &str)],
) -> bool {
    let mut changed = false;
    keep_together(ui, options.iter().map(|(_, label)| *label));
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        for &(option, label) in options {
            let selected = *value == option;
            let (fg, fill, border) = if selected {
                colors(Tone::Accent, p)
            } else {
                (p.muted, p.surface_recessed, p.border)
            };
            let segment = egui::Button::selectable(selected, RichText::new(label).color(fg))
                .frame_when_inactive(true)
                .fill(fill)
                .stroke(Stroke::new(stroke::THIN, border))
                .corner_radius(radius::MD);
            if ui.add(segment).clicked() && !selected {
                *value = option;
                changed = true;
            }
        }
    });
    changed
}

/// A segmented control over FIX codes: `value` holds the code of the chosen `(code, label)`.
/// Returns true when the user picks a new code.
pub(super) fn segmented_code(
    ui: &mut egui::Ui,
    p: &Palette,
    value: &mut String,
    options: &[(&str, &str)],
) -> bool {
    let mut at = options.iter().position(|(code, _)| value == code);
    let indexed: Vec<(Option<usize>, &str)> = options
        .iter()
        .enumerate()
        .map(|(index, (_, label))| (Some(index), *label))
        .collect();
    let changed = segmented(ui, p, &mut at, &indexed);
    if changed && let Some(index) = at {
        options[index].0.clone_into(value);
    }
    changed
}

/// A checkbox with no visible text, such as a table row selection. `name` is the accessible
/// name that a screen reader or a test reads. Returns the response; the caller reads the
/// click and its modifiers.
pub(super) fn row_checkbox(ui: &mut egui::Ui, checked: bool, name: &str) -> egui::Response {
    let mut value = checked;
    let response = ui.add(egui::Checkbox::without_text(&mut value));
    let enabled = ui.is_enabled();
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::accesskit::Role::CheckBox, enabled, checked, name)
    });
    response
}

/// A toggle chip: an on/off filter. A click flips `on` and marks the response changed.
pub(super) fn toggle_chip(
    ui: &mut egui::Ui,
    p: &Palette,
    on: &mut bool,
    label: &str,
) -> egui::Response {
    let mut response = chip(ui, p, *on, label);
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response
}

/// A chip group: several on/off choices of one set, given as `(label, on)`. Returns the index
/// of the chip that the user flipped.
pub(super) fn chip_group(ui: &mut egui::Ui, p: &Palette, chips: &[(&str, bool)]) -> Option<usize> {
    let mut flipped = None;
    keep_together(ui, chips.iter().map(|(label, _)| *label));
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        for (at, &(label, on)) in chips.iter().enumerate() {
            if chip(ui, p, on, label).clicked() {
                flipped = Some(at);
            }
        }
    });
    flipped
}

/// One rounded on/off chip. A screen reader reads it as a checkbox.
fn chip(ui: &mut egui::Ui, p: &Palette, on: bool, label: &str) -> egui::Response {
    let (fg, fill, border) = if on {
        colors(Tone::Accent, p)
    } else {
        (p.muted, p.surface_recessed, p.border)
    };
    let response = ui.add(
        egui::Button::new(RichText::new(label).color(fg))
            .fill(fill)
            .stroke(Stroke::new(stroke::THIN, border))
            .corner_radius(radius::PILL),
    );
    let enabled = ui.is_enabled();
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::accesskit::Role::CheckBox, enabled, on, label)
    });
    response
}

/// In a wrapping row, starts a new row when a group of buttons with `labels` does not fit in
/// the rest of this one. A group is a nested row, and a nested row does not wrap by itself.
fn keep_together<'a>(ui: &mut egui::Ui, labels: impl Iterator<Item = &'a str>) {
    if !ui.layout().main_wrap {
        return;
    }
    let padding = ui.spacing().button_padding.x * 2.0;
    let widths: Vec<f32> = labels
        .map(|label| {
            let text = egui::WidgetText::from(label).into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Button,
            );
            text.size().x + padding + space::XS
        })
        .collect();
    let width = widths.iter().sum::<f32>() - space::XS;
    let left = ui.available_size_before_wrap().x;
    if width > left && left < ui.max_rect().width() {
        ui.end_row();
    }
}
