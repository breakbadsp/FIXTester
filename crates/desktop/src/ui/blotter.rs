use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use egui::{self, RichText};
use fix_dict::Version;
use fix_session::Role;
use fixtester_desktop::design::{panel, space, stroke};
use fixtester_desktop::invalid;
use fixtester_desktop::model::OrderKind;
use fixtester_desktop::model::blotter::{BlotterColumn, ClickKind, ColumnLayout};
use fixtester_desktop::model::bulk::{self, BulkAction, BulkJob, BulkReport, ReplaceTicket};
use fixtester_desktop::model::execution::Action;
use fixtester_desktop::model::execution::automation::REQUESTS;
use fixtester_desktop::model::inspect::{BlotterOrder, Severity};
use fixtester_desktop::model::templates::builtin_automation_presets;
use fixtester_desktop::store::SavedProfile;

use super::dialogs::{
    BulkReplaceDraft, CancelAllDraft, Dialog,
    execution::{self, ExecutionSelection},
};
use super::kit::{self, ButtonKind, Tone};
use super::theme::{self, Palette};
use super::{Workspace, paint_left_accent};

/// A bulk send running on its own thread.
pub(super) struct BulkRun {
    id: i64,
    steps: usize,
    done: Arc<AtomicUsize>,
    result: mpsc::Receiver<BulkReport>,
}

