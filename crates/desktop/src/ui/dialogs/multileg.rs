use egui::{self, RichText};
use fix_dict::Version;
use fixtester_desktop::model::grouped::GROUP_ROWS_MAX;
use fixtester_desktop::model::multileg::{
    FUTURES_PRESETS, LegKind, MultilegAction, MultilegAssetClass, MultilegLeg, MultilegTicket,
    OPTIONS_PRESETS, fresh_multileg_id,
};
use fixtester_desktop::model::now;
use fixtester_desktop::transport::Send;

use super::{Workspace, additional, field};
use crate::ui::theme::{self, Palette};

pub(in crate::ui) struct MultilegDraft {
    pub(super) id: i64,
    pub(super) version: Version,
    pub(super) ticket: MultilegTicket,
    pub(super) additional: String,
    pub(super) keep_open: bool,
    pub(super) waiting: Option<u64>,
}

impl Workspace {
    pub(super) fn multileg_dialog(&mut self, ui: &mut egui::Ui, draft: &mut MultilegDraft) -> bool {
        let p = self.palette();
        mleg_header_bar(ui, draft, &p);
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt("mleg-ticket-scroll")
            .auto_shrink([false, true])
            .max_height((ui.ctx().content_rect().height() - 280.0).clamp(200.0, 460.0))
            .show(ui, |ui| {
                mleg_ticket_body(ui, draft, &p, &mut self.notice);
            });
        mleg_wire_preview(ui, draft, &p);
        self.mleg_submit_row(ui, draft, &p)
    }

    fn mleg_submit_row(
        &mut self,
        ui: &mut egui::Ui,
        draft: &mut MultilegDraft,
        p: &Palette,
    ) -> bool {
        ui.add_space(6.0);
        let (label, fg, fill, border) = match draft.ticket.action {
            MultilegAction::New => ("Send", p.buy, p.buy_fill, p.buy),
            MultilegAction::Replace => ("Send Replace", p.warn, p.warn_fill, p.warn),
            MultilegAction::Cancel => ("Send Cancel", p.sell_bright, p.sell_fill, p.sell),
        };
        let mut open = true;
        ui.horizontal(|ui| {
            if ui
                .add(theme::tinted_button(
                    RichText::new(label).strong().color(fg),
                    fill,
                    border,
                ))
                .clicked()
            {
                let time = now();
                let cl_ord_id = fresh_multileg_id(time);
                let result = draft
                    .ticket
                    .application_with_additional(draft.version, cl_ord_id, time, &draft.additional)
                    .and_then(|app| self.queue(draft.id, Send::Tags(app), ""));
                match result {
                    Ok(epoch) => {
                        draft.waiting = Some(epoch);
                        self.notice.clear();
                    }
                    Err(error) => self.notice = error.to_string(),
                }
            }
            if ui.button("Close").clicked() {
                open = false;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.checkbox(&mut draft.keep_open, "Keep open");
            });
        });
        open
    }
}

fn mleg_header_bar(ui: &mut egui::Ui, draft: &mut MultilegDraft, p: &Palette) {
    ui.horizontal_wrapped(|ui| {
        theme::pill_badge(
            ui,
            draft.version.begin_string(),
            p.accent_bright,
            p.accent_fill,
            p.accent,
        );
        theme::pill_badge(
            ui,
            &format!("35={}", draft.ticket.action.msg_type()),
            p.rx,
            p.rx_fill,
            p.rx,
        );
        for asset in [MultilegAssetClass::Options, MultilegAssetClass::Futures] {
            if ui
                .selectable_label(draft.ticket.asset_class == asset, asset.label())
                .clicked()
                && draft.ticket.asset_class != asset
            {
                let action = draft.ticket.action;
                let original = draft.ticket.original.clone();
                let order_id = draft.ticket.order_id.clone();
                draft.ticket = MultilegTicket::default_for(asset);
                draft.ticket.action = action;
                draft.ticket.original = original;
                draft.ticket.order_id = order_id;
            }
        }
        ui.separator();
        for action in [
            MultilegAction::New,
            MultilegAction::Replace,
            MultilegAction::Cancel,
        ] {
            ui.selectable_value(&mut draft.ticket.action, action, action.label());
        }
        if draft.ticket.action != MultilegAction::Cancel {
            let presets = match draft.ticket.asset_class {
                MultilegAssetClass::Options => OPTIONS_PRESETS,
                MultilegAssetClass::Futures => FUTURES_PRESETS,
            };
            ui.menu_button("Presets ▾", |ui| {
                for &(id, name) in presets {
                    if ui.button(name).clicked() {
                        draft.ticket.apply_preset(id);
                        ui.close();
                    }
                }
            });
        }
    });
}

