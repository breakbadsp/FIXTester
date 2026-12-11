use eframe::egui::{self, RichText};
use fix_dict::Version;
use fixtester_desktop::model::templates::{OPTIONAL_ORDER_FIELDS, OrderTemplate};
use fixtester_desktop::model::{Order, OrderKind, OrderValues};
use fixtester_desktop::transport::Send;

use super::{OrderDraft, OrderPanelMode, Workspace, additional, field};
use crate::ui::theme::{self, Palette};

impl Workspace {
    pub(super) fn order_dialog(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) -> bool {
        let kind = draft.order.kind;
        if kind == OrderKind::New {
            self.order_template_bar(ui, draft);
            match draft.panel {
                OrderPanelMode::Customize => self.customize_fields_panel(ui),
                OrderPanelMode::SaveTemplate => self.save_template_inline(ui, draft),
                OrderPanelMode::None => {}
            }
            ui.separator();
        }
        self.order_core_fields(ui, draft);
        if kind == OrderKind::New {
            self.order_optional_fields(ui, draft);
        }
        if draft.selected_reference && ui.link("Enter original details manually").clicked() {
            draft.order = Order::new(kind, OrderValues::default(), String::new());
            draft.selected_reference = false;
            self.notice.clear();
        }
        if !draft.order.carried().is_empty() {
            egui::CollapsingHeader::new("Carried FIX fields").show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(96.0)
                    .show(ui, |ui| {
                        for (tag, value) in draft.order.carried() {
                            ui.monospace(format!("{tag}={value}"));
                        }
                    });
            });
        }
        additional::show(ui, &mut draft.additional, &mut self.notice);
        let p = self.palette();
        wire_preview_box(ui, &draft.order, draft.version, &draft.additional, &p);
        self.order_submit_row(ui, draft)
    }

    fn order_template_bar(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let p = self.palette();
        ui.horizontal_wrapped(|ui| {
            theme::pill_badge(
                ui,
                draft.version.begin_string(),
                p.accent_bright,
                p.accent_fill,
                p.accent,
            );
            let mut chosen: Option<OrderTemplate> = None;
            egui::ComboBox::from_id_salt("order-template-picker")
                .selected_text(if draft.template_name.is_empty() {
                    "Template: Recalled defaults"
                } else {
                    draft.template_name.as_str()
                })
                .width(185.0)
                .show_ui(ui, |ui| {
                    for tpl in &self.order_templates {
                        if ui
                            .selectable_label(draft.template_name == tpl.name, &tpl.name)
                            .clicked()
                        {
                            chosen = Some(tpl.clone());
                        }
                    }
                });
            if let Some(tpl) = chosen {
                draft.template_name = tpl.name;
                draft.order.values = tpl.values;
                draft.recalled_symbol.clone_from(&draft.order.values.symbol);
                draft.additional = tpl.additional;
                self.notice.clear();
            }
            let customize_on = draft.panel == OrderPanelMode::Customize;
            if ui
                .selectable_label(customize_on, "Customize fields")
                .on_hover_text("Show or hide frequent optional FIX fields")
                .clicked()
            {
                draft.panel = if customize_on {
                    OrderPanelMode::None
                } else {
                    OrderPanelMode::Customize
                };
            }
            let save_on = draft.panel == OrderPanelMode::SaveTemplate;
            if ui.selectable_label(save_on, "Save template").clicked() {
                draft.panel = if save_on {
                    OrderPanelMode::None
                } else {
                    if draft.save_name.is_empty() && !draft.order.values.symbol.is_empty() {
                        let side = if draft.order.values.side == "2" {
                            "Sell"
                        } else {
                            "Buy"
                        };
                        draft.save_name = format!("{} {side}", draft.order.values.symbol);
                    }
                    OrderPanelMode::SaveTemplate
                };
            }
        });
    }

    fn customize_fields_panel(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        theme::recessed_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Toggle frequent optional FIX fields to show in New Order:")
                    .small()
                    .color(p.muted),
            );
            let mut changed = false;
            egui::Grid::new("customize-fields-grid")
                .num_columns(2)
                .spacing([14.0, 4.0])
                .show(ui, |ui| {
                    for pair in OPTIONAL_ORDER_FIELDS.chunks(2) {
                        for &(tag, label, _) in pair {
                            let mut shown = self.layout.visible_optional_tags.contains(&tag);
                            if ui
                                .checkbox(&mut shown, format!("{label} ({tag})"))
                                .changed()
                            {
                                if shown {
                                    self.layout.visible_optional_tags.push(tag);
                                } else {
                                    self.layout.visible_optional_tags.retain(|t| *t != tag);
                                }
                                changed = true;
                            }
                        }
                        ui.end_row();
                    }
                });
            if changed {
                self.persist_active_layout();
            }
        });
    }

    fn save_template_inline(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        ui.horizontal(|ui| {
            ui.label("Name");
            ui.add(
                egui::TextEdit::singleline(&mut draft.save_name)
                    .desired_width(175.0)
                    .char_limit(64)
                    .hint_text("e.g. AAPL Limit Day"),
            );
            if ui.button("Save").clicked() {
                let tpl = OrderTemplate {
                    id: None,
                    name: draft.save_name.trim().to_owned(),
                    values: draft.order.values.clone(),
                    additional: draft.additional.clone(),
                };
                match self.store.save_order_template(&tpl) {
                    Ok(_) => {
                        draft.template_name = tpl.name;
                        draft.panel = OrderPanelMode::None;
                        self.reload_templates();
                        self.notice = "Saved order template.".into();
                    }
                    Err(error) => self.notice = error.to_string(),
                }
            }
        });
    }

    fn order_core_fields(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let kind = draft.order.kind;
        egui::Grid::new("order")
            .num_columns(2)
            .spacing([14.0, 6.0])
            .show(ui, |ui| {
                if draft.selected_reference {
                    ui.label("OrigClOrdID (read-only)");
                    ui.monospace(&draft.order.original);
                    ui.end_row();
                } else if kind != OrderKind::New {
                    field(ui, "OrigClOrdID", &mut draft.order.original, 128);
                }
                let symbol = field(ui, "Symbol", &mut draft.order.values.symbol, 64);
                if kind == OrderKind::New {
                    if draft.focus {
                        symbol.request_focus();
                    }
                    if symbol.lost_focus() && draft.order.values.symbol != draft.recalled_symbol {
                        draft.recalled_symbol.clone_from(&draft.order.values.symbol);
                        match self
                            .store
                            .last_values(draft.id, Some(&draft.order.values.symbol))
                        {
                            Ok(Some(saved)) => draft.order.values = saved,
                            Ok(None) => draft.order.values.price.clear(),
                            Err(error) => self.notice = error.to_string(),
                        }
                    }
                }
                let p = self.palette();
                side_row(ui, &mut draft.order.values.side, &p);
                if kind != OrderKind::Cancel {
                    order_type_row(ui, &mut draft.order.values.order_type);
                }
                field(ui, "Quantity", &mut draft.order.values.quantity, 24);
                if kind != OrderKind::Cancel {
                    pricing_rows(ui, draft);
                    tif_rows(ui, &mut draft.order.values);
                }
                if kind == OrderKind::New {
                    customer_field(ui, draft.version, &mut draft.order.values.customer);
                }
            });
        draft.focus = false;
    }

    fn order_optional_fields(&self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let visible = &self.layout.visible_optional_tags;
        if visible.is_empty() {
            return;
        }
        egui::Grid::new("order-optional")
            .num_columns(2)
            .spacing([14.0, 5.0])
            .show(ui, |ui| {
                for &(tag, label, hint) in OPTIONAL_ORDER_FIELDS {
                    if !visible.contains(&tag) {
                        continue;
                    }
                    let entry = draft.order.values.optional.entry(tag).or_default();
                    let lbl = ui.label(format!("{label} ({tag})"));
                    ui.add(
                        egui::TextEdit::singleline(entry)
                            .desired_width(220.0)
                            .char_limit(128)
                            .hint_text(hint),
                    )
                    .labelled_by(lbl.id);
                    ui.end_row();
                }
            });
    }

    fn order_submit_row(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) -> bool {
        let p = self.palette();
        ui.add_space(6.0);
        let is_sell = draft.order.values.side == "2";
        let (cta_fg, cta_fill, cta_border) = if is_sell {
            (p.sell_bright, p.sell_fill, p.sell)
        } else {
            (p.buy, p.buy_fill, p.buy)
        };
        let mut keep_open = true;
        ui.horizontal(|ui| {
            if ui
                .add(theme::tinted_button(
                    RichText::new("Send").strong().color(cta_fg),
                    cta_fill,
                    cta_border,
                ))
                .clicked()
            {
                let result = draft.order.validate().and_then(|()| {
                    self.queue(
                        draft.id,
                        Send::Order(draft.order.clone()),
                        &draft.additional,
                    )
                });
                match result {
                    Ok(epoch) => {
                        draft.waiting = Some(epoch);
                        self.notice.clear();
                    }
                    Err(error) => self.notice = error.to_string(),
                }
            }
            if draft.order.kind == OrderKind::New {
                ui.checkbox(&mut draft.keep_open, "Keep open")
                    .on_hover_text(
                        "Keep this floating window open after sending for rapid testing",
                    );
            }
            if ui.button("Close").clicked() {
                keep_open = false;
            }
        });
        keep_open
    }
}