impl Workspace {
    pub(super) fn blotter_section(&mut self, ui: &mut egui::Ui, saved: &SavedProfile) {
        let acceptor = saved.profile.role == Role::Acceptor;
        if acceptor {
            self.acceptor_auto_strip(ui, saved.id);
        }
        if !self.layout.show_blotter {
            return;
        }
        let orders: Vec<BlotterOrder> = self
            .blotter
            .iter()
            .filter(|o| o.incoming == acceptor)
            .cloned()
            .collect();
        let roots: Vec<&str> = orders.iter().map(|o| o.root_cl_ord_id.as_str()).collect();
        self.blotter_selection.retain_visible(&roots);
        if orders.is_empty() {
            return;
        }
        let p = self.palette();
        let title = if acceptor {
            format!("Incoming Orders Queue ({})", orders.len())
        } else {
            format!("Live Order Blotter ({})", orders.len())
        };
        let card = theme::card_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).strong().color(p.accent_bright));
                ui.menu_button("Columns", |ui| self.column_picker(ui));
            });
            if !acceptor {
                self.bulk_bar(ui, saved, &roots);
            }
            egui::ScrollArea::both()
                .id_salt(("blotter-rows", saved.id))
                .max_height(panel::MD)
                .show(ui, |ui| {
                    if acceptor {
                        self.acceptor_queue_table(ui, saved.profile.version, &orders);
                    } else {
                        self.initiator_blotter_table(ui, &orders, &roots);
                    }
                });
        });
        paint_left_accent(ui, card.response.rect, p.accent, stroke::THICK);
        ui.add_space(space::SM);
    }

    /// The Columns menu: a checkbox for each column, and up and down for each shown column.
    fn column_picker(&mut self, ui: &mut egui::Ui) {
        // A menu draws inactive widgets without a border; an unchecked box would vanish.
        let border = egui::Stroke::new(stroke::THIN, self.palette().border_strong);
        ui.visuals_mut().widgets.inactive.bg_stroke = border;
        let mut columns = self.layout.blotter_columns.clone();
        let shown = columns.visible().to_vec();
        egui::Grid::new("blotter-columns")
            .num_columns(3)
            .spacing([space::SM, space::XS])
            .show(ui, |ui| {
                for (at, &column) in shown.iter().enumerate() {
                    let mut on = true;
                    let fixed = column == BlotterColumn::Actions;
                    let check =
                        ui.add_enabled(!fixed, egui::Checkbox::new(&mut on, column.label()));
                    if fixed {
                        check.on_disabled_hover_text("Actions cannot be hidden.");
                    }
                    if !on {
                        columns.set_visible(column, false);
                    }
                    ui.horizontal(|ui| {
                        for (up, glyph, word, enabled) in [
                            (true, "Up", "up", at > 0),
                            (false, "Down", "down", at + 1 < shown.len()),
                        ] {
                            let button = ui.add_enabled(enabled, egui::Button::new(glyph).small());
                            let name = format!("Move {} {word}", column.label());
                            button.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::Button, enabled, &name)
                            });
                            if button.on_hover_text(&name).clicked() {
                                columns.shift(column, up);
                            }
                        }
                    });
                    ui.end_row();
                }
                for column in columns.hidden() {
                    let mut on = false;
                    if ui.checkbox(&mut on, column.label()).changed() && on {
                        columns.set_visible(column, true);
                    }
                    ui.end_row();
                }
            });
        if ui.button("Reset to default").clicked() {
            columns = ColumnLayout::default();
        }
        if columns != self.layout.blotter_columns {
            self.layout.blotter_columns = columns;
            self.persist_active_layout();
        }
    }

    /// Bulk Cancel and Replace over the selected rows or over every shown row.
    fn bulk_bar(&mut self, ui: &mut egui::Ui, saved: &SavedProfile, roots: &[&str]) {
        let p = self.palette();
        let active = self.active();
        let selected = self.blotter_selection.roots().clone();
        let all: BTreeSet<String> = roots.iter().map(|r| (*r).to_owned()).collect();
        let selected_count = bulk::eligible_count(&self.order_book, &selected);
        let all_count = bulk::eligible_count(&self.order_book, &all);
        let idle = self.bulk_run.is_none();
        let mut chosen = None;
        ui.horizontal_wrapped(|ui| {
            let groups = [
                (selected_count, "selected", &selected),
                (all_count, "all", &all),
            ];
            for (index, (count, scope, targets)) in groups.into_iter().enumerate() {
                if index > 0 {
                    ui.add_space(space::XXL);
                }
                let enabled = active && count > 0 && idle;
                for (kind, verb) in [
                    (ButtonKind::Destructive, "Cancel"),
                    (ButtonKind::Secondary, "Replace"),
                ] {
                    let text = RichText::new(format!("{verb} {scope} ({count})")).small();
                    let button = if enabled {
                        kit::button(&p, kind, text)
                    } else {
                        egui::Button::new(text)
                    };
                    if ui.add_enabled(enabled, button.small()).clicked() {
                        chosen = Some((verb, scope, targets.clone()));
                    }
                }
            }
        });
        if let Some(run) = self.bulk_run.as_ref().filter(|run| run.id == saved.id) {
            let done = run.done.load(Ordering::Relaxed);
            let text = format!("Sending {done} of {}…", run.steps);
            ui.label(RichText::new(text).small().color(p.muted));
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        } else if let Some(notice) = &self.bulk_notice {
            ui.label(RichText::new(notice).small().color(p.muted));
        }
        match chosen {
            Some(("Cancel", "selected", targets)) => {
                self.run_bulk(saved, &targets, &BulkAction::Cancel);
            }
            Some(("Cancel", _, targets)) => {
                self.open_dialog(Dialog::CancelAll(Box::new(CancelAllDraft {
                    id: saved.id,
                    session: saved.profile.name.clone(),
                    targets,
                })));
            }
            Some((_, scope, targets)) => {
                self.open_dialog(Dialog::BulkReplace(Box::new(BulkReplaceDraft {
                    id: saved.id,
                    scope,
                    targets,
                    ticket: ReplaceTicket::default(),
                })));
            }
            None => {}
        }
    }

    /// Plans `action` on the current order state (eligibility is checked now) and sends it on
    /// its own thread, so a session that is slow to confirm does not stop the frames.
    pub(super) fn run_bulk(
        &mut self,
        saved: &SavedProfile,
        targets: &BTreeSet<String>,
        action: &BulkAction,
    ) {
        if self.bulk_run.is_some() {
            return;
        }
        let job = match BulkJob::prepare(
            &self.bulk_gate,
            &self.store,
            saved.id,
            saved.profile.version,
            targets,
            action,
        ) {
            Ok(job) => job,
            Err(error) => {
                self.bulk_notice = Some(error.to_string());
                return;
            }
        };
        let session = self.sessions.handle(saved.id).map_err(|e| e.to_string());
        let send = self.bulk_send;
        let done = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&done);
        let (finished, result) = mpsc::channel();
        let steps = job.steps();
        std::thread::spawn(move || {
            let report = job.run(|message| {
                let outcome = session
                    .as_ref()
                    .map_err(invalid)
                    .and_then(|session| send(session, message));
                counter.fetch_add(1, Ordering::Relaxed);
                outcome
            });
            let _ = finished.send(report);
        });
        self.bulk_notice = None;
        self.bulk_run = Some(BulkRun {
            id: saved.id,
            steps,
            done,
            result,
        });
    }

    /// Takes the report of a finished bulk send.
    pub(super) fn poll_bulk(&mut self) {
        let Some(run) = &self.bulk_run else { return };
        let notice = match run.result.try_recv() {
            Ok(report) => report.notice(),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => "The bulk send stopped.".to_owned(),
        };
        if self.selected == Some(run.id) {
            self.bulk_notice = Some(notice);
        }
        self.bulk_run = None;
        self.refresh = true;
    }

    fn acceptor_auto_strip(&mut self, ui: &mut egui::Ui, id: i64) {
        let p = self.palette();
        let running = self.sessions.is_running(id);
        let settings = self.automation.get(&id).cloned().unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            let (label, tone) = if settings.enabled {
                ("AUTO ON", Tone::Positive)
            } else {
                ("AUTO OFF", Tone::Neutral)
            };
            kit::badge(ui, &p, tone, label);
            for ((_, name), rule) in REQUESTS.into_iter().zip(&settings.rules) {
                ui.label(
                    RichText::new(format!("{name}→{}", rule.response.label()))
                        .monospace()
                        .small()
                        .color(if settings.enabled {
                            p.accent_bright
                        } else {
                            p.muted
                        }),
                );
            }
            ui.menu_button("Presets", |ui| {
                let mut presets = builtin_automation_presets();
                presets.extend(self.automation_presets.iter().cloned());
                for preset in presets {
                    if ui
                        .add_enabled(!running, egui::Button::new(&preset.name))
                        .on_disabled_hover_text("Stop the listener to change automation.")
                        .clicked()
                    {
                        self.apply_automation_preset(id, &preset.settings);
                        ui.close();
                    }
                }
            });
            if ui.small_button("Rules…").clicked() {
                self.open_dialog(Dialog::Automation(id));
            }
        });
    }

    fn initiator_blotter_table(
        &mut self,
        ui: &mut egui::Ui,
        orders: &[BlotterOrder],
        roots: &[&str],
    ) {
        let p = self.palette();
        let active = self.active();
        let columns = self.layout.blotter_columns.visible().to_vec();
        let widths = numeric_widths(ui, &columns, orders);
        egui::Grid::new("init-blotter")
            .num_columns(columns.len() + 1)
            .striped(true)
            .spacing([space::MD, space::SM])
            .show(ui, |ui| {
                let all = self.blotter_selection.all_selected(roots);
                if kit::row_checkbox(ui, all, "Select all rows").clicked() {
                    self.blotter_selection.toggle_all(roots);
                }
                header_row(ui, &columns, &widths, &p);
                for order in orders {
                    let checked = self.blotter_selection.contains(&order.root_cl_ord_id);
                    let name = format!("Select {}", order.latest_cl_ord_id);
                    if kit::row_checkbox(ui, checked, &name).clicked() {
                        let modifiers = ui.input(|input| input.modifiers);
                        let kind = if modifiers.shift {
                            ClickKind::Range
                        } else if modifiers.command || modifiers.ctrl {
                            ClickKind::Toggle
                        } else {
                            ClickKind::Plain
                        };
                        self.blotter_selection
                            .click(roots, &order.root_cl_ord_id, kind);
                    }
                    let mut clicked = false;
                    for &column in &columns {
                        if column == BlotterColumn::Actions {
                            self.initiator_actions(ui, order, active, &p);
                        } else {
                            clicked |= self.cell(ui, column, order, &widths, &p);
                        }
                    }
                    if clicked {
                        self.show_order_chain(Some(order));
                    }
                    ui.end_row();
                }
            });
    }

    fn initiator_actions(
        &mut self,
        ui: &mut egui::Ui,
        order: &BlotterOrder,
        active: bool,
        p: &Palette,
    ) {
        ui.horizontal(|ui| {
            let rpl_btn = if active {
                kit::button(p, ButtonKind::Secondary, RichText::new("Rpl").small()).small()
            } else {
                egui::Button::new("Rpl").small()
            };
            if ui.add_enabled(active, rpl_btn).clicked() {
                self.selected_row = Some(order.latest_order_entry_id);
                self.open_order(OrderKind::Replace, true);
            }
            let cxl_btn = if active {
                kit::button(p, ButtonKind::Destructive, RichText::new("Cxl").small()).small()
            } else {
                egui::Button::new("Cxl").small()
            };
            if ui.add_enabled(active, cxl_btn).clicked() {
                self.selected_row = Some(order.latest_order_entry_id);
                self.open_order(OrderKind::Cancel, true);
            }
        });
    }

    /// One cell of a catalog column other than Actions. Returns true when the user clicks it:
    /// a click on a row shows the messages of its order.
    fn cell(
        &self,
        ui: &mut egui::Ui,
        column: BlotterColumn,
        order: &BlotterOrder,
        widths: &BTreeMap<BlotterColumn, f32>,
        p: &Palette,
    ) -> bool {
        let response = match column {
            BlotterColumn::ClOrdId => {
                let shown = self.order_chain.as_ref() == Some(&order.root_cl_ord_id);
                let text = RichText::new(&order.latest_cl_ord_id).monospace();
                ui.selectable_label(shown, text)
            }
            BlotterColumn::Symbol => ui.label(
                RichText::new(blotter_symbol_label(order))
                    .monospace()
                    .strong(),
            ),
            BlotterColumn::Side => side_badge(ui, &order.side, p),
            BlotterColumn::Status => status_pill(ui, &order.status_badge, order.severity, p),
            BlotterColumn::Time => ui.label(
                RichText::new(column.text(order))
                    .monospace()
                    .small()
                    .color(p.muted),
            ),
            _ if column.numeric() => numeric_cell(ui, value_text(column, order), widths[&column]),
            _ => ui.label(RichText::new(column.text(order)).monospace()),
        };
        response
            .interact(egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Show the messages of this order")
            .clicked()
    }

    fn acceptor_queue_table(
        &mut self,
        ui: &mut egui::Ui,
        version: Version,
        orders: &[BlotterOrder],
    ) {
        let p = self.palette();
        let active = self.active();
        let columns = self.layout.blotter_columns.visible().to_vec();
        let widths = numeric_widths(ui, &columns, orders);
        let mut selection: Option<ExecutionSelection> = None;
        egui::Grid::new("acc-queue")
            .num_columns(columns.len())
            .striped(true)
            .spacing([space::MD, space::SM])
            .show(ui, |ui| {
                header_row(ui, &columns, &widths, &p);
                for order in orders {
                    let mut clicked = false;
                    for &column in &columns {
                        if column != BlotterColumn::Actions {
                            clicked |= self.cell(ui, column, order, &widths, &p);
                        } else if let Some(choice) =
                            self.quick_respond(ui, version, order, active, &p)
                        {
                            selection = Some(choice);
                        }
                    }
                    if clicked {
                        self.show_order_chain(Some(order));
                    }
                    ui.end_row();
                }
            });
        if let Some(choice) = selection {
            self.selected_row = Some(choice.entry.id);
            self.open_execution_for(version, Some(choice));
        }
    }

    fn quick_respond(
        &self,
        ui: &mut egui::Ui,
        version: Version,
        order: &BlotterOrder,
        active: bool,
        p: &Palette,
    ) -> Option<ExecutionSelection> {
        let row = self.history_row(order.latest_order_entry_id)?;
        let mut choice = None;
        ui.horizontal(|ui| {
            for (label, action, tone) in [
                ("Ack", Action::Acknowledge, Tone::Positive),
                ("Part…", Action::PartialFill, Tone::Info),
                ("Fill", Action::FullFill, Tone::Accent),
                ("Rej", Action::Reject, Tone::Negative),
            ] {
                let btn = if active {
                    kit::tone_button(p, tone, RichText::new(label).small().strong()).small()
                } else {
                    egui::Button::new(label).small()
                };
                if ui.add_enabled(active, btn).clicked() {
                    choice = Some(ExecutionSelection {
                        entry: row.clone(),
                        child: None,
                        action,
                    });
                }
            }
            let more = ui.add_enabled_ui(active, |ui| {
                ui.menu_button("More…", |ui| execution::menu(ui, version, row))
                    .inner
                    .flatten()
            });
            choice = choice.take().or(more.inner);
        });
        choice
    }
}