fn mleg_ticket_body(
    ui: &mut egui::Ui,
    draft: &mut MultilegDraft,
    p: &Palette,
    notice: &mut String,
) {
    if draft.ticket.action != MultilegAction::New {
        theme::card_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new("mleg-ref-grid")
                .num_columns(4)
                .spacing([10.0, 5.0])
                .show(ui, |ui| {
                    let lbl41 = ui.label("OrigClOrdID (41)");
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.ticket.original)
                            .desired_width(180.0)
                            .char_limit(128),
                    )
                    .labelled_by(lbl41.id);
                    let lbl37 = ui.label("OrderID (37)");
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.ticket.order_id)
                            .desired_width(150.0)
                            .char_limit(64)
                            .hint_text("optional"),
                    )
                    .labelled_by(lbl37.id);
                    ui.end_row();
                });
        });
        ui.add_space(4.0);
    }
    match draft.ticket.asset_class {
        MultilegAssetClass::Options => options_strategy_card(ui, draft, p),
        MultilegAssetClass::Futures => futures_strategy_card(ui, draft, p),
    }
    ui.add_space(4.0);
    if draft.ticket.action == MultilegAction::Cancel {
        mleg_cancel_summary(ui, &draft.ticket, p);
    } else {
        match draft.ticket.asset_class {
            MultilegAssetClass::Options => options_legs_section(ui, draft, p),
            MultilegAssetClass::Futures => futures_legs_section(ui, draft, p),
        }
    }
    ui.add_space(4.0);
    additional::show(ui, &mut draft.additional, notice);
}

fn options_strategy_card(ui: &mut egui::Ui, draft: &mut MultilegDraft, p: &Palette) {
    let t = &mut draft.ticket;
    theme::card_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("Options Strategy · Pricing, Capacity (528) & Reporting (563)")
                .strong()
                .small()
                .color(p.accent_bright),
        );
        egui::Grid::new("mleg-opt-strategy")
            .num_columns(4)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                let s_lbl = ui.label("Strategy symbol");
                ui.add(egui::TextEdit::singleline(&mut t.symbol).desired_width(140.0))
                    .labelled_by(s_lbl.id);
                let q_lbl = ui.label("Strategy quantity");
                ui.add(egui::TextEdit::singleline(&mut t.quantity).desired_width(110.0))
                    .labelled_by(q_lbl.id);
                ui.end_row();

                ui.label("Side (54)");
                ui.horizontal(|ui| {
                    for (code, text) in [("1", "Buy"), ("2", "Sell"), ("B", "AsDef")] {
                        if ui.selectable_label(t.side == code, text).clicked() {
                            t.side = code.into();
                        }
                    }
                });
                if t.action != MultilegAction::Cancel {
                    ui.label("OrdType (40)");
                    ui.horizontal(|ui| {
                        for (code, text) in [("2", "Limit"), ("1", "Market")] {
                            if ui.selectable_label(t.order_type == code, text).clicked() {
                                t.order_type = code.into();
                            }
                        }
                    });
                }
                ui.end_row();

                if t.action != MultilegAction::Cancel {
                    options_pricing_and_clearing_rows(ui, t, p);
                }

                let cfi_lbl = ui.label("Strategy CFI override");
                ui.add(
                    egui::TextEdit::singleline(&mut t.cfi)
                        .desired_width(110.0)
                        .char_limit(6)
                        .hint_text("OMXXXN"),
                )
                .labelled_by(cfi_lbl.id);
                let acc_lbl = ui.label("Account (1)");
                ui.add(egui::TextEdit::singleline(&mut t.account).desired_width(120.0))
                    .labelled_by(acc_lbl.id);
                ui.end_row();
            });
        mleg_extra_routing_collapse(ui, t, draft.version, "opt-routing");
    });
}

fn options_pricing_and_clearing_rows(ui: &mut egui::Ui, t: &mut MultilegTicket, p: &Palette) {
    let px_lbl = ui.label("Net limit price");
    ui.horizontal(|ui| {
        ui.add_enabled(
            t.order_type == "2",
            egui::TextEdit::singleline(&mut t.price)
                .desired_width(96.0)
                .hint_text("-1.25 / 2.50"),
        )
        .labelled_by(px_lbl.id);
        net_price_badge(ui, &t.price, p);
    });
    ui.label("TIF (59)");
    tif_combo(ui, "opt-tif", &mut t.time_in_force);
    ui.end_row();

    ui.label("Capacity (528)");
    ui.horizontal(|ui| {
        for (code, text) in [("A", "Agency"), ("P", "Princ"), ("G", "Prop"), ("", "—")] {
            if ui
                .selectable_label(t.order_capacity == code, text)
                .clicked()
            {
                t.order_capacity = code.into();
            }
        }
    });
    ui.label("RptType (563)");
    ui.horizontal(|ui| {
        for (code, text) in [("1", "Both"), ("0", "Strat"), ("2", "Legs"), ("", "—")] {
            if ui.selectable_label(t.rpt_type_req == code, text).clicked() {
                t.rpt_type_req = code.into();
            }
        }
    });
    ui.end_row();
}

