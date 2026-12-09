use eframe::egui::{self, RichText};
use fix_dict::Version;
use fix_session::Role;
use fixtester_desktop::model::OrderKind;
use fixtester_desktop::model::execution::automation::REQUESTS;
use fixtester_desktop::model::execution::{Action, Context, Report};
use fixtester_desktop::model::inspect::{BlotterOrder, Severity};
use fixtester_desktop::model::templates::builtin_automation_presets;
use fixtester_desktop::store::SavedProfile;

use super::dialogs::Dialog;
use super::{ACCENT, BUY_GREEN, ERROR_RED, MUTED, SELL_RED, WARN_AMBER, Workspace};

impl Workspace {
    pub(super) fn blotter_section(&mut self, ui: &mut egui::Ui, saved: &SavedProfile) {
        if saved.profile.role == Role::Acceptor {
            self.acceptor_auto_strip(ui, saved.id);
        }
        if !self.layout.show_blotter {
            return;
        }
        let orders: Vec<BlotterOrder> = if saved.profile.role == Role::Acceptor {
            self.blotter
                .iter()
                .filter(|o| o.incoming)
                .cloned()
                .collect()
        } else {
            self.blotter
                .iter()
                .filter(|o| !o.incoming)
                .cloned()
                .collect()
        };
        if orders.is_empty() {
            return;
        }
        let title = if saved.profile.role == Role::Acceptor {
            format!("Incoming Orders Queue ({})", orders.len())
        } else {
            format!("Live Order Blotter ({})", orders.len())
        };
        ui.group(|ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.strong(title);
                if self.chain_filter.is_some() && ui.small_button("Show all orders").clicked() {
                    self.chain_filter = None;
                }
            });
            egui::ScrollArea::vertical()
                .id_salt(("blotter-rows", saved.id))
                .max_height(132.0)
                .show(ui, |ui| {
                    if saved.profile.role == Role::Acceptor {
                        self.acceptor_queue_table(ui, saved.profile.version, &orders);
                    } else {
                        self.initiator_blotter_table(ui, &orders);
                    }
                });
        });
        ui.add_space(4.0);
    }

    fn acceptor_auto_strip(&mut self, ui: &mut egui::Ui, id: i64) {
        let running = self.sessions.is_running(id);
        let settings = self.automation.get(&id).cloned().unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            let status_color = if settings.enabled { BUY_GREEN } else { MUTED };
            ui.label(
                RichText::new(if settings.enabled {
                    "AUTO ON:"
                } else {
                    "AUTO OFF:"
                })
                .strong()
                .small()
                .color(status_color),
            );
            for ((_, name), rule) in REQUESTS.into_iter().zip(&settings.rules) {
                ui.label(
                    RichText::new(format!("{name}→{}", rule.response.label()))
                        .monospace()
                        .small()
                        .color(if settings.enabled { ACCENT } else { MUTED }),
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
                self.dialog = Some(Dialog::Automation(id));
            }
        });
    }

    fn initiator_blotter_table(&mut self, ui: &mut egui::Ui, orders: &[BlotterOrder]) {
        let active = self.active();
        egui::Grid::new("init-blotter")
            .num_columns(6)
            .striped(true)
            .spacing([12.0, 4.0])
            .show(ui, |ui| {
                for heading in ["Symbol / Cust", "Side", "Fill", "Px", "Status", "Actions"] {
                    ui.label(RichText::new(heading).small().color(MUTED));
                }
                ui.end_row();
                for order in orders.iter().take(24) {
                    let sym_label = if order.customer.is_empty() {
                        order.symbol.clone()
                    } else {
                        format!("{} ({})", order.symbol, order.customer)
                    };
                    if ui
                        .selectable_label(
                            self.selected_row == Some(order.latest_entry_id),
                            RichText::new(sym_label).monospace().strong(),
                        )
                        .clicked()
                    {
                        self.selected_row = Some(order.latest_entry_id);
                    }
                    side_badge(ui, &order.side);
                    ui.monospace(format!("{}/{}", order.cum_qty, order.quantity));
                    ui.monospace(&order.price);
                    status_pill(ui, &order.status_badge, order.severity);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(active, egui::Button::new("Rpl").small())
                            .clicked()
                        {
                            self.selected_row = Some(order.latest_order_entry_id);
                            self.open_order(OrderKind::Replace, true);
                        }
                        if ui
                            .add_enabled(active, egui::Button::new("Cxl").small())
                            .clicked()
                        {
                            self.selected_row = Some(order.latest_order_entry_id);
                            self.open_order(OrderKind::Cancel, true);
                        }
                        if ui.small_button("Chain").clicked() {
                            self.chain_filter = Some(order.chain_entry_ids.clone());
                            self.selected_row = Some(order.latest_entry_id);
                        }
                    });
                    ui.end_row();
                }
            });
    }

    fn acceptor_queue_table(
        &mut self,
        ui: &mut egui::Ui,
        version: Version,
        orders: &[BlotterOrder],
    ) {
        let active = self.active();
        let mut trigger: Option<(i64, Action)> = None;
        egui::Grid::new("acc-queue")
            .num_columns(5)
            .striped(true)
            .spacing([12.0, 4.0])
            .show(ui, |ui| {
                for heading in ["Symbol / ID", "Terms", "Leaves", "Status", "Quick Respond"] {
                    ui.label(RichText::new(heading).small().color(MUTED));
                }
                ui.end_row();
                for order in orders.iter().take(24) {
                    if ui
                        .selectable_label(
                            self.selected_row == Some(order.latest_entry_id),
                            RichText::new(format!("{} · {}", order.symbol, order.latest_cl_ord_id))
                                .monospace()
                                .strong(),
                        )
                        .clicked()
                    {
                        self.selected_row = Some(order.latest_entry_id);
                    }
                    let side = if order.side == "2" { "SELL" } else { "BUY" };
                    ui.monospace(format!("{side} {} @ {}", order.quantity, order.price));
                    ui.monospace(&order.leaves_qty);
                    status_pill(ui, &order.status_badge, order.severity);
                    ui.horizontal(|ui| {
                        for (label, action) in [
                            ("Ack", Action::Acknowledge),
                            ("Part…", Action::PartialFill),
                            ("Fill", Action::FullFill),
                            ("Rej", Action::Reject),
                        ] {
                            if ui
                                .add_enabled(active, egui::Button::new(label).small())
                                .clicked()
                            {
                                trigger = Some((order.latest_order_entry_id, action));
                            }
                        }
                    });
                    ui.end_row();
                }
            });
        if let Some((entry_id, action)) = trigger {
            self.selected_row = Some(entry_id);
            self.trigger_quick_execution(version, entry_id, action);
        }
    }

    fn trigger_quick_execution(&mut self, version: Version, entry_id: i64, action: Action) {
        let Some(row) = self.entries.iter().find(|e| e.id == entry_id).cloned() else {
            return;
        };
        let draft = Context::read(version, &row).and_then(|ctx| Report::draft(&ctx, None, action));
        self.open_execution(Some(draft));
    }
}

pub(super) fn side_badge(ui: &mut egui::Ui, side: &str) {
    let (label, color) = match side {
        "1" => ("BUY", BUY_GREEN),
        "2" => ("SELL", SELL_RED),
        _ => (side, MUTED),
    };
    ui.label(
        RichText::new(label)
            .monospace()
            .small()
            .strong()
            .color(color),
    );
}

pub(super) fn status_pill(ui: &mut egui::Ui, text: &str, severity: Severity) {
    ui.label(
        RichText::new(format!("[{text}]"))
            .monospace()
            .small()
            .strong()
            .color(severity_color(severity)),
    );
}

pub(super) fn severity_color(severity: Severity) -> egui::Color32 {
    match severity {
        Severity::Error => ERROR_RED,
        Severity::Warning => WARN_AMBER,
        Severity::Success => BUY_GREEN,
        Severity::Normal => MUTED,
    }
}