fn side_row(ui: &mut egui::Ui, side: &mut String, p: &Palette) {
    ui.label("Side");
    ui.horizontal(|ui| {
        let is_buy = side == "1";
        let buy_btn = if is_buy {
            theme::tinted_button(
                RichText::new("Buy").strong().color(p.buy),
                p.buy_fill,
                p.buy,
            )
        } else {
            egui::Button::new(RichText::new("Buy").color(p.muted))
        };
        if ui.add(buy_btn).clicked() {
            *side = "1".into();
        }
        let is_sell = side == "2";
        let sell_btn = if is_sell {
            theme::tinted_button(
                RichText::new("Sell").strong().color(p.sell_bright),
                p.sell_fill,
                p.sell,
            )
        } else {
            egui::Button::new(RichText::new("Sell").color(p.muted))
        };
        if ui.add(sell_btn).clicked() {
            *side = "2".into();
        }
    });
    ui.end_row();
}

fn order_type_row(ui: &mut egui::Ui, order_type: &mut String) {
    ui.label("Order type");
    ui.horizontal(|ui| {
        for (code, label) in [
            ("2", "Limit"),
            ("1", "Market"),
            ("3", "Stop"),
            ("4", "Stop-Lim"),
        ] {
            if ui.selectable_label(order_type == code, label).clicked() {
                *order_type = code.into();
            }
        }
    });
    ui.end_row();
}

