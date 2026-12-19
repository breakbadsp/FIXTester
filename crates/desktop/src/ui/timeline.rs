use std::time::Instant;

use egui::{self, Color32, RichText};
use fix_codec::write_utc_timestamp;
use fix_dict::Version;
use fixtester_desktop::design::{control, field, radius, stroke};
use fixtester_desktop::model::execution::Source;
use fixtester_desktop::model::inspect::{Severity, entry_badge, entry_severity, is_heartbeat};
use fixtester_desktop::store::{Category, Direction, Entry, PAGE_ROWS, SavedProfile};

use super::dialogs::{Dialog, execution};
use super::inspector::message_name;
use super::kit::{self, Tone};
use super::theme::{self, Palette};
use super::{Workspace, paint_left_accent};

impl Workspace {
    pub(super) fn timeline(&mut self, ui: &mut egui::Ui, saved: &SavedProfile) {
        self.blotter_section(ui, saved);
        self.timeline_toolbar(ui);
        ui.separator();
        self.rows(ui, saved.profile.version);
    }

    /// Search, Direction, Categories, Errors only, and More. An order chip shows the order
    /// whose messages the timeline is limited to.
    fn timeline_toolbar(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        ui.horizontal_wrapped(|ui| {
            ui.strong("Timeline");
            let search = ui
                .add(
                    egui::TextEdit::singleline(&mut self.filter.text)
                        .char_limit(256)
                        .hint_text("Search tags, ClOrdID, or text")
                        .desired_width(field::LG),
                )
                .on_hover_text("Ctrl+F");
            if std::mem::take(&mut self.search_focus) {
                search.request_focus();
            }
            if search.changed() {
                self.search_changed = Some(Instant::now());
                self.reset_page();
            }
            self.order_chip(ui, &p);
            let directions = [
                (None, "All"),
                (Some(Direction::Sent), "Sent"),
                (Some(Direction::Received), "Received"),
            ];
            let mut changed = kit::segmented(ui, &p, &mut self.filter.direction, &directions);
            let categories = self.filter.categories;
            let chips =
                Category::ALL.map(|category| (category.label(), categories.contains(category)));
            if let Some(at) = kit::chip_group(ui, &p, &chips) {
                let category = Category::ALL[at];
                self.filter.categories = categories.with(category, !categories.contains(category));
                self.layout.categories = self.filter.categories;
                self.persist_active_layout();
                changed = true;
            }
            changed |= kit::toggle_chip(ui, &p, &mut self.filter.errors_only, "Errors only")
                .on_hover_text(
                    "Show rejects, failed writes, bad frames, and automation skips only.",
                )
                .changed();
            ui.menu_button("More", |ui| self.more_menu(ui));
            if changed {
                self.reset_page();
            }
        });
    }

    /// The order that the timeline is limited to; a click shows every order again.
    fn order_chip(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let Some(root) = &self.order_chain else {
            return;
        };
        let shown = self
            .blotter
            .iter()
            .find(|order| &order.root_cl_ord_id == root)
            .map_or(root, |order| &order.latest_cl_ord_id);
        let text = RichText::new(format!("Order {shown} ×")).small();
        if ui
            .add(kit::tone_button(p, Tone::Accent, text))
            .on_hover_text("Show the messages of every order (Esc)")
            .clicked()
        {
            self.show_order_chain(None);
        }
    }

    fn more_menu(&mut self, ui: &mut egui::Ui) {
        if ui
            .button("Analyze history")
            .on_hover_text("Analyze in FIX Conformance")
            .clicked()
        {
            self.analyze_history(self.selected_row);
        }
        if ui
            .add_enabled(self.exporting.is_none(), egui::Button::new("Export…"))
            .clicked()
        {
            self.notice.clear();
            self.open_dialog(Dialog::Export(String::new()));
        }
    }

    fn rows(&mut self, ui: &mut egui::Ui, version: Version) {
        let p = self.palette();
        self.timeline_pagination(ui);
        ui.label(
            RichText::new(format!(
                "{:<12} {:<3} {:>6}  {:<26} {}",
                "UTC", "I/O", "SEQ", "MESSAGE", "STATUS & SUMMARY"
            ))
            .monospace()
            .small()
            .color(p.muted),
        );
        if self.entries.is_empty() {
            ui.label(RichText::new("No matching messages.").color(p.muted));
            return;
        }
        let active = self.active();
        let mut execution_selection = None;
        egui::ScrollArea::vertical()
            .id_salt(("messages", self.selected, self.pages.len()))
            .max_height(ui.available_height())
            .show_rows(ui, 26.0, self.entries.len(), |ui, range| {
                for row in &self.entries[range] {
                    let selected = self.selected_row == Some(row.id);
                    let arrival_t = theme::flash_factor(
                        self.motion.entry_arrivals.get(&row.id).copied(),
                        720.0,
                    );
                    let response = timeline_row_button(ui, row, version, selected, arrival_t, &p);
                    let can_report = active && Source::identify(version, row).is_some();
                    if response.clicked() || (can_report && response.secondary_clicked()) {
                        self.selected_row = Some(row.id);
                    }
                    if can_report {
                        response.context_menu(|ui| {
                            if let Some(selection) = execution::menu(ui, version, row) {
                                execution_selection = Some(selection);
                            }
                        });
                    }
                }
            });
        self.open_execution_for(version, execution_selection);
    }

