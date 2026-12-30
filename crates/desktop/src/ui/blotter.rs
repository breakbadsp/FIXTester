use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use egui::{self, RichText};
use fix_session::Role;
use fixtester_desktop::design::{space, stroke};
use fixtester_desktop::invalid;
use fixtester_desktop::model::OrderKind;
use fixtester_desktop::model::blotter::{BlotterColumn, ClickKind};
use fixtester_desktop::model::bulk::{self, BulkAction, BulkJob, BulkReport, ReplaceTicket};
use fixtester_desktop::model::dock::DockPanel;
use fixtester_desktop::model::execution::automation::REQUESTS;
use fixtester_desktop::model::execution::{ALL_ACTIONS, Action, ActionGroup};
use fixtester_desktop::model::inspect::{BlotterOrder, Severity};
use fixtester_desktop::model::templates::builtin_automation_presets;
use fixtester_desktop::status;
use fixtester_desktop::store::SavedProfile;

use super::Workspace;
use super::dialogs::{BulkReplaceDraft, CancelAllDraft, Dialog, execution::ExecutionSelection};
use super::dock::rows_height;
use super::kit::{self, ButtonKind, Tone};
use super::table::{self, Table};
use super::theme::Palette;

/// A bulk send running on its own thread.
pub(super) struct BulkRun {
    id: i64,
    steps: usize,
    done: Arc<AtomicUsize>,
    result: mpsc::Receiver<BulkReport>,
}

impl Workspace {
    /// The Orders panel: the orders that this session sent or received, newest state first.
    pub(super) fn orders_panel(&mut self, ui: &mut egui::Ui, saved: &SavedProfile) {
        let acceptor = saved.profile.role == Role::Acceptor;
        let orders: Vec<BlotterOrder> = self
            .blotter
            .iter()
            .filter(|o| o.incoming == acceptor)
            .cloned()
            .collect();
        let roots: Vec<&str> = orders.iter().map(|o| o.root_cl_ord_id.as_str()).collect();
        self.blotter_selection.retain_visible(&roots);
        let p = self.palette();
        let title = if acceptor {
            format!("Incoming Orders Queue ({})", orders.len())
        } else {
            format!("Live Order Blotter ({})", orders.len())
        };
        let selected = orders
            .iter()
            .find(|o| self.order_chain.as_ref() == Some(&o.root_cl_ord_id));
        ui.horizontal_wrapped(|ui| {
            self.grip(ui, DockPanel::Orders, Some(&title));
            if table::picker(ui, "Columns", &mut self.layout.blotter_columns, &p) {
                self.persist_active_layout();
            }
            if orders.is_empty() {
                return;
            }
            ui.separator();
            if let Some(order) = selected {
                ui.monospace(&order.latest_cl_ord_id);
                if acceptor && let Some(kind) = order.pending_incoming_kind.as_deref() {
                    let label = match kind {
                        "F" => "Pending 35=F",
                        "AC" => "Pending 35=AC",
                        _ => "Pending 35=G",
                    };
                    kit::badge(ui, &p, Tone::Warning, label);
                }
            }
            self.blotter_actions(ui, saved, selected);
        });
        if acceptor && !orders.is_empty() && self.layout.show_all_receiver_actions {
            ui.horizontal_wrapped(|ui| {
                self.receiver_secondary_actions(ui, saved, selected);
            });
        }
        if orders.is_empty() {
            ui.label(
                RichText::new(if acceptor {
                    "Orders from the counterparty show here."
                } else {
                    "Orders that you send show here."
                })
                .color(p.muted),
            );
            return;
        }
        if !acceptor {
            self.bulk_bar(ui, saved, &roots);
        }
        egui::ScrollArea::horizontal()
            .id_salt(("blotter-rows", saved.id))
            .auto_shrink(false)
            .show(ui, |ui| self.blotter_table(ui, saved, &orders, &roots));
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
            saved.profile.dialect(),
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

    pub(super) fn acceptor_auto_strip(&mut self, ui: &mut egui::Ui, id: i64) {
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
                    RichText::new(format!("{name}->{}", rule.response.label()))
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

    fn blotter_table(
        &mut self,
        ui: &mut egui::Ui,
        saved: &SavedProfile,
        orders: &[BlotterOrder],
        roots: &[&str],
    ) {
        let p = self.palette();
        let sender = saved.profile.role == Role::Initiator;
        let layout = &mut self.layout.blotter_columns;
        let table = Table::measure(ui, layout, sender, orders, |order, column| {
            let padding = match column {
                BlotterColumn::Side | BlotterColumn::Status => 2.0 * (space::SM + stroke::THIN),
                _ => 0.0,
            };
            (order_text(order, column), padding)
        });
        let header = table.allocate(ui);
        if sender {
            let all = self.blotter_selection.all_selected(roots);
            if table.checkbox(ui, header, all, "Select all rows").clicked() {
                self.blotter_selection.toggle_all(roots);
            }
        }
        if table.header(ui, header, layout, &p) {
            self.persist_active_layout();
        }
        egui::ScrollArea::vertical()
            .min_scrolled_height(rows_height(ui))
            .max_height(rows_height(ui))
            .auto_shrink(false)
            .show(ui, |ui| {
                for (at, order) in orders.iter().enumerate() {
                    let rect = table.allocate(ui);
                    let selected = self.order_chain.as_ref() == Some(&order.root_cl_ord_id);
                    if selected || at % 2 == 1 {
                        ui.painter().rect_filled(
                            rect,
                            egui::CornerRadius::ZERO,
                            if selected {
                                p.accent_fill
                            } else {
                                p.surface_recessed
                            },
                        );
                    }
                    if sender {
                        self.order_checkbox(ui, &table, rect, order, roots);
                    }
                    table.cells(ui, rect, &p, |cell, column| {
                        order_cell(cell, order, column, &p);
                    });
                    let id = ui.make_persistent_id((saved.id, &order.root_cl_ord_id));
                    let row = ui
                        .interact(table.data_rect(rect), id, egui::Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Click to inspect this order. Right-click for actions.");
                    row.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::Role::Button,
                            true,
                            selected,
                            &order.latest_cl_ord_id,
                        )
                    });
                    if row.clicked() || row.secondary_clicked() {
                        self.show_order_chain(Some(order));
                    }
                    if self.order_chain.as_ref() == Some(&order.root_cl_ord_id) {
                        egui::Popup::context_menu(&row).show(|ui| {
                            self.blotter_actions(ui, saved, Some(order));
                        });
                    }
                }
            });
    }