fn futures_strategy_card(ui: &mut egui::Ui, draft: &mut MultilegDraft, p: &Palette) {
    let t = &mut draft.ticket;
    theme::card_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("Futures Spread · Direction per Leg (54=B) & Venue Routing")
                .strong()
                .small()
                .color(p.accent_bright),
        );
        egui::Grid::new("mleg-fut-strategy")
            .num_columns(4)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                let s_lbl = ui.label("Strategy symbol");
                ui.add(egui::TextEdit::singleline(&mut t.symbol).desired_width(140.0))
                    .labelled_by(s_lbl.id);
                let q_lbl = ui.label("Strategy quantity");
                ui.add(egui::TextEdit::singleline(&mut t.quantity).desired_width(110.0))
                    .labelled_by(q_lbl.id);
                ui.end_row();

                ui.label("Side (54)");
                ui.horizontal(|ui| {
                    for (code, text) in [("B", "AsDef"), ("1", "Buy"), ("2", "Sell"), ("C", "Opp")]
                    {
                        if ui.selectable_label(t.side == code, text).clicked() {
                            t.side = code.into();
                        }
                    }
                });
                if t.action != MultilegAction::Cancel {
                    ui.label("OrdType (40)");
                    ui.horizontal(|ui| {
                        for (code, text) in
                            [("2", "Lmt"), ("1", "Mkt"), ("3", "Stp"), ("4", "StpLmt")]
                        {
                            if ui.selectable_label(t.order_type == code, text).clicked() {
                                t.order_type = code.into();
                            }
                        }
                    });
                }
                ui.end_row();

                if t.action != MultilegAction::Cancel {
                    futures_pricing_row(ui, t);
                }

                let cfi_lbl = ui.label("Strategy CFI override");
                ui.add(
                    egui::TextEdit::singleline(&mut t.cfi)
                        .desired_width(110.0)
                        .char_limit(6)
                        .hint_text("FMXXS"),
                )
                .labelled_by(cfi_lbl.id);
                let ex_lbl = ui.label("ExDest (100)");
                ui.add(
                    egui::TextEdit::singleline(&mut t.ex_destination)
                        .desired_width(110.0)
                        .hint_text("XCME / XEUR"),
                )
                .labelled_by(ex_lbl.id);
                ui.end_row();
            });
        mleg_extra_routing_collapse(ui, t, draft.version, "fut-routing");
    });
}

fn futures_pricing_row(ui: &mut egui::Ui, t: &mut MultilegTicket) {
    let px_lbl = ui.label("Net limit price");
    ui.add_enabled(
        matches!(t.order_type.as_str(), "2" | "4"),
        egui::TextEdit::singleline(&mut t.price)
            .desired_width(110.0)
            .hint_text("-0.25 / 0.50"),
    )
    .labelled_by(px_lbl.id);
    ui.label("TIF (59)");
    tif_combo(ui, "fut-tif", &mut t.time_in_force);
    ui.end_row();
    if matches!(t.order_type.as_str(), "3" | "4") {
        let stp_lbl = ui.label("StopPx (99)");
        ui.add(egui::TextEdit::singleline(&mut t.stop_price).desired_width(110.0))
            .labelled_by(stp_lbl.id);
        ui.end_row();
    }
}

fn mleg_extra_routing_collapse(
    ui: &mut egui::Ui,
    t: &mut MultilegTicket,
    version: Version,
    id: &str,
) {
    egui::CollapsingHeader::new("Routing, Customer (453), SubType & Text")
        .id_salt(id)
        .default_open(false)
        .show(ui, |ui| {
            egui::Grid::new((id, "grid"))
                .num_columns(4)
                .spacing([8.0, 5.0])
                .show(ui, |ui| {
                    field(ui, "HandlInst (21)", &mut t.handl_inst, 4);
                    if version == Version::Fix44 {
                        field(ui, "SubType (762)", &mut t.strategy_sub_type, 16);
                    }
                    field(ui, "Customer (453)", &mut t.customer, 64);
                    field(ui, "SecExch (207)", &mut t.security_exchange, 16);
                    field(ui, "Currency (15)", &mut t.currency, 8);
                    field(ui, "Text (58)", &mut t.text, 128);
                    if t.time_in_force == "6" {
                        field(ui, "ExpireDate (432)", &mut t.expire_date, 8);
                    }
                });
        });
}