/// Header labels of the shown columns; numeric headers are right-aligned like their cells.
fn header_row(
    ui: &mut egui::Ui,
    columns: &[BlotterColumn],
    widths: &BTreeMap<BlotterColumn, f32>,
    p: &Palette,
) {
    for column in columns {
        let text = header_text(*column).color(p.muted);
        match widths.get(column) {
            Some(width) => {
                numeric_cell(ui, text, *width);
            }
            None => {
                ui.label(text);
            }
        }
    }
    ui.end_row();
}

fn header_text(column: BlotterColumn) -> RichText {
    RichText::new(column.label()).small()
}

fn value_text(column: BlotterColumn, order: &BlotterOrder) -> RichText {
    RichText::new(column.text(order)).monospace()
}

/// Width of the widest header or value of each shown numeric column.
fn numeric_widths(
    ui: &egui::Ui,
    columns: &[BlotterColumn],
    orders: &[BlotterOrder],
) -> BTreeMap<BlotterColumn, f32> {
    let width = |text: RichText| {
        egui::WidgetText::from(text)
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Body,
            )
            .size()
            .x
    };
    columns
        .iter()
        .filter(|column| column.numeric())
        .map(|&column| {
            let widest = orders
                .iter()
                .map(|order| width(value_text(column, order)))
                .fold(width(header_text(column)), f32::max);
            (column, widest)
        })
        .collect()
}