    fn timeline_pagination(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.pages.is_empty(), egui::Button::new("Newer"))
                .clicked()
            {
                self.pages.pop();
                self.refresh = true;
                self.selected_row = None;
            }
            if ui
                .add_enabled(
                    self.entries.len() == PAGE_ROWS as usize,
                    egui::Button::new("Older"),
                )
                .clicked()
            {
                self.pages.push(self.entries.last().map(|row| row.id));
                self.refresh = true;
                self.selected_row = None;
            }
            ui.label(
                RichText::new(format!(
                    "Page {}  ·  {} messages",
                    self.pages.len() + 1,
                    self.entries.len()
                ))
                .small()
                .color(p.muted),
            );
            let blotter_label = if self.layout.show_blotter {
                "Hide blotter"
            } else {
                "Show blotter"
            };
            if ui.small_button(blotter_label).clicked() {
                self.layout.show_blotter = !self.layout.show_blotter;
                self.persist_active_layout();
            }
        });
    }
}

fn timeline_row_button(
    ui: &mut egui::Ui,
    row: &Entry,
    version: Version,
    selected: bool,
    arrival_t: f32,
    p: &Palette,
) -> egui::Response {
    let color = row_text_color(row, p);
    let stripe = row_stripe_color(row, p);
    let label = row_label(row, version);
    let mut button =
        egui::Button::selectable(selected, RichText::new(label).monospace().color(color))
            .truncate()
            .corner_radius(radius::MD)
            .min_size(egui::vec2(ui.available_width(), control::HEIGHT));
    if !selected && let Some(fill) = row_fill(row, arrival_t, stripe, p) {
        button = button.fill(fill);
    }
    let row_scope = egui::UiBuilder::new().scope_id(egui::Id::unique(("timeline-row", row.id)));
    let response = ui
        .scope_builder(row_scope, |ui| ui.add(button))
        .inner
        .on_hover_text(format!("{} · {}", row.status, row.summary));
    paint_left_accent(
        ui,
        response.rect,
        stripe,
        if selected {
            stroke::THICK + stroke::THIN
        } else {
            stroke::THICK
        },
    );
    response
}

fn row_text_color(row: &Entry, p: &Palette) -> Color32 {
    if is_heartbeat(row) {
        return p.muted;
    }
    match entry_severity(row) {
        Severity::Error => p.sell_bright,
        Severity::Warning => p.warn,
        Severity::Success => p.buy,
        Severity::Normal => {
            if row.direction == Direction::Received {
                p.rx
            } else {
                p.text
            }
        }
    }
}

fn row_stripe_color(row: &Entry, p: &Palette) -> Color32 {
    if is_heartbeat(row) {
        return p.border;
    }
    match entry_severity(row) {
        Severity::Error => p.sell,
        Severity::Warning => p.warn,
        Severity::Success => p.buy,
        Severity::Normal => {
            if row.direction == Direction::Received {
                p.rx
            } else {
                p.accent
            }
        }
    }
}

fn row_fill(row: &Entry, arrival_t: f32, stripe: Color32, p: &Palette) -> Option<Color32> {
    let base = match entry_severity(row) {
        Severity::Error => Some(p.sell_fill),
        Severity::Warning => Some(p.warn_fill),
        Severity::Success => Some(theme::lerp_color(p.bg, p.buy_fill, 0.55)),
        Severity::Normal => None,
    };
    if arrival_t > 0.01 {
        let start = base.unwrap_or(p.surface);
        return Some(theme::lerp_color(start, stripe, arrival_t * 0.28));
    }
    base
}

fn row_label(row: &Entry, version: Version) -> String {
    let mut time = [0; 21];
    let full = std::str::from_utf8(write_utc_timestamp(row.time, &mut time)).unwrap_or_default();
    let clock = full.get(9..).unwrap_or(full);
    let side = if row.direction == Direction::Received {
        "RX"
    } else {
        "TX"
    };
    let message = message_name(version, &row.kind);
    let badge = entry_badge(row).map_or_default(|(text, _)| format!("[{text}] "));
    let suffix = if matches!(row.status.as_str(), "Received" | "Sent") {
        row.summary.as_str()
    } else {
        row.status.as_str()
    };
    format!(
        "{clock:<12} {side:<3} {:>6}  {message:<26.26} {badge}{suffix}",
        row.seq
    )
}