fn pricing_rows(ui: &mut egui::Ui, draft: &mut OrderDraft) {
    let ot = draft.order.values.order_type.as_str();
    if matches!(ot, "" | "2" | "4") {
        let price = field(ui, "Limit price", &mut draft.order.values.price, 24);
        if draft.focus && draft.order.kind == OrderKind::Replace && !draft.order.original.is_empty()
        {
            price.request_focus();
        }
    }
    if matches!(ot, "3" | "4") {
        field(ui, "Stop price", &mut draft.order.values.stop_price, 24);
    }
}

fn tif_rows(ui: &mut egui::Ui, values: &mut OrderValues) {
    ui.label("Time in force");
    ui.horizontal(|ui| {
        for (code, label) in [
            ("", "Auto"),
            ("0", "DAY"),
            ("3", "IOC"),
            ("1", "GTC"),
            ("4", "FOK"),
            ("6", "GTD"),
        ] {
            if ui
                .selectable_label(values.time_in_force == code, label)
                .clicked()
            {
                values.time_in_force = code.into();
            }
        }
    });
    ui.end_row();
    if values.time_in_force == "6" {
        let lbl = ui.label("ExpireDate (432)");
        ui.add(
            egui::TextEdit::singleline(&mut values.expire_date)
                .desired_width(220.0)
                .char_limit(8)
                .hint_text("YYYYMMDD"),
        )
        .labelled_by(lbl.id);
        ui.end_row();
    }
}

fn customer_field(ui: &mut egui::Ui, version: Version, value: &mut String) {
    let (hint, hover) = if version == Version::Fix42 {
        (
            "Optional · ClientID (109)",
            "Optional. Sent as tag 109 (ClientID) in FIX 4.2.",
        )
    } else {
        (
            "Optional · PartyID (448)",
            "Optional. Sent in Parties group: 453=1, 448=<Customer>, 447=D (Proprietary), 452=3 (ClientID).",
        )
    };
    let label = ui.label("Customer");
    ui.add(
        egui::TextEdit::singleline(value)
            .desired_width(220.0)
            .char_limit(64)
            .hint_text(hint),
    )
    .labelled_by(label.id)
    .on_hover_text(hover);
    ui.end_row();
}

fn wire_preview_box(
    ui: &mut egui::Ui,
    order: &Order,
    version: Version,
    additional: &str,
    p: &Palette,
) {
    ui.add_space(4.0);
    let preview = order.wire_preview(version, additional);
    theme::recessed_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(preview).monospace().small().color(p.muted));
    });
}