/// A right-aligned cell of `width`, so the numbers of a column line up.
fn numeric_cell(ui: &mut egui::Ui, text: RichText, width: f32) -> egui::Response {
    let size = egui::vec2(width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.label(text)
        },
    )
    .inner
}

fn blotter_symbol_label(order: &BlotterOrder) -> String {
    let base = order.symbol.clone();
    if order.multileg {
        let tag = match order.mleg_asset.as_deref() {
            Some("futures") => "MLEG-FUT",
            _ => "MLEG-OPT",
        };
        format!("[{tag}] {base}")
    } else {
        base
    }
}

pub(super) fn side_badge(ui: &mut egui::Ui, side: &str, p: &Palette) -> egui::Response {
    let (label, tone) = match side {
        "1" => ("BUY", Tone::Positive),
        "2" => ("SELL", Tone::Negative),
        "5" => ("SHORT", Tone::Warning),
        "6" => ("SHRT-EX", Tone::Warning),
        "B" => ("AS-DEF", Tone::Info),
        "C" => ("OPP", Tone::Info),
        _ => (side, Tone::Neutral),
    };
    kit::badge(ui, p, tone, label)
}

pub(super) fn status_pill(
    ui: &mut egui::Ui,
    text: &str,
    severity: Severity,
    p: &Palette,
) -> egui::Response {
    let tone = match severity {
        Severity::Error => Tone::Negative,
        Severity::Warning => Tone::Warning,
        Severity::Success => Tone::Positive,
        Severity::Normal => Tone::Neutral,
    };
    kit::badge(ui, p, tone, &format!("[{text}]"))
}

pub(super) fn severity_color(severity: Severity, p: &Palette) -> egui::Color32 {
    match severity {
        Severity::Error => p.sell_bright,
        Severity::Warning => p.warn,
        Severity::Success => p.buy,
        Severity::Normal => p.muted,
    }
}