    fn order_checkbox(
        &mut self,
        ui: &mut egui::Ui,
        table: &Table<BlotterColumn>,
        rect: egui::Rect,
        order: &BlotterOrder,
        roots: &[&str],
    ) {
        let checked = self.blotter_selection.contains(&order.root_cl_ord_id);
        let name = format!("Select {}", order.latest_cl_ord_id);
        if table.checkbox(ui, rect, checked, &name).clicked() {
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
    }

    #[allow(clippy::too_many_lines)]
    fn blotter_actions(
        &mut self,
        ui: &mut egui::Ui,
        saved: &SavedProfile,
        order: Option<&BlotterOrder>,
    ) {
        let p = self.palette();
        let menu = egui::containers::menu::is_in_menu(ui);
        let active = self.active();
        if saved.profile.role == Role::Initiator {
            let entry = order
                .filter(|_| active && self.bulk_run.is_none())
                .and_then(|o| self.history_row(o.latest_order_entry_id));
            let target = entry.map(|row| row.id);
            for (label, kind, style) in [
                ("Replace…", OrderKind::Replace, ButtonKind::Secondary),
                ("Cancel…", OrderKind::Cancel, ButtonKind::Destructive),
            ] {
                let button = kit::button(&p, style, label).small();
                if ui.add_enabled(target.is_some(), button).clicked() {
                    if menu {
                        ui.close();
                    }
                    self.selected_row = target;
                    self.open_order(kind, true);
                }
            }
            return;
        }

        let dialect = saved.profile.dialect();
        let mut chosen_action: Option<Action> = None;
        let can_send = active && order.is_some();

        if menu {
            for &action in ALL_ACTIONS.iter().filter(|a| a.primary()) {
                let button = kit::tone_button(&p, action.tone(), action.label()).small();
                if ui
                    .add_enabled(can_send, button)
                    .on_hover_text(action.tooltip())
                    .clicked()
                {
                    ui.close();
                    chosen_action = Some(action);
                }
            }
            ui.separator();
            ui.add_enabled_ui(can_send, |ui| {
                ui.menu_button("More actions", |ui| {
                    for &action in ALL_ACTIONS.iter().filter(|a| !a.primary()) {
                        let button = kit::tone_button(&p, action.tone(), action.label()).small();
                        if ui.add(button).on_hover_text(action.tooltip()).clicked() {
                            ui.close();
                            chosen_action = Some(action);
                        }
                    }
                });
            });
        } else {
            let mut prev_group: Option<ActionGroup> = None;
            for &action in ALL_ACTIONS.iter().filter(|a| a.primary()) {
                let group = action.group();
                if prev_group.is_some_and(|g| g != group) {
                    ui.separator();
                }
                prev_group = Some(group);
                let button = kit::tone_button(&p, action.tone(), action.short_label()).small();
                if ui
                    .add_enabled(can_send, button)
                    .on_hover_text(action.tooltip())
                    .clicked()
                {
                    chosen_action = Some(action);
                }
            }
            ui.separator();
            if kit::toggle_chip(
                ui,
                &p,
                &mut self.layout.show_all_receiver_actions,
                "All actions",
            )
            .on_hover_text("Show or hide all 20 receiver response buttons on the toolbar")
            .changed()
            {
                self.persist_active_layout();
            }
        }

        if let (Some(action), Some(order)) = (chosen_action, order) {
            self.open_receiver_action(dialect, order, action);
        }
    }

    fn receiver_secondary_actions(
        &mut self,
        ui: &mut egui::Ui,
        saved: &SavedProfile,
        order: Option<&BlotterOrder>,
    ) {
        let p = self.palette();
        let dialect = saved.profile.dialect();
        let can_send = self.active() && order.is_some();
        let mut chosen_action: Option<Action> = None;
        let mut prev_group: Option<ActionGroup> = None;
        for &action in ALL_ACTIONS.iter().filter(|a| !a.primary()) {
            let group = action.group();
            if prev_group.is_some_and(|g| g != group) {
                ui.separator();
            }
            prev_group = Some(group);
            let button = kit::tone_button(&p, action.tone(), action.short_label()).small();
            if ui
                .add_enabled(can_send, button)
                .on_hover_text(action.tooltip())
                .clicked()
            {
                chosen_action = Some(action);
            }
        }
        if let (Some(action), Some(order)) = (chosen_action, order) {
            self.open_receiver_action(dialect, order, action);
        }
    }

    fn open_receiver_action(
        &mut self,
        dialect: fixtester_desktop::dialect::Dialect,
        order: &BlotterOrder,
        action: Action,
    ) {
        let target_id = order.target_entry_for(action);
        let row = self
            .history_row(target_id)
            .or_else(|| self.history_row(order.latest_order_entry_id))
            .cloned();
        if let Some(entry) = row {
            self.selected_row = Some(entry.id);
            self.open_execution_for(
                dialect,
                Some(ExecutionSelection {
                    entry,
                    child: None,
                    action,
                }),
            );
        }
    }
}

fn order_cell(cell: &mut egui::Ui, order: &BlotterOrder, column: BlotterColumn, p: &Palette) {
    match column {
        BlotterColumn::Side => {
            side_badge(cell, &order.side, p);
        }
        BlotterColumn::Status => {
            status_pill(cell, order, p);
        }
        _ => {
            let mut text = RichText::new(order_text(order, column)).monospace();
            if column == BlotterColumn::Time {
                text = text.color(p.muted);
            }
            if column == BlotterColumn::Symbol {
                text = text.strong();
            }
            cell.add(egui::Label::new(text).truncate().selectable(false));
        }
    }
}

fn order_text(order: &BlotterOrder, column: BlotterColumn) -> String {
    match column {
        BlotterColumn::Symbol => blotter_symbol_label(order),
        BlotterColumn::Side => status::side(&order.side).0.to_owned(),
        BlotterColumn::Status => format!("[{}]", order.status().0),
        _ => column.text(order),
    }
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
    let (label, tone) = status::side(side);
    kit::badge(ui, p, tone, label)
}

fn status_pill(ui: &mut egui::Ui, order: &BlotterOrder, p: &Palette) -> egui::Response {
    let (label, tone) = order.status();
    kit::badge(ui, p, tone, &format!("[{label}]"))
}

pub(super) fn severity_color(severity: Severity, p: &Palette) -> egui::Color32 {
    match severity {
        Severity::Error => p.sell_bright,
        Severity::Warning => p.warn,
        Severity::Success => p.buy,
        Severity::Normal => p.muted,
    }
}