fn options_legs_section(ui: &mut egui::Ui, draft: &mut MultilegDraft, p: &Palette) {
    let legs = &mut draft.ticket.legs;
    let mut remove = None;
    let can_remove = legs.len() > 2;
    theme::card_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Options / Equity Legs (555={})", legs.len()))
                    .strong()
                    .small()
                    .color(p.accent_bright),
            );
            if ui
                .add_enabled(
                    legs.len() < GROUP_ROWS_MAX,
                    egui::Button::new("+ Add leg").small(),
                )
                .clicked()
            {
                let sym = draft.ticket.symbol.clone();
                legs.push(MultilegLeg {
                    symbol: sym,
                    ..MultilegLeg::option(LegKind::Call, "1", "200", "20270115", "1")
                });
            }
        });
        for (idx, leg) in legs.iter_mut().enumerate() {
            let num = idx + 1;
            ui.push_id(("opt-leg", idx), |ui| {
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("Leg {num}"));
                    for kind in [LegKind::Call, LegKind::Put, LegKind::Equity] {
                        if ui
                            .selectable_label(leg.kind == kind, kind.label())
                            .clicked()
                        {
                            leg.kind = kind;
                            if kind == LegKind::Equity {
                                leg.maturity.clear();
                                leg.strike.clear();
                                leg.position_effect.clear();
                                leg.covered.clear();
                            } else if leg.position_effect.is_empty() {
                                leg.position_effect = "O".into();
                            }
                        }
                    }
                    for (code, text) in [("1", "Buy"), ("2", "Sell")] {
                        if ui.selectable_label(leg.side == code, text).clicked() {
                            leg.side = code.into();
                        }
                    }
                    if ui
                        .add_enabled(can_remove, egui::Button::new("Remove").small())
                        .clicked()
                    {
                        remove = Some(idx);
                    }
                });
                options_leg_fields_row(ui, leg, num);
            });
        }
    });
    if let Some(idx) = remove {
        draft.ticket.legs.remove(idx);
    }
}

fn options_leg_fields_row(ui: &mut egui::Ui, leg: &mut MultilegLeg, num: usize) {
    ui.horizontal_wrapped(|ui| {
        let s_lbl = ui.label(format!("Leg {num} symbol"));
        ui.add(egui::TextEdit::singleline(&mut leg.symbol).desired_width(82.0))
            .labelled_by(s_lbl.id);
        if leg.kind.needs_maturity() {
            let m_lbl = ui.label(format!("Leg {num} maturity"));
            ui.add(
                egui::TextEdit::singleline(&mut leg.maturity)
                    .desired_width(86.0)
                    .hint_text("YYYYMMDD"),
            )
            .labelled_by(m_lbl.id);
        }
        if leg.kind.is_option() {
            let k_lbl = ui.label(format!("Leg {num} strike"));
            ui.add(egui::TextEdit::singleline(&mut leg.strike).desired_width(68.0))
                .labelled_by(k_lbl.id);
        }
        let r_lbl = ui.label("Ratio");
        ui.add(egui::TextEdit::singleline(&mut leg.ratio).desired_width(44.0))
            .labelled_by(r_lbl.id);
        if leg.kind.is_option() {
            ui.label("564:");
            for (code, text) in [("O", "Open"), ("C", "Close"), ("", "—")] {
                if ui
                    .selectable_label(leg.position_effect == code, text)
                    .clicked()
                {
                    leg.position_effect = code.into();
                }
            }
            ui.label("565:");
            for (code, text) in [("", "—"), ("0", "Cov"), ("1", "Unc")] {
                if ui.selectable_label(leg.covered == code, text).clicked() {
                    leg.covered = code.into();
                }
            }
        } else {
            let p_lbl = ui.label("TiePx (566)");
            ui.add(egui::TextEdit::singleline(&mut leg.leg_price).desired_width(72.0))
                .labelled_by(p_lbl.id);
        }
    });
}

