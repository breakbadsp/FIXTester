use egui::{self, RichText};
use fix_dict::Version;
use fix_session::Role;
use fixtester_desktop::model::OrderKind;
use fixtester_desktop::model::execution::Action;
use fixtester_desktop::model::execution::automation::REQUESTS;
use fixtester_desktop::model::inspect::{BlotterOrder, Severity};
use fixtester_desktop::model::templates::{
    builtin_automation_presets, is_sell_side, side_badge_label,
};
use fixtester_desktop::store::SavedProfile;

use super::dialogs::{
    Dialog,
    execution::{self, ExecutionSelection},
};
use super::theme::{self, Palette};
use super::{Workspace, paint_left_accent};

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
        let p = self.palette();
        let title = if saved.profile.role == Role::Acceptor {
            format!("Incoming Orders Queue ({})", orders.len())
        } else {
            format!("Live Order Blotter ({})", orders.len())
        };
        let card = theme::card_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).strong().color(p.accent_bright));
                if self.chain_filter.is_some() && ui.small_button("Show all orders").clicked() {
                    self.chain_filter = None;
                }
            });
            egui::ScrollArea::vertical()
                .id_salt(("blotter-rows", saved.id))
                .max_height(136.0)
                .show(ui, |ui| {
                    if saved.profile.role == Role::Acceptor {
                        self.acceptor_queue_table(ui, saved.profile.version, &orders);
                    } else {
                        self.initiator_blotter_table(ui, &orders);
                    }
                });
        });
        paint_left_accent(ui, card.response.rect, p.accent, 2.5);
        ui.add_space(6.0);
    }

    fn acceptor_auto_strip(&mut self, ui: &mut egui::Ui, id: i64) {
        let p = self.palette();
        let running = self.sessions.is_running(id);
        let settings = self.automation.get(&id).cloned().unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            let (label, fg, fill, border) = if settings.enabled {
                ("AUTO ON", p.buy, p.buy_fill, p.buy)
            } else {
                ("AUTO OFF", p.muted, p.surface_recessed, p.border)
            };
            theme::pill_badge(ui, label, fg, fill, border);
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

    fn initiator_blotter_table(&mut self, ui: &mut egui::Ui, orders: &[BlotterOrder]) {
        let p = self.palette();
        let active = self.active();
        egui::Grid::new("init-blotter")
            .num_columns(6)
            .striped(true)
            .spacing([12.0, 4.0])
            .show(ui, |ui| {
                for heading in ["Symbol / Cust", "Side", "Fill", "Px", "Status", "Actions"] {
                    ui.label(RichText::new(heading).small().color(p.muted));
                }
                ui.end_row();
                for order in orders.iter().take(24) {
                    let sym_label = blotter_symbol_label(order);
                    if ui
                        .selectable_label(
                            self.selected_row == Some(order.latest_entry_id),
                            RichText::new(sym_label).monospace().strong(),
                        )
                        .clicked()
                    {
                        self.selected_row = Some(order.latest_entry_id);
                    }
                    side_badge(ui, &order.side, &p);
                    ui.monospace(format!("{}/{}", order.cum_qty, order.quantity));
                    ui.monospace(&order.price);
                    status_pill(ui, &order.status_badge, order.severity, &p);
                    ui.horizontal(|ui| {
                        let rpl_btn = if active {
                            theme::tinted_button(
                                RichText::new("Rpl").small().color(p.warn),
                                p.warn_fill,
                                p.warn,
                            )
                            .small()
                        } else {
                            egui::Button::new("Rpl").small()
                        };
                        if ui.add_enabled(active, rpl_btn).clicked() {
                            self.selected_row = Some(order.latest_order_entry_id);
                            self.open_order(OrderKind::Replace, true);
                        }
                        let cxl_btn = if active {
                            theme::tinted_button(
                                RichText::new("Cxl").small().color(p.sell_bright),
                                p.sell_fill,
                                p.sell,
                            )
                            .small()
                        } else {
                            egui::Button::new("Cxl").small()
                        };
                        if ui.add_enabled(active, cxl_btn).clicked() {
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
        let p = self.palette();
        let active = self.active();
        let mut selection: Option<ExecutionSelection> = None;
        egui::Grid::new("acc-queue")
            .num_columns(5)
            .striped(true)
            .spacing([12.0, 4.0])
            .show(ui, |ui| {
                for heading in ["Symbol / ID", "Terms", "Leaves", "Status", "Quick Respond"] {
                    ui.label(RichText::new(heading).small().color(p.muted));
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
                    let is_sell = is_sell_side(&order.side);
                    let side = side_badge_label(&order.side);
                    let side_color = if is_sell { p.sell_bright } else { p.buy };
                    ui.label(
                        RichText::new(format!("{side} {} @ {}", order.quantity, order.price))
                            .monospace()
                            .color(side_color),
                    );
                    ui.monospace(&order.leaves_qty);
                    status_pill(ui, &order.status_badge, order.severity, &p);
                    if let Some(choice) = self.quick_respond(ui, version, order, active, &p) {
                        selection = Some(choice);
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
        let row = self
            .entries
            .iter()
            .find(|entry| entry.id == order.latest_order_entry_id)?;
        let mut choice = None;
        ui.horizontal(|ui| {
            for (label, action, fg, fill, border) in [
                ("Ack", Action::Acknowledge, p.buy, p.buy_fill, p.buy),
                ("Part…", Action::PartialFill, p.rx, p.rx_fill, p.rx),
                (
                    "Fill",
                    Action::FullFill,
                    p.accent_bright,
                    p.accent_fill,
                    p.accent,
                ),
                ("Rej", Action::Reject, p.sell_bright, p.sell_fill, p.sell),
            ] {
                let btn = if active {
                    theme::tinted_button(
                        RichText::new(label).small().strong().color(fg),
                        fill,
                        border,
                    )
                    .small()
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

fn blotter_symbol_label(order: &BlotterOrder) -> String {
    let base = if order.customer.is_empty() {
        order.symbol.clone()
    } else {
        format!("{} ({})", order.symbol, order.customer)
    };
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

pub(super) fn side_badge(ui: &mut egui::Ui, side: &str, p: &Palette) {
    let (label, fg, fill, border) = match side {
        "1" => ("BUY", p.buy, p.buy_fill, p.buy),
        "2" => ("SELL", p.sell_bright, p.sell_fill, p.sell),
        "5" => ("SHORT", p.warn, p.warn_fill, p.warn),
        "6" => ("SHRT-EX", p.warn, p.warn_fill, p.warn),
        "B" => ("AS-DEF", p.rx, p.rx_fill, p.rx),
        "C" => ("OPP", p.rx, p.rx_fill, p.rx),
        _ => (side, p.muted, p.surface_recessed, p.border),
    };
    theme::pill_badge(ui, label, fg, fill, border);
}

pub(super) fn status_pill(ui: &mut egui::Ui, text: &str, severity: Severity, p: &Palette) {
    let (fg, fill, border) = match severity {
        Severity::Error => (p.sell_bright, p.sell_fill, p.sell),
        Severity::Warning => (p.warn, p.warn_fill, p.warn),
        Severity::Success => (p.buy, p.buy_fill, p.buy),
        Severity::Normal => (p.muted, p.surface_recessed, p.border),
    };
    theme::pill_badge(ui, &format!("[{text}]"), fg, fill, border);
}

pub(super) fn severity_color(severity: Severity, p: &Palette) -> egui::Color32 {
    match severity {
        Severity::Error => p.sell_bright,
        Severity::Warning => p.warn,
        Severity::Success => p.buy,
        Severity::Normal => p.muted,
    }
}
