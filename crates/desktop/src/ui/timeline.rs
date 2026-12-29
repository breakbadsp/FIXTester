use std::time::Instant;

use super::dock::rows_height;
use super::table::{self, Table};
use egui::{self, Color32, RichText};
use fixtester_desktop::design::{control, field, stroke};
use fixtester_desktop::dialect::Dialect;
use fixtester_desktop::model::blotter::{Column, MessageColumn, MessageDetails};
use fixtester_desktop::model::dock::DockPanel;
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
        self.timeline_toolbar(ui);
        self.rows(ui, saved.profile.dialect());
    }

    /// Search, Direction, Categories, Errors only, and More. An order chip shows the order
    /// whose messages the timeline is limited to.
    fn timeline_toolbar(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        ui.horizontal_wrapped(|ui| {
            self.grip(ui, DockPanel::Timeline, Some("Timeline"));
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
            if table::picker(ui, "Message columns", &mut self.layout.timeline_columns, &p) {
                self.persist_active_layout();
            }
            ui.menu_button("More", |ui| self.more_menu(ui));
            self.timeline_pagination(ui);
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
            .button("Analyze DMA history")
            .on_hover_text("Analyze client and venue legs together in FIX Conformance")
            .clicked()
        {
            self.analyze_dma_history();
        }
        if ui
            .add_enabled(self.exporting.is_none(), egui::Button::new("Export…"))
            .clicked()
        {
            self.notice.clear();
            self.open_dialog(Dialog::Export(String::new()));
        }
    }

    fn rows(&mut self, ui: &mut egui::Ui, dialect: Dialect) {
        let p = self.palette();
        if self.entries.is_empty() {
            ui.label(RichText::new("No matching messages.").color(p.muted));
            return;
        }
        let active = self.active();
        let mut execution_selection = None;
        let mut save = false;
        let rows: Vec<_> = self.entries.iter().zip(&self.message_details).collect();
        egui::ScrollArea::horizontal()
            .id_salt("message-columns")
            .auto_shrink(false)
            .show(ui, |ui| {
                let layout = &mut self.layout.timeline_columns;
                let table = Table::measure(ui, layout, false, &rows, |&(row, details), col| {
                    (message_text(dialect, row, details, col).to_owned(), 0.0)
                });
                let header = table.allocate(ui);
                save = table.header(ui, header, layout, &p);
                egui::ScrollArea::vertical()
                    .id_salt(("messages", self.selected, self.pages.len()))
                    .min_scrolled_height(rows_height(ui))
                    .max_height(rows_height(ui))
                    .auto_shrink(false)
                    .show_rows(ui, control::HEIGHT, rows.len(), |ui, range| {
                        for &(row, details) in &rows[range] {
                            let selected = self.selected_row == Some(row.id);
                            let arrival_t = theme::flash_factor(
                                self.motion.entry_arrivals.get(&row.id).copied(),
                                720.0,
                            );
                            let rect = table.allocate(ui);
                            let response =
                                message_button(ui, rect, row, details, dialect, selected);
                            paint_message(ui, dialect, row, &response, selected, arrival_t, &p);
                            let color = row_text_color(dialect, row, &p);
                            table.cells(ui, rect, &p, |cell, col| {
                                let text = RichText::new(message_text(dialect, row, details, col))
                                    .monospace()
                                    .color(color);
                                cell.add(egui::Label::new(text).truncate().selectable(false));
                            });
                            let can_report = active && Source::identify(dialect, row).is_some();
                            if response.clicked() || (can_report && response.secondary_clicked()) {
                                self.selected_row = Some(row.id);
                            }
                            if can_report {
                                response.context_menu(|ui| {
                                    if let Some(selection) = execution::menu(ui, dialect, row) {
                                        execution_selection = Some(selection);
                                    }
                                });
                            }
                        }
                    });
            });
        if save {
            self.persist_active_layout();
        }
        self.open_execution_for(dialect, execution_selection);
    }

    fn timeline_pagination(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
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
    }
}

fn message_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    row: &Entry,
    details: &MessageDetails,
    dialect: Dialect,
    selected: bool,
) -> egui::Response {
    let response = ui
        .interact(
            rect,
            ui.make_persistent_id(("message", row.id)),
            egui::Sense::click(),
        )
        .on_hover_text(format!("{} · {}", row.status, row.summary));
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::Button,
            true,
            selected,
            row_label(dialect, row, details),
        )
    });
    response
}

fn paint_message(
    ui: &egui::Ui,
    dialect: Dialect,
    row: &Entry,
    response: &egui::Response,
    selected: bool,
    arrival_t: f32,
    p: &Palette,
) {
    let rect = response.rect;
    let stripe = row_stripe_color(dialect, row, p);
    let fill = if selected {
        Some(p.accent_fill)
    } else if response.hovered() {
        Some(p.surface_elevated)
    } else {
        row_fill(dialect, row, arrival_t, stripe, p)
    };
    if let Some(fill) = fill {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::ZERO, fill);
    }
    paint_left_accent(ui, rect, 0.0, stripe, stroke::THICK);
}

fn message_text<'a>(
    dialect: Dialect,
    row: &'a Entry,
    details: &'a MessageDetails,
    column: MessageColumn,
) -> &'a str {
    match column {
        MessageColumn::Direction => {
            if row.direction == Direction::Received {
                "RX"
            } else {
                "TX"
            }
        }
        MessageColumn::Kind => &row.kind,
        MessageColumn::Seq => &row.seq,
        MessageColumn::Summary => &row.summary,
        MessageColumn::Status => &row.status,
        MessageColumn::Badge => entry_badge(dialect, row).map_or("", |(label, _)| label),
        _ => details.get(column.key()).map_or("", String::as_str),
    }
}

fn row_text_color(dialect: Dialect, row: &Entry, p: &Palette) -> Color32 {
    if is_heartbeat(row) {
        return p.muted;
    }
    match entry_severity(dialect, row) {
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

fn row_stripe_color(dialect: Dialect, row: &Entry, p: &Palette) -> Color32 {
    if is_heartbeat(row) {
        return p.border;
    }
    match entry_severity(dialect, row) {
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

fn row_fill(
    dialect: Dialect,
    row: &Entry,
    arrival_t: f32,
    stripe: Color32,
    p: &Palette,
) -> Option<Color32> {
    let base = match entry_severity(dialect, row) {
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

fn row_label(dialect: Dialect, row: &Entry, details: &MessageDetails) -> String {
    let clock = message_text(dialect, row, details, MessageColumn::Time);
    let side = message_text(dialect, row, details, MessageColumn::Direction);
    let message = message_name(dialect, &row.kind);
    format!(
        "{clock} {side}  {:>6}  {message} {} {}",
        row.seq, row.status, row.summary
    )
}