fn futures_legs_section(ui: &mut egui::Ui, draft: &mut MultilegDraft, p: &Palette) {
    let legs = &mut draft.ticket.legs;
    let mut remove = None;
    let can_remove = legs.len() > 2;
    theme::card_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Futures Legs (555={})", legs.len()))
                    .strong()
                    .small()
                    .color(p.accent_bright),
            );
            if ui
                .add_enabled(
                    legs.len() < GROUP_ROWS_MAX,
                    egui::Button::new("+ Add leg").small(),
                )
                .clicked()
            {
                legs.push(MultilegLeg::future("ES", "1", "202709", "1"));
            }
        });
        for (idx, leg) in legs.iter_mut().enumerate() {
            let num = idx + 1;
            leg.kind = LegKind::Future;
            ui.push_id(("fut-leg", idx), |ui| {
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("Leg {num}"));
                    for (code, text) in [("1", "Buy"), ("2", "Sell")] {
                        if ui.selectable_label(leg.side == code, text).clicked() {
                            leg.side = code.into();
                        }
                    }
                    let s_lbl = ui.label(format!("Leg {num} symbol"));
                    ui.add(egui::TextEdit::singleline(&mut leg.symbol).desired_width(82.0))
                        .labelled_by(s_lbl.id);
                    let m_lbl = ui.label(format!("Leg {num} maturity"));
                    ui.add(
                        egui::TextEdit::singleline(&mut leg.maturity)
                            .desired_width(82.0)
                            .hint_text("YYYYMM"),
                    )
                    .labelled_by(m_lbl.id);
                    let r_lbl = ui.label("Ratio");
                    ui.add(egui::TextEdit::singleline(&mut leg.ratio).desired_width(44.0))
                        .labelled_by(r_lbl.id);
                    let ex_lbl = ui.label("Exch (616)");
                    ui.add(egui::TextEdit::singleline(&mut leg.leg_exchange).desired_width(60.0))
                        .labelled_by(ex_lbl.id);
                    if ui
                        .add_enabled(can_remove, egui::Button::new("Remove").small())
                        .clicked()
                    {
                        remove = Some(idx);
                    }
                });
            });
        }
    });
    if let Some(idx) = remove {
        draft.ticket.legs.remove(idx);
    }
}

fn mleg_cancel_summary(ui: &mut egui::Ui, ticket: &MultilegTicket, p: &Palette) {
    theme::recessed_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new(
                "35=F (OrderCancelRequest) cancels the multileg strategy by OrigClOrdID (41), Symbol (55), 167=MLEG, and CFI (461).",
            )
            .small()
            .color(p.muted),
        );
        if !ticket.legs.is_empty() {
            ui.add_space(2.0);
            for (i, leg) in ticket.legs.iter().enumerate() {
                let side = if leg.side == "2" { "SELL" } else { "BUY" };
                let desc = format!(
                    "Leg {}: {side} {}× {} {} {} {}",
                    i + 1,
                    leg.ratio,
                    leg.symbol,
                    leg.kind.label(),
                    leg.maturity,
                    leg.strike
                );
                ui.label(RichText::new(desc.trim()).monospace().small().color(p.muted));
            }
        }
    });
}

fn net_price_badge(ui: &mut egui::Ui, price: &str, p: &Palette) {
    let trimmed = price.trim();
    if let Ok(val) = trimmed.parse::<f64>() {
        let (lbl, fg, fill, border) = if val < 0.0 {
            ("CREDIT", p.buy, p.buy_fill, p.buy)
        } else if val > 0.0 {
            ("DEBIT", p.warn, p.warn_fill, p.warn)
        } else {
            ("EVEN", p.muted, p.surface_recessed, p.border)
        };
        theme::pill_badge(ui, lbl, fg, fill, border);
    }
}

fn tif_combo(ui: &mut egui::Ui, id: &str, tif: &mut String) {
    let label = match tif.as_str() {
        "0" => "0 · Day",
        "1" => "1 · GTC",
        "2" => "2 · OPG",
        "3" => "3 · IOC",
        "4" => "4 · FOK",
        "6" => "6 · GTD",
        "7" => "7 · CLS",
        _ => "Auto",
    };
    egui::ComboBox::from_id_salt(id)
        .selected_text(label)
        .width(96.0)
        .show_ui(ui, |ui| {
            for (code, text) in [
                ("0", "0 · Day"),
                ("1", "1 · GTC"),
                ("3", "3 · IOC"),
                ("4", "4 · FOK"),
                ("2", "2 · OPG"),
                ("7", "7 · CLS"),
                ("6", "6 · GTD"),
                ("", "Auto"),
            ] {
                if ui.selectable_label(tif == code, text).clicked() {
                    *tif = code.into();
                }
            }
        });
}

fn mleg_wire_preview(ui: &mut egui::Ui, draft: &MultilegDraft, p: &Palette) {
    ui.add_space(4.0);
    let preview = draft.ticket.wire_preview(draft.version, &draft.additional);
    theme::recessed_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(preview).monospace().small().color(p.muted));
    });
}
